//! `rename-asset OLD NEW [OLD NEW ...]`: rename tables in code (SQL, SQLX, Malloy, notebooks,
//! JavaScript), YAML, JSON, Markdown docs, generated files and BI workbooks.
//!
//! PREVIEW BY DEFAULT. Three steps:
//!
//! * **plan** ([`make_plan`]): reads every reference to each OLD table from the asset index, whose
//!   records give the exact characters of each name part, and lists the edit each reference needs,
//!   grouped by kind. It writes nothing; the plan is one JSON document that can be saved.
//! * **apply** ([`apply_plan`]): writes the edits of a plan. Before any file is written every file
//!   is read again and its SHA-256 compared with the plan's: one changed file refuses the whole
//!   apply and nothing is written. Each file is replaced whole (a temporary file renamed over it),
//!   so no file is ever half written, and a file named after a table is renamed only where no file
//!   of the new name exists.
//! * **check** ([`check`]): searches the folders again for every OLD name; `passed` is false when
//!   any reference still needs the rename. With a plan, or roots, it needs no index, so it doubles
//!   as a CI check.
//!
//! What a plan never changes on its own: a generated file (listed to regenerate, edited with
//! `edit_generated`), a reference that may name another table too (`ambiguity` above 1: listed,
//! edited with `include_ambiguous`), a name that is a model's rather than the table's, and a BI
//! workbook: its data sources are listed with the `workbook patch ... swap-datasource` command that
//! changes them, or, with `edit_workbooks`, patched by that same verified patch (planned now, its
//! result's SHA-256 recorded, and re-run and re-verified on apply). It renames names in files, not
//! the table in the warehouse.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

use super::answers::absolute_file;
use super::ingest::{name_targets, source_roots};
use super::references::{
    self as R, file_kind, file_name_references, is_generated, link_target, scan_text, NameBook,
    Target,
};
use super::store::{now_iso, table_name, AssetIndex, RefRow};
use crate::bi_workbook::patch::{self as wp, Patch};
use crate::bi_workbook::tableau::py_repr;
use crate::fsutil::posix;

pub const PLAN_VERSION: u64 = 1;
pub const EXIT_OK: i32 = 0;
pub const EXIT_LEFT: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_REFUSED: i32 = 3;

/// The order a plan lists references in; generated files and workbooks come last.
pub const KIND_ORDER: &[&str] = &[
    "framework_ref",
    "framework_source",
    "qualified_name",
    "partial_name",
    "config_name",
    "yaml_name",
    "yaml_key",
    "markdown_link",
    "markdown_heading",
    "markdown_code",
    "file_name",
    "generated",
    "workbook_relation",
];

pub fn kind_title(kind: &str) -> &str {
    match kind {
        "framework_ref" => "framework references (Dataform ${ref()}, dbt ref())",
        "framework_source" => "dbt source() references",
        "qualified_name" => "hard-coded project.dataset.table names",
        "partial_name" => "hard-coded dataset.table names",
        "config_name" => "config names (SQLX name:, dbt alias=)",
        "yaml_name" => "YAML names (name:, identifier:, alias:)",
        "yaml_key" => "YAML keys",
        "markdown_link" => "Markdown links (text and target)",
        "markdown_heading" => "Markdown headings",
        "markdown_code" => "Markdown inline code",
        "file_name" => "file names",
        "generated" => "generated files",
        "workbook_relation" => "BI workbook data sources",
        other => other,
    }
}

/// What a plan does with each reference.
pub const ACTIONS: &[(&str, &str)] = &[
    ("edit", "edited by --apply"),
    ("rename_file", "file renamed by --apply"),
    (
        "regenerate",
        "generated file: regenerate it, or plan with --edit-generated",
    ),
    ("ambiguous", "may name another table too: left as it is"),
    ("keep", "needs no change"),
    ("by_hand", "change it by hand"),
    ("stale", "the file changed since the index read it"),
    ("conflict", "refused: see the plan's refused list"),
    (
        "workbook",
        "changed with workbook patch (or --edit-workbooks)",
    ),
    (
        "patch_workbook",
        "patched by --apply with the verified workbook patch",
    ),
];

pub const WORKBOOK_SUFFIXES: &[&str] = &[".twb", ".twbx"];

/// The names, the index or the plan file cannot be used; the message says why (exit 2).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RenameError(pub String);

fn err<T>(message: impl Into<String>) -> Result<T, RenameError> {
    Err(RenameError(message.into()))
}

// ------------------------------------------------------------------------------- the tables to rename

/// One table to rename: its index key, the names references may spell it with, and the new name
/// part by part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    /// The canonical key (lower case).
    pub old: String,
    /// `(project, dataset, table)`, `""` where the key has fewer parts.
    pub old_parts: [String; 3],
    pub new_parts: [String; 3],
    /// The key and the partial keys other sources used for it.
    pub aliases: Vec<String>,
    /// Model names a ref() or config may use for it (folded).
    pub names: BTreeSet<String>,
    /// dbt `(source name, table name)`.
    pub sources: BTreeSet<(String, String)>,
}

fn join_parts(parts: &[String]) -> String {
    parts
        .iter()
        .filter(|p| !p.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(".")
}

impl Rename {
    pub fn new_name(&self) -> String {
        join_parts(&self.new_parts)
    }

    pub fn keys(&self) -> Vec<String> {
        if self.aliases.is_empty() {
            vec![self.old.clone()]
        } else {
            self.aliases.clone()
        }
    }

    pub fn target(&self) -> Target {
        let mut names = self.names.clone();
        names.insert(self.old_parts[2].to_lowercase());
        Target {
            asset: self.old.clone(),
            parts: self
                .old_parts
                .iter()
                .filter(|p| !p.is_empty())
                .map(|p| p.to_lowercase())
                .collect(),
            ref_names: names,
            sources: self.sources.clone(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"old": self.old, "new": self.new_name(), "old_parts": self.old_parts, "new_parts": self.new_parts,
               "aliases": self.keys(), "names": self.names, "sources": self.sources.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>()})
    }

    pub fn from_json(data: &Value) -> Result<Rename, RenameError> {
        let bad = || RenameError("the plan's renames are not readable".into());
        let text = |v: &Value| v.as_str().map(str::to_string).ok_or_else(bad);
        let three = |v: &Value| -> Result<[String; 3], RenameError> {
            let items = v.as_array().ok_or_else(bad)?;
            if items.len() != 3 {
                return Err(bad());
            }
            Ok([text(&items[0])?, text(&items[1])?, text(&items[2])?])
        };
        let old = text(&data["old"])?;
        let aliases = match data.get("aliases").and_then(Value::as_array) {
            Some(items) if !items.is_empty() => {
                items.iter().map(text).collect::<Result<Vec<_>, _>>()?
            }
            _ => vec![old.clone()],
        };
        Ok(Rename {
            old_parts: three(&data["old_parts"])?,
            new_parts: three(&data["new_parts"])?,
            aliases,
            names: data
                .get("names")
                .and_then(Value::as_array)
                .map(|v| {
                    v.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            sources: data
                .get("sources")
                .and_then(Value::as_array)
                .map(|v| {
                    v.iter()
                        .filter_map(|p| {
                            Some((
                                p.get(0)?.as_str()?.to_string(),
                                p.get(1)?.as_str()?.to_string(),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            old,
        })
    }
}

/// `OLD NEW OLD NEW ...` from the command line, then the pairs of `pairs_file`.
pub fn read_pairs(
    names: &[String],
    pairs_file: Option<&Path>,
) -> Result<Vec<(String, String)>, RenameError> {
    if names.len() % 2 == 1 {
        return err(format!(
            "names come in pairs, OLD NEW [OLD NEW ...]; {} name(s) were given",
            names.len()
        ));
    }
    let mut pairs: Vec<(String, String)> = names
        .chunks(2)
        .map(|c| (c[0].clone(), c[1].clone()))
        .collect();
    if let Some(file) = pairs_file {
        pairs.extend(pairs_from_file(file)?);
    }
    Ok(pairs)
}

fn pair_split(line: &str) -> Vec<String> {
    // \s*(?:->|=>|=|,)\s*|\s+
    let mut out = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let two: String = chars[i..chars.len().min(i + 2)].iter().collect();
        if two == "->" || two == "=>" || c == '=' || c == ',' || c.is_whitespace() {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            i += if two == "->" || two == "=>" { 2 } else { 1 };
            continue;
        }
        current.push(c);
        i += 1;
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn pairs_from_file(path: &Path) -> Result<Vec<(String, String)>, RenameError> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let data = kumosql_core::fs_paths::read(path).map_err(|e| {
        RenameError(format!(
            "{} cannot be read ({e})",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    let text = R::decode_text(&data);
    let suffix = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if matches!(suffix.as_str(), "json" | "yml" | "yaml") {
        use serde_yaml::Value as Y;
        // JSON is read as YAML too: a YAML mapping keeps the order the pairs are written in
        let mut value: Y = match suffix.as_str() {
            "json" => {
                serde_json::from_str::<Value>(&text)
                    .map_err(|_| RenameError(format!("{name} is not valid JSON")))?;
                serde_yaml::from_str(&text)
                    .map_err(|_| RenameError(format!("{name} is not valid JSON")))?
            }
            _ => serde_yaml::from_str(&text)
                .map_err(|_| RenameError(format!("{name} is not valid YAML")))?,
        };
        if let Some(inner) = value
            .get("renames")
            .filter(|v| v.is_sequence() || v.is_mapping())
            .cloned()
        {
            value = inner;
        }
        let text_of = |v: &Y| match v {
            Y::String(s) => s.clone(),
            Y::Number(n) => n.to_string(),
            Y::Bool(b) => b.to_string(),
            Y::Null => String::new(),
            other => serde_yaml::to_string(other)
                .unwrap_or_default()
                .trim()
                .to_string(),
        };
        return match value {
            Y::Mapping(map) => Ok(map.iter().map(|(k, v)| (text_of(k), text_of(v))).collect()),
            Y::Sequence(items) => {
                let mut out = Vec::new();
                for (number, item) in items.iter().enumerate() {
                    if let (Some(old), Some(new)) = (item.get("old"), item.get("new")) {
                        out.push((text_of(old), text_of(new)));
                    } else if let Some([a, b]) = item.as_sequence().map(Vec::as_slice) {
                        out.push((text_of(a), text_of(b)));
                    } else {
                        return err(format!(
                            "{name} entry {} is not {{old, new}} or [old, new]",
                            number + 1
                        ));
                    }
                }
                Ok(out)
            }
            _ => err(format!(
                "{name} holds no renames: expected {{old: new}} or a list of {{old, new}}"
            )),
        };
    }
    let mut out = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let parts = pair_split(line);
        if parts.len() != 2 {
            return err(format!(
                "{name} line {}: expected OLD NEW, got {}",
                number + 1,
                py_repr(line)
            ));
        }
        out.push((parts[0].clone(), parts[1].clone()));
    }
    Ok(out)
}

fn split_name(text: &str) -> Vec<String> {
    text.trim()
        .replace('`', "")
        .split(['.', ':'])
        .map(|p| p.trim().to_string())
        .collect()
}

fn is_part(part: &str) -> bool {
    let mut chars = part.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// NEW part by part; parts NEW leaves out (`orders_v2` alone) are OLD's.
fn new_parts(new_text: &str, old_parts: &[String; 3]) -> Result<[String; 3], RenameError> {
    let parts = split_name(new_text);
    if parts.is_empty() || parts.len() > 3 || !parts.iter().all(|p| is_part(p)) {
        return err(format!(
            "{} is not a table name: give table, dataset.table or project.dataset.table (letters, digits, _ and -)",
            py_repr(new_text)
        ));
    }
    let mut padded = old_parts.clone();
    let skip = 3 - parts.len();
    for (i, part) in parts.into_iter().enumerate() {
        padded[skip + i] = part;
    }
    Ok(padded)
}

fn folded(parts: &[String]) -> Vec<String> {
    parts.iter().map(|p| p.to_lowercase()).collect()
}

/// Each `(OLD, NEW)` as a [`Rename`]: OLD must be one table the index knows (`lenient`: else its
/// name alone, for a check after the index was refreshed).
pub fn resolve_pairs(
    index: Option<&AssetIndex>,
    pairs: &[(String, String)],
    targets: Option<&BTreeMap<String, Target>>,
    lenient: bool,
) -> Result<Vec<Rename>, RenameError> {
    if pairs.is_empty() {
        return err("no tables to rename: give OLD NEW [OLD NEW ...] or --pairs FILE");
    }
    let computed;
    let targets = match (index, targets) {
        (Some(index), None) => {
            computed = name_targets(index)
                .into_iter()
                .map(|t| (t.asset.clone(), t))
                .collect::<BTreeMap<_, _>>();
            Some(&computed)
        }
        (_, t) => t,
    };
    let mut renames = Vec::new();
    for (old_text, new_text) in pairs {
        let mut key: Option<String> = None;
        if let Some(index) = index {
            let (found, close) = index.resolve(old_text);
            if let Some(found) = found {
                let longer: Vec<String> = index
                    .ending_with(&found)
                    .into_iter()
                    .filter(|k| *k != found)
                    .collect();
                key = Some(if found.matches('.').count() < 2 && longer.len() == 1 {
                    longer[0].clone() // a partial name one source used, and the one full table it ends
                } else {
                    found
                });
            } else if !close.is_empty() && !(lenient && index.ending_with(old_text).is_empty()) {
                return err(format!(
                    "{} is not one table the asset index knows; did you mean {}? Give dataset.table or the full name.",
                    py_repr(old_text),
                    close.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
                ));
            } else if !lenient {
                return err(format!(
                    "{} is not a table the asset index knows; ingest the project that defines or reads it through asset_index::ingest",
                    py_repr(old_text)
                ));
            }
        }
        let (key, old_parts, aliases) = match (&key, index) {
            (Some(key), Some(index)) => {
                let row = index
                    .asset(key)
                    .ok_or_else(|| RenameError(format!("{key} is not in the index")))?;
                if row.kind == "wildcard" {
                    return err(format!("{key} is a wildcard over date shards; rename the tables it matches one by one"));
                }
                (
                    key.clone(),
                    [
                        row.project.clone(),
                        row.dataset.clone(),
                        row.table_name.clone(),
                    ],
                    index.aliases(key),
                )
            }
            _ => {
                let Some(name) = table_name(old_text).filter(|n| n.kind == "table") else {
                    return err(format!(
                        "{} is not a table name: give table, dataset.table or project.dataset.table",
                        py_repr(old_text)
                    ));
                };
                (
                    name.key.clone(),
                    [name.project, name.dataset, name.table],
                    vec![name.key],
                )
            }
        };
        let mut names = BTreeSet::new();
        let mut sources = BTreeSet::new();
        for alias in &aliases {
            if let Some(target) = targets.and_then(|t| t.get(alias)) {
                names.extend(target.ref_names.iter().cloned());
                sources.extend(target.sources.iter().cloned());
            }
        }
        let new_parts = new_parts(new_text, &old_parts)?;
        renames.push(Rename {
            old: key,
            old_parts,
            new_parts,
            aliases,
            names,
            sources,
        });
    }
    validate(&renames)?;
    Ok(renames)
}

fn validate(renames: &[Rename]) -> Result<(), RenameError> {
    let mut olds: BTreeSet<&String> = BTreeSet::new();
    let mut news: BTreeMap<String, &Rename> = BTreeMap::new();
    for rename in renames {
        if rename.new_parts == rename.old_parts {
            return err(format!("{} would be renamed to itself", rename.old));
        }
        if folded(&rename.new_parts) == folded(&rename.old_parts) {
            return err(format!(
                "{} -> {} changes only the case: names are matched ignoring case, so the check could never tell the new spelling from the old",
                rename.old,
                rename.new_name()
            ));
        }
        if !olds.insert(&rename.old) {
            return err(format!("{} is named twice in one batch", rename.old));
        }
        let new = rename.new_name().to_lowercase();
        if let Some(other) = news.get(&new) {
            return err(format!(
                "{} and {} would both be renamed to {}",
                other.old,
                rename.old,
                rename.new_name()
            ));
        }
        news.insert(new, rename);
    }
    for rename in renames {
        for other in renames {
            if std::ptr::eq(other, rename) {
                continue;
            }
            if other.keys().contains(&rename.new_name().to_lowercase()) {
                return err(format!(
                    "{} -> {} renames onto {}, which this batch also renames (a chain or a swap): the check could not tell a renamed reference from one left over; rename in two batches",
                    rename.old,
                    rename.new_name(),
                    other.old
                ));
            }
            let (new_table, old_table) = (
                rename.new_parts[2].to_lowercase(),
                rename.old_parts[2].to_lowercase(),
            );
            if new_table != old_table
                && (new_table == other.old_parts[2].to_lowercase()
                    || other.names.contains(&new_table))
            {
                return err(format!(
                    "{} -> {} takes the name {}, which {} (also renamed in this batch) is known by: the check could not tell a renamed reference from one left over; rename in two batches",
                    rename.old,
                    rename.new_name(),
                    py_repr(&rename.new_parts[2]),
                    other.old
                ));
            }
        }
    }
    Ok(())
}

/// Known tables outside the batch that share a spelling with a renamed one: a reference may name either.
pub fn others(targets: &[Target], renames: &[Rename]) -> Vec<Target> {
    let book = NameBook::new(targets.iter());
    let mine: BTreeSet<String> = renames.iter().flat_map(|r| r.keys()).collect();
    let by_key: HashMap<&String, &Target> = targets.iter().map(|t| (&t.asset, t)).collect();
    let mut hits: BTreeSet<String> = BTreeSet::new();
    for rename in renames {
        let target = rename.target();
        let mut names: BTreeSet<String> = target.ref_names.clone();
        names.insert(target.table().to_string());
        for name in names {
            if let Some(found) = book.bare.get(&name) {
                hits.extend(found.iter().cloned());
            }
        }
        if target.parts.len() >= 2 {
            if let Some(found) = book.pair.get(&target.parts[target.parts.len() - 2..]) {
                hits.extend(found.iter().cloned());
            }
        }
        if target.parts.len() == 3 {
            if let Some(found) = book.full.get(&target.parts) {
                hits.extend(found.iter().cloned());
            }
        }
        for pair in &target.sources {
            if let Some(found) = book.source.get(pair) {
                hits.extend(found.iter().cloned());
            }
        }
    }
    hits.difference(&mine)
        .filter_map(|a| by_key.get(a).map(|t| (*t).clone()))
        .collect()
}

fn target_json(target: &Target) -> Value {
    json!({"asset": target.asset, "parts": target.parts, "names": target.ref_names,
           "sources": target.sources.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>()})
}

fn target_from_json(data: &Value) -> Option<Target> {
    Some(Target {
        asset: data.get("asset")?.as_str()?.to_string(),
        parts: data
            .get("parts")?
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        ref_names: data
            .get("names")
            .and_then(Value::as_array)
            .map(|v| {
                v.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        sources: data
            .get("sources")
            .and_then(Value::as_array)
            .map(|v| {
                v.iter()
                    .filter_map(|p| {
                        Some((
                            p.get(0)?.as_str()?.to_string(),
                            p.get(1)?.as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

// --------------------------------------------------------------------------- what one reference needs

/// `(start, end, old, new)` in characters of the file's text (or of the path, for a file name).
pub type TextEdit = (usize, usize, String, String);

#[derive(Debug, Clone)]
struct Verdict {
    action: String,
    edits: Vec<TextEdit>,
    renames: Vec<Rename>,
    reason: String,
    outside: Vec<String>,
}

/// The new spelling of one name part; `None` for a table part that is a model's name rather than
/// the table's.
fn mapped(role: &str, written: &str, rename: &Rename) -> Option<String> {
    let position = match role {
        "project" => 0,
        "dataset" => 1,
        "table" => 2,
        _ => return Some(written.to_string()), // a dbt source() name is the source's own name
    };
    let (old, new) = (&rename.old_parts[position], &rename.new_parts[position]);
    if old.is_empty() || written.to_lowercase() != old.to_lowercase() {
        return if role == "table" {
            None
        } else {
            Some(written.to_string())
        };
    }
    if new.to_lowercase() == old.to_lowercase() {
        Some(written.to_string())
    } else {
        Some(new.clone())
    }
}

fn part_edits(
    parts: &[(String, usize, usize)],
    source: &[char],
    rename: &Rename,
) -> (Vec<TextEdit>, String) {
    let mut edits = Vec::new();
    let mut note = String::new();
    for (role, start, end) in parts {
        if *end > source.len() || start > end {
            continue;
        }
        let written: String = source[*start..*end].iter().collect();
        match mapped(role, &written, rename) {
            None => {
                note = format!(
                    "names {} (a model or source name), not the table {}: that name stays when the table is renamed",
                    py_repr(&written),
                    py_repr(&rename.old_parts[2])
                );
            }
            Some(new) if new != written => edits.push((*start, *end, written, new)),
            Some(_) => {}
        }
    }
    (edits, note)
}

#[allow(clippy::too_many_arguments)]
fn judge(
    kind: &str,
    parts: &[(String, usize, usize)],
    source: &[char],
    assets: &BTreeSet<String>,
    by_asset: &BTreeMap<String, Rename>,
    generated: bool,
    edit_generated: bool,
    include_ambiguous: bool,
) -> Option<Verdict> {
    let mut mine: Vec<Rename> = Vec::new();
    for asset in assets {
        if let Some(rename) = by_asset.get(asset) {
            if !mine.contains(rename) {
                mine.push(rename.clone());
            }
        }
    }
    if mine.is_empty() {
        return None;
    }
    let outside: Vec<String> = assets
        .iter()
        .filter(|a| !by_asset.contains_key(*a))
        .cloned()
        .collect();
    let options: Vec<(Vec<TextEdit>, String)> =
        mine.iter().map(|r| part_edits(parts, source, r)).collect();
    let distinct: BTreeSet<&Vec<TextEdit>> = options.iter().map(|(e, _)| e).collect();
    if distinct.len() > 1 {
        return Some(Verdict {
            action: "ambiguous".into(),
            edits: Vec::new(),
            reason: format!(
                "may name {}, which this batch renames differently; edit it by hand",
                mine.iter()
                    .map(|r| r.old.as_str())
                    .collect::<Vec<_>>()
                    .join(" or ")
            ),
            renames: mine,
            outside,
        });
    }
    let (edits, note) = options.into_iter().next().expect("one rename at least");
    if edits.is_empty() {
        return Some(Verdict {
            action: "keep".into(),
            edits,
            renames: mine,
            reason: if note.is_empty() {
                "reads the same after the rename (this spelling does not name the dataset or project that changes)".into()
            } else {
                note
            },
            outside,
        });
    }
    let named = format!(
        "{}{}",
        outside
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", "),
        if outside.len() > 3 { " and more" } else { "" }
    );
    if !outside.is_empty() && !include_ambiguous {
        return Some(Verdict {
            action: "ambiguous".into(),
            edits,
            renames: mine,
            reason: format!(
                "may also name {named}; left as it is (--include-ambiguous renames it)"
            ),
            outside,
        });
    }
    let reason = if !outside.is_empty() {
        format!("may also name {named}; renamed because of --include-ambiguous")
    } else if mine.len() > 1 {
        format!(
            "names {}, renamed alike",
            mine.iter()
                .map(|r| r.old.as_str())
                .collect::<Vec<_>>()
                .join(" and ")
        )
    } else {
        String::new()
    };
    if generated && !edit_generated {
        return Some(Verdict {
            action: "regenerate".into(),
            edits,
            renames: mine,
            reason: "a generated file: regenerate it (dbt compile, dataform compile) rather than edit it, or plan with --edit-generated".into(),
            outside,
        });
    }
    Some(Verdict {
        action: if kind == "file_name" {
            "rename_file"
        } else {
            "edit"
        }
        .into(),
        edits,
        renames: mine,
        reason,
        outside,
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let digits = [bytes[i + 1], bytes[i + 2]];
            if let Ok(value) = u8::from_str_radix(std::str::from_utf8(&digits).unwrap_or("zz"), 16)
            {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `path` with `.` and `..` folded away, without asking the file system.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn key_of(path: &Path) -> String {
    let text = posix(&lexical(path));
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn resolve_link(file: &Path, target: &str) -> Option<PathBuf> {
    let path = percent_decode(target);
    if path.is_empty() || path.starts_with('/') {
        return None; // relative to a site's root, not to this folder
    }
    Some(lexical(&file.parent()?.join(path)))
}

fn has_scheme(target: &str) -> bool {
    // ^[A-Za-z][A-Za-z0-9+.\-]*:
    let Some(at) = target.find(':') else {
        return false;
    };
    let scheme = &target[..at];
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        && !(scheme.len() == 1 && cfg!(windows))
}

fn with_edits(source: &[char], edits: &[TextEdit], start: usize, end: usize) -> String {
    let mut ordered: Vec<&TextEdit> = edits.iter().collect();
    ordered.sort();
    let mut out = String::new();
    let mut at = start;
    for (edit_start, edit_end, _, new) in ordered {
        if *edit_start < at || *edit_end > end {
            continue;
        }
        out.extend(&source[at..*edit_start]);
        out.push_str(new);
        at = *edit_end;
    }
    out.extend(&source[at..end.min(source.len())]);
    out
}

fn clip(text: &str) -> String {
    crate::answer::clip(text, 120)
}

fn workbook_command(file: &Path, datasource: &str, rename: &Rename) -> String {
    format!(
        "kumosql workbook patch \"{}\" swap-datasource \"{datasource}\" --table {}={} --apply",
        kumosql_core::fs_paths::display_path(file),
        rename.old,
        rename.new_name()
    )
}

// ------------------------------------------------------------------------------------------- the plan

/// Options of [`make_plan`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanOptions {
    /// Edit generated files too (dbt `target/`, manifests) instead of listing them to regenerate.
    pub edit_generated: bool,
    /// Also rename references that may name another table with the same name.
    pub include_ambiguous: bool,
    /// Patch workbook data sources that read an old table with the verified `swap-datasource`
    /// patch, instead of listing the command.
    pub edit_workbooks: bool,
}

/// A reference record and the tables it may name.
type RowAssets = (RefRow, BTreeSet<String>);

const BUFFER_SOURCE: &str = "files:memory:files";
type Buffers<'a> = BTreeMap<String, &'a str>;

// Validate the whole scan, including files that had no old references. Otherwise a missing
// file or a new reference in a changed file could make a partial check look clean.
fn verified_buffers<'a>(
    index: &AssetIndex,
    files: &'a BTreeMap<String, String>,
) -> Result<Buffers<'a>, RenameError> {
    if !index.data.sources.contains_key(BUFFER_SOURCE)
        || index
            .reference_gaps()
            .iter()
            .any(|g| g.source == BUFFER_SOURCE)
    {
        return err("a complete in-memory reference scan is required");
    }
    let mut buffers = BTreeMap::new();
    let mut keys = BTreeSet::new();
    let mut budget = R::MAX_TOTAL_BYTES;
    for (raw, text) in files {
        let path = R::normalize_in_memory_path(raw);
        if path.is_empty() || R::in_skipped_dir(&path) || file_kind(&path).is_none() {
            continue;
        }
        if !keys.insert(key_of(Path::new(&path))) {
            return err("two buffers resolve to the same label");
        }
        budget -= text.len() as i64;
        if buffers.len() >= R::MAX_FILES || budget < 0 || text.len() as u64 > R::MAX_FILE_BYTES {
            return err("the buffers exceed the reference scan limits");
        }
        let Some(row) = index
            .data
            .files
            .get(&(BUFFER_SOURCE.to_string(), path.clone()))
        else {
            return err(format!("{path} was not indexed; rescan the buffers"));
        };
        if !row.scanned || row.sha256 != R::sha256(text.as_bytes()) {
            return err(format!(
                "{path} changed or was not scanned; rescan the buffers"
            ));
        }
        buffers.insert(path, text.as_str());
    }
    for row in index
        .data
        .files
        .values()
        .filter(|f| f.source == BUFFER_SOURCE)
    {
        if !buffers.contains_key(&row.path) {
            return err(format!("missing indexed buffer {}", row.path));
        }
    }
    Ok(buffers)
}

fn path_exists(buffers: Option<&Buffers<'_>>, path: &Path) -> bool {
    match buffers {
        Some(files) => files.contains_key(&posix(path)),
        None => path.exists(),
    }
}

#[derive(Debug, Clone)]
struct PlanFile {
    path: PathBuf,
    label: String,
    s: usize,
    sha256: String,
    generated: bool,
    rows: Vec<(RefRow, BTreeSet<String>)>,
    text: Option<Vec<char>>,
    stale: String,
    unreadable: String,
    edits: Vec<TextEdit>,
    rename_to: Option<PathBuf>,
}

impl PlanFile {
    fn load(&mut self, buffers: Option<&Buffers<'_>>) {
        let data = match buffers {
            Some(files) => files.get(&self.label).map(|text| text.as_bytes().to_vec()),
            None => kumosql_core::fs_paths::read(&self.path).ok(),
        };
        let Some(data) = data else {
            self.stale = "cannot be read now (moved or deleted since the index read it)".into();
            return;
        };
        if R::sha256(&data) != self.sha256 {
            self.stale = "changed since the index read it (its sha256 no longer matches)".into();
            return;
        }
        let Ok(text) = String::from_utf8(data) else {
            self.unreadable =
                "not UTF-8 text, so the index's character offsets cannot be trusted for an edit"
                    .into();
            return;
        };
        let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
        self.text = Some(body.chars().collect());
    }
}

struct Planner<'a> {
    index: &'a AssetIndex,
    buffers: Option<&'a Buffers<'a>>,
    renames: Vec<Rename>,
    by_asset: BTreeMap<String, Rename>,
    options: PlanOptions,
    locations: indexmap::IndexMap<String, usize>,
    items: Vec<Map<String, Value>>,
    workbooks: Vec<Map<String, Value>>,
    refused: Vec<Value>,
    rename_targets: HashMap<String, String>,
}

impl Planner<'_> {
    fn number(&mut self, location: &str) -> usize {
        let next = self.locations.len() + 1;
        *self.locations.entry(location.to_string()).or_insert(next)
    }

    fn build(mut self, targets: &BTreeMap<String, Target>) -> Value {
        let data = &self.index.data;
        let keys: BTreeSet<&String> = self.by_asset.keys().collect();
        let mut rows: Vec<(RefRow, String)> = data
            .refs
            .iter()
            .filter(|r| keys.contains(&r.asset))
            .filter_map(|r| {
                data.sources
                    .get(&r.source)
                    .filter(|s| match self.buffers {
                        Some(_) => s.id == BUFFER_SOURCE && r.kind != "workbook_relation",
                        None => !s.is_in_memory(),
                    })
                    .map(|s| (r.clone(), s.location.clone()))
            })
            .collect();
        rows.sort_by(|a, b| {
            (&a.0.source, &a.0.path, a.0.offset).cmp(&(&b.0.source, &b.0.path, b.0.offset))
        });
        let mut defined: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
        for d in data.definitions.values().filter(|d| !d.path.is_empty()) {
            defined
                .entry((d.source.clone(), d.path.clone()))
                .or_default()
                .insert(d.asset.clone());
        }
        let mut files: indexmap::IndexMap<String, PlanFile> = indexmap::IndexMap::new();
        for (row, location) in rows {
            let mut assets: BTreeSet<String> = BTreeSet::from([row.asset.clone()]);
            if row.ambiguity > 1 {
                // the index keeps one row per table the spelling may name
                assets.extend(
                    data.refs
                        .iter()
                        .filter(|o| {
                            o.source == row.source
                                && o.path == row.path
                                && o.offset == row.offset
                                && o.kind == row.kind
                        })
                        .map(|o| o.asset.clone()),
                );
                let own: BTreeSet<String> = defined
                    .get(&(row.source.clone(), row.path.clone()))
                    .map(|d| d.intersection(&assets).cloned().collect())
                    .unwrap_or_default();
                if (row.kind == "file_name" || row.kind == "config_name") && own.len() == 1 {
                    assets = own; // the file that defines one of them names that one
                }
            }
            let s = self.number(&location);
            if row.kind == "workbook_relation" {
                self.workbook(&row, &location, s);
                continue;
            }
            let absolute = if self.buffers.is_some() {
                PathBuf::from(&row.path)
            } else {
                absolute_file(&location, &row.path)
            };
            let key = key_of(&absolute);
            match files.get_mut(&key) {
                Some(file) => {
                    if row.file_sha256 != file.sha256 {
                        file.stale = "two searches of it disagree (it changed between them)".into();
                    }
                    file.rows.push((row, assets));
                }
                None => {
                    files.insert(
                        key,
                        PlanFile {
                            path: lexical(&absolute),
                            label: row.path.clone(),
                            s,
                            sha256: row.file_sha256.clone(),
                            generated: row.generated,
                            rows: vec![(row, assets)],
                            text: None,
                            stale: String::new(),
                            unreadable: String::new(),
                            edits: Vec::new(),
                            rename_to: None,
                        },
                    );
                }
            }
        }
        for file in files.values_mut() {
            if file.stale.is_empty() {
                file.load(self.buffers);
            }
        }
        let keys: Vec<String> = files.keys().cloned().collect();
        for key in &keys {
            // file names first: a link to a renamed file follows it
            let mut file = files[key].clone();
            self.file_names(&mut file);
            files.insert(key.clone(), file);
        }
        let renamed: HashMap<String, PathBuf> = files
            .values()
            .filter_map(|f| f.rename_to.as_ref().map(|to| (key_of(&f.path), to.clone())))
            .collect();
        for key in &keys {
            let mut file = files[key].clone();
            self.contents(&mut file, &renamed);
            self.overlaps(&mut file);
            files.insert(key.clone(), file);
        }
        self.assemble(files.into_values().collect(), targets)
    }

    #[allow(clippy::too_many_arguments)]
    fn item(
        &mut self,
        row: &RefRow,
        file: &PlanFile,
        assets: &BTreeSet<String>,
        verdict: Option<&Verdict>,
        text: &str,
        new: Option<&str>,
        action: &str,
        reason: &str,
    ) -> usize {
        let mut item = Map::new();
        item.insert("kind".into(), json!(row.kind));
        item.insert("s".into(), json!(file.s));
        item.insert("path".into(), json!(row.path));
        item.insert("line".into(), json!(row.line));
        item.insert("col".into(), json!(row.col));
        item.insert("text".into(), json!(clip(text)));
        let action = if !action.is_empty() {
            action.to_string()
        } else {
            verdict
                .map(|v| v.action.clone())
                .unwrap_or_else(|| "by_hand".into())
        };
        item.insert("action".into(), json!(action));
        let table = match verdict {
            Some(v) => v
                .renames
                .iter()
                .map(|r| r.old.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            None => assets.iter().cloned().collect::<Vec<_>>().join(", "),
        };
        item.insert("table".into(), json!(table));
        if let Some(new) = new {
            if new != text {
                item.insert("new".into(), json!(clip(new)));
            }
        }
        if file.generated {
            item.insert("generated".into(), json!(true));
        }
        let reason = if reason.is_empty() {
            verdict.map(|v| v.reason.clone()).unwrap_or_default()
        } else {
            reason.to_string()
        };
        if !reason.is_empty() {
            item.insert("reason".into(), json!(reason));
        }
        if let Some(v) = verdict {
            if !v.outside.is_empty() {
                item.insert(
                    "may_also_name".into(),
                    json!(v.outside.iter().take(5).collect::<Vec<_>>()),
                );
            }
        }
        self.items.push(item);
        self.items.len() - 1
    }

    fn refuse(&mut self, item: usize, reason: String) {
        let entry = &mut self.items[item];
        entry.insert("action".into(), json!("conflict"));
        entry.insert("reason".into(), json!(reason));
        let refused = json!({"file": entry["path"], "s": entry["s"], "reason": reason});
        self.refused.push(refused);
    }

    fn file_names(&mut self, file: &mut PlanFile) {
        let mut listed: BTreeSet<(String, String)> = BTreeSet::new();
        let rows: Vec<(RefRow, BTreeSet<String>)> = file
            .rows
            .iter()
            .filter(|(r, _)| r.kind == "file_name")
            .cloned()
            .collect();
        for (row, assets) in rows {
            let label: Vec<char> = row.path.chars().collect();
            let name = row.path.rsplit('/').next().unwrap_or(&row.path).to_string();
            let Some(verdict) = judge(
                "file_name",
                &row.parts,
                &label,
                &assets,
                &self.by_asset,
                file.generated,
                self.options.edit_generated,
                self.options.include_ambiguous,
            ) else {
                continue;
            };
            let new_name = if verdict.edits.is_empty() {
                name.clone()
            } else {
                let edited = with_edits(&label, &verdict.edits, 0, label.len());
                edited.rsplit('/').next().unwrap_or(&edited).to_string()
            };
            if !listed.insert((verdict.action.clone(), new_name.clone())) {
                continue;
            }
            if !file.stale.is_empty() {
                let reason = file.stale.clone();
                self.item(
                    &row,
                    file,
                    &assets,
                    Some(&verdict),
                    &name,
                    Some(&new_name),
                    "stale",
                    &reason,
                );
                continue;
            }
            let item = self.item(
                &row,
                file,
                &assets,
                Some(&verdict),
                &name,
                Some(&new_name),
                "",
                "",
            );
            if verdict.action != "rename_file" {
                continue;
            }
            let target = file.path.with_file_name(&new_name);
            let target_key = key_of(&target);
            let taken = self.rename_targets.get(&target_key).cloned();
            if let Some(current) = file
                .rename_to
                .as_ref()
                .filter(|to| key_of(to) != target_key)
            {
                let reason = format!(
                    "{} would be renamed to both {} and {new_name}",
                    file.label,
                    current
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                );
                self.refuse(item, reason);
            } else if let Some(other) = taken.filter(|o| *o != key_of(&file.path)) {
                let reason = format!(
                    "{other} and {} would both be renamed to {new_name}",
                    file.label
                );
                self.refuse(item, reason);
            } else if path_exists(self.buffers, &target) && target_key != key_of(&file.path) {
                let reason = format!(
                    "{} cannot be renamed to {new_name}: a file of that name already exists",
                    file.label
                );
                self.refuse(item, reason);
            } else {
                file.rename_to = Some(target);
                self.rename_targets.insert(target_key, key_of(&file.path));
            }
        }
    }

    fn contents(&mut self, file: &mut PlanFile, renamed: &HashMap<String, PathBuf>) {
        let mut groups: BTreeMap<(i64, String), Vec<RowAssets>> = BTreeMap::new();
        for (row, assets) in &file.rows {
            if row.kind != "file_name" {
                groups
                    .entry((row.offset, row.kind.clone()))
                    .or_default()
                    .push((row.clone(), assets.clone()));
            }
        }
        for ((offset, kind), group) in groups {
            let row = group[0].0.clone();
            let assets: BTreeSet<String> =
                group.iter().flat_map(|(_, a)| a.iter().cloned()).collect();
            if !file.stale.is_empty() || !file.unreadable.is_empty() {
                let verdict = judge(
                    &kind,
                    &[],
                    &[],
                    &assets,
                    &self.by_asset,
                    file.generated,
                    true,
                    true,
                );
                let action = if file.stale.is_empty() {
                    "by_hand"
                } else {
                    "stale"
                };
                let reason = if file.stale.is_empty() {
                    file.unreadable.clone()
                } else {
                    file.stale.clone()
                };
                self.item(
                    &row,
                    file,
                    &assets,
                    verdict.as_ref(),
                    &row.text,
                    None,
                    action,
                    &reason,
                );
                continue;
            }
            let text = file.text.clone().unwrap_or_default();
            let start = offset.max(0) as usize;
            let end = start + row.length;
            let here: String = if end <= text.len() {
                text[start..end].iter().collect()
            } else {
                String::new()
            };
            if here != row.text {
                self.item(
                    &row,
                    file,
                    &assets,
                    None,
                    &row.text,
                    None,
                    "stale",
                    "the text at the recorded offset is not what the index read",
                );
                if file.stale.is_empty() {
                    file.stale = "the text at a recorded offset is not what the index read".into();
                }
                continue;
            }
            let Some(mut verdict) = judge(
                &kind,
                &row.parts,
                &text,
                &assets,
                &self.by_asset,
                file.generated,
                self.options.edit_generated,
                self.options.include_ambiguous,
            ) else {
                continue;
            };
            if kind == "markdown_link" && !verdict.edits.is_empty() {
                verdict = self.link(file, &row, verdict, renamed);
            }
            let new = with_edits(&text, &verdict.edits, start, end);
            self.item(
                &row,
                file,
                &assets,
                Some(&verdict),
                &row.text,
                Some(&new),
                "",
                "",
            );
            if verdict.action == "edit" {
                file.edits.extend(verdict.edits);
            }
        }
    }

    /// A name inside a link's target follows the file it points to: renamed with it, else left alone.
    fn link(
        &self,
        file: &PlanFile,
        row: &RefRow,
        verdict: Verdict,
        renamed: &HashMap<String, PathBuf>,
    ) -> Verdict {
        let text: String = file
            .text
            .as_ref()
            .map(|t| t.iter().collect())
            .unwrap_or_default();
        let Some(target) = link_target(&text, row.offset.max(0) as usize) else {
            return verdict; // the link's text
        };
        if has_scheme(&target) {
            return Verdict {
                action: "keep".into(),
                edits: Vec::new(),
                reason: format!(
                    "inside the URL {}; change it by hand if that page moves",
                    crate::answer::clip(&target, 60)
                ),
                ..verdict
            };
        }
        let resolved = resolve_link(&file.path, &target);
        if let Some(to) = resolved.as_ref().and_then(|r| renamed.get(&key_of(r))) {
            let stem = to
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let start = row.offset.max(0) as usize;
            let edits = vec![(start, start + row.length, row.text.clone(), stem)];
            let action = if matches!(verdict.action.as_str(), "edit" | "regenerate" | "ambiguous") {
                verdict.action.clone()
            } else {
                "edit".into()
            };
            let reason = if verdict.reason.is_empty() {
                format!(
                    "follows {} -> {}",
                    resolved
                        .as_ref()
                        .and_then(|r| r.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    to.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                )
            } else {
                verdict.reason.clone()
            };
            return Verdict {
                action,
                edits,
                reason,
                ..verdict
            };
        }
        if resolved
            .as_ref()
            .is_some_and(|r| path_exists(self.buffers, r))
        {
            return Verdict {
                action: "keep".into(),
                edits: Vec::new(),
                reason: format!("points to {target}, a file this plan does not rename"),
                ..verdict
            };
        }
        let reason = if verdict.reason.is_empty() {
            format!("the link's target {target} is not a file here; renamed with the table")
        } else {
            verdict.reason.clone()
        };
        Verdict { reason, ..verdict }
    }

    fn overlaps(&mut self, file: &mut PlanFile) {
        let unique: BTreeSet<TextEdit> = file.edits.iter().cloned().collect();
        file.edits = unique.into_iter().collect();
        for pair in file.edits.windows(2) {
            let (first, second) = (&pair[0], &pair[1]);
            if second.0 < first.1 {
                self.refused.push(json!({"file": file.label, "s": file.s, "reason": format!(
                    "two edits overlap at offset {} ({} -> {} and {} -> {}); edit this file by hand",
                    second.0, py_repr(&first.2), py_repr(&first.3), py_repr(&second.2), py_repr(&second.3))}));
                file.edits.clear();
                return;
            }
        }
    }

    fn workbook(&mut self, row: &RefRow, location: &str, s: usize) {
        let Some(rename) = self.by_asset.get(&row.asset).cloned() else {
            return;
        };
        let file = absolute_file(location, &row.path);
        let datasource = row
            .context
            .strip_prefix("data source ")
            .unwrap_or(&row.context)
            .to_string();
        let mut entry = Map::new();
        entry.insert("s".into(), json!(s));
        entry.insert("path".into(), json!(row.path));
        entry.insert("file".into(), json!(posix(&file)));
        entry.insert("datasource".into(), json!(datasource));
        entry.insert("relation".into(), json!(row.text));
        entry.insert("table".into(), json!(rename.old));
        entry.insert("new".into(), json!(rename.new_name()));
        entry.insert(
            "command".into(),
            json!(workbook_command(&file, &datasource, &rename)),
        );
        if !self.workbooks.contains(&entry) {
            self.workbooks.push(entry);
        }
    }

    /// With `edit_workbooks`: plan each workbook's patches now, in memory, and record the hashes
    /// the apply must see before and after.
    fn plan_workbooks(&mut self) -> Vec<Value> {
        let mut by_file: indexmap::IndexMap<String, Vec<Map<String, Value>>> =
            indexmap::IndexMap::new();
        for entry in &self.workbooks {
            by_file
                .entry(entry["file"].as_str().unwrap_or("").to_string())
                .or_default()
                .push(entry.clone());
        }
        let mut out = Vec::new();
        for (file, entries) in by_file {
            match patch_chain(Path::new(&file), &entries) {
                Ok(planned) => out.push(planned),
                Err(reason) => self
                    .refused
                    .push(json!({"file": file, "s": entries[0]["s"], "reason": reason})),
            }
        }
        out
    }

    fn assemble(mut self, files: Vec<PlanFile>, targets: &BTreeMap<String, Target>) -> Value {
        let mut stale: Vec<(usize, String, String)> = files
            .iter()
            .filter(|f| !f.stale.is_empty())
            .map(|f| (f.s, f.label.clone(), f.stale.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        stale.dedup();
        let workbook_files = if self.options.edit_workbooks {
            self.plan_workbooks()
        } else {
            Vec::new()
        };
        let mut refused: Vec<Value> = stale
            .iter()
            .map(|(s, label, reason)| json!({"s": s, "file": label, "reason": reason}))
            .collect();
        refused.extend(self.refused.iter().cloned());
        let mut written: Vec<&PlanFile> = files
            .iter()
            .filter(|f| (!f.edits.is_empty() || f.rename_to.is_some()) && f.stale.is_empty())
            .collect();
        written.sort_by(|a, b| (a.s, &a.label).cmp(&(b.s, &b.label)));
        let file_entries: Vec<Value> = written
            .iter()
            .map(|f| {
                json!({"file": posix(&f.path), "s": f.s, "path": f.label, "sha256": f.sha256, "generated": f.generated,
                       "edits": f.edits.iter().map(|(start, end, old, new)| json!({"offset": start, "length": end - start, "old": old, "new": new})).collect::<Vec<_>>(),
                       "rename_to": f.rename_to.as_ref().map(|p| posix(p))})
            })
            .collect();
        let order = |kind: &str| KIND_ORDER.iter().position(|k| *k == kind).unwrap_or(99);
        let group = |item: &Map<String, Value>| {
            if item.get("generated").and_then(Value::as_bool) == Some(true) {
                "generated".to_string()
            } else {
                item["kind"].as_str().unwrap_or("").to_string()
            }
        };
        self.items.sort_by(|a, b| {
            let key = |i: &Map<String, Value>| {
                (
                    order(&group(i)),
                    i["s"].as_u64().unwrap_or(0),
                    i["path"].as_str().unwrap_or("").to_string(),
                    i["line"].as_u64().unwrap_or(0),
                    i["col"].as_u64().unwrap_or(0),
                )
            };
            key(a).cmp(&key(b))
        });
        let patched: BTreeSet<String> = workbook_files
            .iter()
            .filter_map(|w| w["file"].as_str().map(str::to_string))
            .collect();
        for entry in &self.workbooks {
            let file = entry["file"].as_str().unwrap_or("");
            let routed = patched.contains(file);
            let mut item = Map::new();
            item.insert("kind".into(), json!("workbook_relation"));
            item.insert("s".into(), entry["s"].clone());
            item.insert("path".into(), entry["path"].clone());
            item.insert("line".into(), json!(0));
            item.insert("col".into(), json!(0));
            item.insert(
                "text".into(),
                json!(clip(&format!(
                    "{}: {}",
                    entry["datasource"].as_str().unwrap_or(""),
                    entry["relation"].as_str().unwrap_or("")
                ))),
            );
            item.insert(
                "action".into(),
                json!(if routed { "patch_workbook" } else { "workbook" }),
            );
            item.insert("table".into(), entry["table"].clone());
            item.insert(
                "reason".into(),
                if routed {
                    json!("patched by --apply with the verified swap-datasource patch (re-parsed and diffed)")
                } else {
                    entry["command"].clone()
                },
            );
            self.items.push(item);
        }
        let mut by_action: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
        for item in &self.items {
            *by_action
                .entry(item["action"].as_str().unwrap_or("").to_string())
                .or_default() += 1;
            *by_kind.entry(group(item)).or_default() += 1;
        }
        let mut warnings = Vec::new();
        for rename in &self.renames {
            if self
                .index
                .asset(&rename.new_name().to_lowercase())
                .is_some()
            {
                warnings.push(format!(
                    "{} is already a table the index knows: after the rename its references and the renamed table's read the same",
                    rename.new_name()
                ));
            }
        }
        if self.options.edit_generated && written.iter().any(|f| f.generated) {
            warnings.push("generated files are edited by hand (--edit-generated): regenerate them when you can".to_string());
        }
        let mut gap_rows = self.index.reference_gaps();
        gap_rows.retain(|g| (g.source == BUFFER_SOURCE) == self.buffers.is_some());
        let mut unknown: Vec<Value> = gap_rows
            .iter()
            .take(20)
            .map(|g| json!({"what": format!("references in {}", g.scope), "reason": g.reason}))
            .collect();
        if gap_rows.len() > 20 {
            unknown.push(json!({"what": format!("{} more reference gap(s)", gap_rows.len() - 20),
                                "reason": "more unscanned or unreadable files in the index were omitted from this list"}));
        }
        let roots = if self.buffers.is_some() {
            unknown.push(json!({"what": "other sources", "reason": "this preview covers only the supplied reference buffers"}));
            Vec::new()
        } else {
            unknown.push(json!({"what": "files outside the ingested folders",
                                "reason": "only the files the index searched are planned; --check searches the same folders again, so a reference added since the index read them is caught there"}));
            index_roots(self.index)
        };
        let all_targets: Vec<Target> = targets.values().cloned().collect();
        let others = others(&all_targets, &self.renames);
        let by_hand = self.check_by_hand();
        let summary = json!({
            "references": self.items.len(),
            "files": self.items.iter().map(|i| (i["s"].to_string(), i["path"].to_string())).collect::<BTreeSet<_>>().len(),
            "edits": file_entries.iter().map(|e| e["edits"].as_array().map_or(0, Vec::len)).sum::<usize>(),
            "files_to_edit": file_entries.iter().filter(|e| e["edits"].as_array().is_some_and(|a| !a.is_empty())).count(),
            "files_to_rename": file_entries.iter().filter(|e| !e["rename_to"].is_null()).count(),
            "workbooks_to_patch": workbook_files.len(),
            "by_action": by_action, "by_kind": by_kind,
        });
        json!({
            "rename_asset_plan": PLAN_VERSION,
            "created": now_iso(),
            "index": self.index.path.as_ref().map(|p| posix(p)),
            "options": {"edit_generated": self.options.edit_generated, "include_ambiguous": self.options.include_ambiguous,
                        "edit_workbooks": self.options.edit_workbooks},
            "actions": ACTIONS.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<Map<String, Value>>(),
            "renames": self.renames.iter().map(Rename::to_json).collect::<Vec<_>>(),
            "ready": refused.is_empty(),
            "refused": refused,
            "summary": summary,
            "locations": self.locations.iter().map(|(loc, n)| (n.to_string(), json!(loc))).collect::<Map<String, Value>>(),
            "files": file_entries,
            "references": self.items,
            "workbooks": self.workbooks,
            "workbook_patches": workbook_files,
            "check_by_hand": by_hand,
            "warnings": warnings,
            "unknown": unknown,
            "roots": roots.iter().map(|r| posix(r)).collect::<Vec<_>>(),
            "others": others.iter().map(target_json).collect::<Vec<_>>(),
        })
    }

    fn check_by_hand(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        for rename in self.renames.clone() {
            if folded(&rename.new_parts[..2]) == folded(&rename.old_parts[..2]) {
                continue;
            }
            let keys = rename.keys();
            let mut rows: Vec<(String, String, String)> = self
                .index
                .data
                .definitions
                .values()
                .filter(|d| {
                    keys.contains(&d.asset)
                        && !d.path.is_empty()
                        && d.kind != "codeowners"
                        && d.kind != "producer"
                })
                .filter_map(|d| {
                    self.index
                        .data
                        .sources
                        .get(&d.source)
                        .filter(|s| self.buffers.is_none() || s.id == BUFFER_SOURCE)
                        .map(|s| (d.path.clone(), d.kind.clone(), s.location.clone()))
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            rows.sort();
            if rows.is_empty() {
                out.push(json!({"table": rename.old, "reason": "no ingested file defines it: its dataset or project is set outside the ingested code (in the warehouse, or a job's destination setting)"}));
            }
            for (path, kind, location) in rows {
                let s = self.number(&location);
                out.push(json!({"s": s, "path": path, "table": rename.old,
                                "reason": format!("defines it ({kind}): the dataset or project it builds into comes from its config (schema, database) or the project's defaults, which a rename of references does not change")}));
            }
        }
        out
    }
}

/// Run each `swap-datasource` patch a workbook needs, one after another, in memory; the result
/// names the file's hash before and after.
fn patch_chain(file: &Path, entries: &[Map<String, Value>]) -> Result<Value, String> {
    let original =
        kumosql_core::fs_paths::read(file).map_err(|e| format!("cannot be read ({e})"))?;
    let name = file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut bytes = original.clone();
    let mut values_changed = 0;
    let mut changes: Vec<String> = Vec::new();
    let mut datasources: Vec<String> = Vec::new();
    let mut done: BTreeSet<(String, String)> = BTreeSet::new();
    for entry in entries {
        let datasource = entry["datasource"].as_str().unwrap_or("").to_string();
        let table = format!(
            "{}={}",
            entry["table"].as_str().unwrap_or(""),
            entry["new"].as_str().unwrap_or("")
        );
        if !done.insert((datasource.clone(), table.clone())) {
            continue;
        }
        let book = crate::bi_workbook::read_workbook(&bytes, &name)
            .map_err(|e| format!("workbook not read: {e}"))?;
        let patch = Patch::SwapDatasource {
            datasource: datasource.clone(),
            project: None,
            dataset: None,
            billing_project: None,
            tables: vec![table],
            columns: Vec::new(),
        };
        let result = wp::run(&book, &patch).map_err(|e| {
            format!(
                "the workbook patch for data source {} was refused: {e}",
                py_repr(&datasource)
            )
        })?;
        values_changed += result.values_changed;
        changes.extend(result.changes);
        datasources.push(datasource);
        bytes = result.patched;
    }
    Ok(
        json!({"file": posix(file), "s": entries[0]["s"], "path": entries[0]["path"], "datasources": datasources,
              "sha256": R::sha256(&original), "sha256_after": R::sha256(&bytes),
              "values_changed": values_changed, "changes": changes.into_iter().take(20).collect::<Vec<_>>(),
              "patches": entries.iter().map(|e| json!({"datasource": e["datasource"], "table": e["table"], "new": e["new"]})).collect::<Vec<_>>()}),
    )
}

/// The rename plan of `pairs` from the index's reference records; reads every planned file to
/// check its hash. Writes nothing.
pub fn make_plan(
    index: &AssetIndex,
    pairs: &[(String, String)],
    options: PlanOptions,
) -> Result<Value, RenameError> {
    plan_with(index, pairs, options, None)
}

/// Preview edits for the buffers indexed by [`super::ingest::rescan_references_in_memory`].
/// Supply the complete, unchanged scan. The preview has no disk plan version or writable
/// file paths and is rejected by [`apply_plan`]. Offsets count characters after any UTF-8 BOM.
pub fn make_plan_in_memory(
    index: &AssetIndex,
    pairs: &[(String, String)],
    files: &BTreeMap<String, String>,
    options: PlanOptions,
) -> Result<Value, RenameError> {
    let buffers = verified_buffers(index, files)?;
    let mut preview = plan_with(index, pairs, options, Some(&buffers))?;
    preview.as_object_mut().unwrap().remove("rename_asset_plan");
    preview["virtual_preview"] = json!(true);
    preview["index"] = Value::Null;
    for entry in preview["files"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("file");
    }
    Ok(preview)
}

fn plan_with(
    index: &AssetIndex,
    pairs: &[(String, String)],
    options: PlanOptions,
    buffers: Option<&Buffers<'_>>,
) -> Result<Value, RenameError> {
    let targets: BTreeMap<String, Target> = name_targets(index)
        .into_iter()
        .map(|t| (t.asset.clone(), t))
        .collect();
    let renames = resolve_pairs(Some(index), pairs, Some(&targets), false)?;
    let by_asset: BTreeMap<String, Rename> = renames
        .iter()
        .flat_map(|r| r.keys().into_iter().map(move |k| (k, r.clone())))
        .collect();
    if buffers.is_none()
        && index
            .data
            .refs
            .iter()
            .any(|r| r.source == BUFFER_SOURCE && by_asset.contains_key(&r.asset))
    {
        return err("virtual references require make_plan_in_memory with the scanned buffers");
    }
    let planner = Planner {
        index,
        buffers,
        renames,
        by_asset,
        options,
        locations: indexmap::IndexMap::new(),
        items: Vec::new(),
        workbooks: Vec::new(),
        refused: Vec::new(),
        rename_targets: HashMap::new(),
    };
    Ok(planner.build(&targets))
}

fn index_roots(index: &AssetIndex) -> Vec<PathBuf> {
    let mut roots: indexmap::IndexMap<String, PathBuf> = indexmap::IndexMap::new();
    for source in index.sources() {
        if let Some((found, _)) = source_roots(source) {
            for root in found {
                roots.entry(key_of(&root)).or_insert(root);
            }
        }
    }
    roots.into_values().collect()
}

fn index_workbooks(index: &AssetIndex, keys: &[String]) -> Vec<PathBuf> {
    let mut out: BTreeMap<String, PathBuf> = BTreeMap::new();
    for r in index
        .data
        .refs
        .iter()
        .filter(|r| r.kind == "workbook_relation" && keys.contains(&r.asset))
    {
        if let Some(source) = index
            .data
            .sources
            .get(&r.source)
            .filter(|s| !s.is_in_memory())
        {
            let file = absolute_file(&source.location, &r.path);
            out.insert(key_of(&file), file);
        }
    }
    out.into_values().collect()
}

// -------------------------------------------------------------------------------------------- apply

/// Read a saved plan.
pub fn load_plan(path: &Path) -> Result<Value, RenameError> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let text = kumosql_core::fs_paths::read_to_string(path).map_err(|e| {
        RenameError(format!(
            "the plan file {} cannot be read ({e}); to plan and apply in one go, put --apply after the names",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    let plan: Value = serde_json::from_str(&text)
        .map_err(|_| RenameError(format!("{name} is not a rename plan (not JSON)")))?;
    if plan.get("rename_asset_plan").and_then(Value::as_u64) != Some(PLAN_VERSION) {
        return err(format!(
            "{name} is not a rename plan of this version; make one with --plan -o FILE"
        ));
    }
    Ok(plan)
}

struct Prepared {
    label: Value,
    path: PathBuf,
    data: Option<Vec<u8>>,
    rename_to: Option<PathBuf>,
    edits: usize,
    workbook: bool,
}

fn label_of(entry: &Value) -> Value {
    json!({"s": entry.get("s").cloned().unwrap_or(Value::Null),
           "file": entry.get("path").filter(|p| p.as_str().is_some_and(|s| !s.is_empty())).cloned().unwrap_or_else(|| entry["file"].clone())})
}

fn with_reason(label: &Value, reason: String) -> Value {
    let mut out = label.as_object().cloned().unwrap_or_default();
    out.insert("reason".into(), json!(reason));
    Value::Object(out)
}

/// Write a plan's edits, file renames and (with `edit_workbooks`) workbook patches, all or nothing
/// at the check: every file must still have the plan's SHA-256.
///
/// Returns `applied`, `written`, `renamed`, `patched`, `refused` (nothing was written) and
/// `failed` (a write the operating system refused after others went through: those are listed,
/// the rest were not attempted).
pub fn apply_plan(plan: &Value) -> Value {
    let empty =
        || json!({"applied": false, "written": [], "renamed": [], "patched": [], "failed": []});
    if plan.get("virtual_preview").is_some() {
        let mut out = empty();
        out["refused"] = json!([{"reason": "a virtual preview cannot be applied to disk"}]);
        return out;
    }
    if plan.get("ready").and_then(Value::as_bool) != Some(true) {
        let mut out = empty();
        let refused = plan
            .get("refused")
            .filter(|r| r.as_array().is_some_and(|a| !a.is_empty()))
            .cloned()
            .unwrap_or_else(|| json!([{"reason": "the plan is not ready"}]));
        out["refused"] = refused;
        return out;
    }
    let mut refused: Vec<Value> = Vec::new();
    let mut prepared: Vec<Prepared> = Vec::new();
    for entry in plan
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let path = PathBuf::from(entry["file"].as_str().unwrap_or(""));
        let label = label_of(&entry);
        let data = match kumosql_core::fs_paths::read(&path) {
            Ok(d) => d,
            Err(e) => {
                refused.push(with_reason(&label, format!("cannot be read ({e})")));
                continue;
            }
        };
        if Some(R::sha256(&data).as_str()) != entry["sha256"].as_str() {
            refused.push(with_reason(
                &label,
                "changed since the plan was made (its sha256 no longer matches)".into(),
            ));
            continue;
        }
        let edits = entry
            .get("edits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut new_data = None;
        if !edits.is_empty() {
            let Ok(text) = String::from_utf8(data.clone()) else {
                refused.push(with_reason(&label, "not UTF-8 text".into()));
                continue;
            };
            let bom = text.starts_with('\u{feff}');
            let mut body: Vec<char> = text
                .strip_prefix('\u{feff}')
                .unwrap_or(&text)
                .chars()
                .collect();
            let mut ordered = edits.clone();
            ordered.sort_by_key(|e| std::cmp::Reverse(e["offset"].as_u64().unwrap_or(0)));
            let mut ok = true;
            for edit in ordered {
                let start = edit["offset"].as_u64().unwrap_or(0) as usize;
                let length = edit["length"].as_u64().unwrap_or(0) as usize;
                let old = edit["old"].as_str().unwrap_or("");
                let here: String = body
                    .get(start..start + length)
                    .map(|s| s.iter().collect())
                    .unwrap_or_default();
                if here != old {
                    refused.push(with_reason(
                        &label,
                        format!("offset {start} does not hold {}", py_repr(old)),
                    ));
                    ok = false;
                    break;
                }
                let new: Vec<char> = edit["new"].as_str().unwrap_or("").chars().collect();
                body.splice(start..start + length, new);
            }
            if !ok {
                continue;
            }
            let mut out = String::new();
            if bom {
                out.push('\u{feff}');
            }
            out.extend(body);
            new_data = Some(out.into_bytes());
        }
        let rename_to = entry
            .get("rename_to")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        if let Some(to) = &rename_to {
            if to.exists() && key_of(to) != key_of(&path) {
                refused.push(with_reason(
                    &label,
                    format!(
                        "cannot be renamed to {}: a file of that name exists",
                        to.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ),
                ));
                continue;
            }
        }
        prepared.push(Prepared {
            label,
            path,
            data: new_data,
            rename_to,
            edits: edits.len(),
            workbook: false,
        });
    }
    for entry in plan
        .get("workbook_patches")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let path = PathBuf::from(entry["file"].as_str().unwrap_or(""));
        let label = label_of(&entry);
        let data = match kumosql_core::fs_paths::read(&path) {
            Ok(d) => d,
            Err(e) => {
                refused.push(with_reason(&label, format!("cannot be read ({e})")));
                continue;
            }
        };
        if Some(R::sha256(&data).as_str()) != entry["sha256"].as_str() {
            refused.push(with_reason(
                &label,
                "changed since the plan was made (its sha256 no longer matches)".into(),
            ));
            continue;
        }
        let patches: Vec<Map<String, Value>> = entry
            .get("patches")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|p| p.as_object().cloned())
                    .collect()
            })
            .unwrap_or_default();
        let entries: Vec<Map<String, Value>> = patches
            .into_iter()
            .map(|mut p| {
                p.insert("s".into(), entry["s"].clone());
                p.insert("path".into(), entry["path"].clone());
                p
            })
            .collect();
        if entries.is_empty() {
            continue;
        }
        // run the same verified patches again on the file as it is now: the result must be the planned one
        let again = match patch_chain(&path, &entries) {
            Ok(v) => v,
            Err(reason) => {
                refused.push(with_reason(&label, reason));
                continue;
            }
        };
        if again["sha256_after"] != entry["sha256_after"] {
            refused.push(with_reason(
                &label,
                "the workbook patch no longer gives the planned result".into(),
            ));
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut bytes = data;
        for p in &entries {
            let book = match crate::bi_workbook::read_workbook(&bytes, &name) {
                Ok(b) => b,
                Err(e) => {
                    refused.push(with_reason(&label, format!("workbook not read: {e}")));
                    break;
                }
            };
            let patch = Patch::SwapDatasource {
                datasource: p["datasource"].as_str().unwrap_or("").to_string(),
                project: None,
                dataset: None,
                billing_project: None,
                tables: vec![format!(
                    "{}={}",
                    p["table"].as_str().unwrap_or(""),
                    p["new"].as_str().unwrap_or("")
                )],
                columns: Vec::new(),
            };
            match wp::run(&book, &patch) {
                Ok(result) => bytes = result.patched,
                Err(e) => {
                    refused.push(with_reason(
                        &label,
                        format!("the workbook patch was refused: {e}"),
                    ));
                    break;
                }
            }
        }
        if Some(R::sha256(&bytes).as_str()) != entry["sha256_after"].as_str() {
            continue; // refused above
        }
        prepared.push(Prepared {
            label,
            path,
            data: Some(bytes),
            rename_to: None,
            edits: entry["values_changed"].as_u64().unwrap_or(0) as usize,
            workbook: true,
        });
    }
    if !refused.is_empty() {
        let mut out = empty();
        out["refused"] = json!(refused);
        return out;
    }
    let (mut written, mut renamed, mut patched, mut failed) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (number, item) in prepared.iter().enumerate() {
        let outcome = (|| -> std::io::Result<()> {
            if let Some(data) = &item.data {
                crate::fsutil::write_atomic(&item.path, data)?;
                let mut entry = item.label.as_object().cloned().unwrap_or_default();
                if item.workbook {
                    entry.insert("values_changed".into(), json!(item.edits));
                    patched.push(Value::Object(entry));
                } else {
                    entry.insert("edits".into(), json!(item.edits));
                    written.push(Value::Object(entry));
                }
            }
            if let Some(to) = &item.rename_to {
                move_no_clobber(&item.path, to)?;
                let mut entry = item.label.as_object().cloned().unwrap_or_default();
                entry.insert(
                    "to".into(),
                    json!(to.file_name().map(|n| n.to_string_lossy().into_owned())),
                );
                renamed.push(Value::Object(entry));
            }
            Ok(())
        })();
        if let Err(e) = outcome {
            failed.push(with_reason(
                &item.label,
                crate::answer::clip(&format!("{e}"), 200),
            ));
            for later in &prepared[number + 1..] {
                failed.push(with_reason(
                    &later.label,
                    "not attempted after the failure above".into(),
                ));
            }
            break;
        }
    }
    json!({"applied": failed.is_empty(), "written": written, "renamed": renamed, "patched": patched, "refused": [], "failed": failed})
}

/// Rename `source` to `target`, never replacing a file already there.
fn move_no_clobber(source: &Path, target: &Path) -> std::io::Result<()> {
    if target.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "{} already exists",
                kumosql_core::fs_paths::display_path(target)
            ),
        ));
    }
    if cfg!(windows) {
        return kumosql_core::fs_paths::rename(source, target); // Windows refuses to rename onto an existing file
    }
    match kumosql_core::fs_paths::hard_link(source, target) {
        Ok(()) => kumosql_core::fs_paths::remove_file(source),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => kumosql_core::fs_paths::rename(source, target),
    }
}

// -------------------------------------------------------------------------------------------- check

/// Options of [`check`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckOptions {
    /// Pass even if generated files still name an old table.
    pub ignore_generated: bool,
    /// Pass even if a workbook data source still reads an old table.
    pub ignore_workbooks: bool,
}

/// Search `roots` again for every old name: what still needs the rename, in files, generated files
/// and workbooks.
///
/// `passed` is false when a reference needs the rename (in a generated file unless
/// `ignore_generated`; a workbook data source that still reads an old table unless
/// `ignore_workbooks`). A reference that may name another table too (`others`) is listed under
/// `ambiguous` and does not fail the check; nor does a name that needs no change.
pub fn check(
    renames: &[Rename],
    roots: &[PathBuf],
    others: &[Target],
    workbooks: &[PathBuf],
    options: CheckOptions,
) -> Value {
    check_sources(renames, roots, others, workbooks, options, None)
}

/// Check a complete virtual scan for residual references without consulting disk.
/// After editing buffers, call [`super::ingest::rescan_references_in_memory`] again
/// to establish the new hashes. Missing or stale buffers are an error.
pub fn index_check_in_memory(
    index: &AssetIndex,
    pairs: &[(String, String)],
    files: &BTreeMap<String, String>,
    options: CheckOptions,
) -> Result<Value, RenameError> {
    let buffers = verified_buffers(index, files)?;
    let targets: BTreeMap<String, Target> = name_targets(index)
        .into_iter()
        .map(|t| (t.asset.clone(), t))
        .collect();
    let renames = resolve_pairs(Some(index), pairs, Some(&targets), true)?;
    let others = others(&targets.into_values().collect::<Vec<_>>(), &renames);
    Ok(check_sources(
        &renames,
        &[PathBuf::from("memory:files")],
        &others,
        &[],
        options,
        Some(&buffers),
    ))
}

fn check_sources(
    renames: &[Rename],
    roots: &[PathBuf],
    others: &[Target],
    workbooks: &[PathBuf],
    options: CheckOptions,
    buffers: Option<&Buffers<'_>>,
) -> Value {
    let mut targets: Vec<Target> = renames.iter().map(Rename::target).collect();
    targets.extend(others.iter().cloned());
    let book = NameBook::new(targets.iter());
    let by_asset: BTreeMap<String, Rename> =
        renames.iter().map(|r| (r.old.clone(), r.clone())).collect();
    let (mut left, mut generated, mut ambiguous) = (Vec::new(), Vec::new(), Vec::new());
    let mut kept = 0;
    let mut not_searched: Vec<Value> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut found_books: BTreeMap<String, PathBuf> =
        workbooks.iter().map(|p| (key_of(p), p.clone())).collect();
    let mut numbers: indexmap::IndexMap<String, usize> = indexmap::IndexMap::new();
    let mut files = 0usize;
    let mut budget = R::MAX_TOTAL_BYTES;
    for root in roots {
        let next = numbers.len() + 1;
        let s = *numbers.entry(posix(root)).or_insert(next);
        let entries = match buffers {
            Some(files) => files
                .keys()
                .map(|p| (PathBuf::from(p), p.clone()))
                .collect(),
            None if !root.exists() => {
                not_searched
                    .push(json!({"s": s, "path": posix(root), "reason": "the folder is gone"}));
                continue;
            }
            None => R::files_under(root),
        };
        for (path, relative) in entries {
            let key = key_of(&path);
            if !seen.insert(key.clone()) {
                continue;
            }
            let lowered = relative.to_lowercase();
            if WORKBOOK_SUFFIXES.iter().any(|s| lowered.ends_with(s)) {
                found_books.entry(key).or_insert(path.clone());
                continue;
            }
            let Some(kind) = file_kind(&relative) else {
                continue;
            };
            if files >= R::MAX_FILES || budget <= 0 {
                not_searched.push(json!({"s": s, "path": relative, "reason": "more files or bytes than one search reads; later files were not searched"}));
                break;
            }
            let data = if let Some(buffers) = buffers {
                buffers[&relative].as_bytes().to_vec()
            } else {
                let size = kumosql_core::fs_paths::metadata(&path)
                    .map(|m| m.len())
                    .unwrap_or(0);
                if size > R::MAX_FILE_BYTES {
                    not_searched
                        .push(json!({"s": s, "path": relative, "reason": "larger than 2 MB"}));
                    continue;
                }
                match kumosql_core::fs_paths::read(&path) {
                    Ok(d) => d,
                    Err(e) => {
                        not_searched.push(json!({"s": s, "path": relative, "reason": format!("cannot be read ({e})")}));
                        continue;
                    }
                }
            };
            files += 1;
            budget -= data.len() as i64;
            let text = R::decode_text(&data);
            let chars: Vec<char> = text.chars().collect();
            let path_chars: Vec<char> = relative.chars().collect();
            let file_generated = is_generated(&relative);
            let mut groups: BTreeMap<(usize, String), Vec<R::Reference>> = BTreeMap::new();
            for r in scan_text(
                &text,
                &book,
                &relative,
                Some(kind),
                Some(file_generated),
                "",
            ) {
                groups
                    .entry((r.offset, r.kind.clone()))
                    .or_default()
                    .push(r);
            }
            for r in file_name_references(&relative, &book, kind, file_generated, "") {
                groups
                    .entry((r.offset, "file_name".into()))
                    .or_default()
                    .push(r);
            }
            for ((offset, kind_found), group) in groups {
                let first = &group[0];
                let source: &[char] = if kind_found == "file_name" {
                    &path_chars
                } else {
                    &chars
                };
                let assets: BTreeSet<String> = group.iter().map(|r| r.asset.clone()).collect();
                let Some(mut verdict) = judge(
                    &kind_found,
                    &first.parts,
                    source,
                    &assets,
                    &by_asset,
                    file_generated,
                    true,
                    false,
                ) else {
                    continue;
                };
                if (verdict.action == "edit" || verdict.action == "rename_file")
                    && kind_found == "markdown_link"
                {
                    if let Some(target) = link_target(&text, offset) {
                        let resolved = if has_scheme(&target) {
                            None
                        } else {
                            resolve_link(&path, &target)
                        };
                        if has_scheme(&target) || resolved.is_some_and(|r| path_exists(buffers, &r))
                        {
                            verdict = Verdict {
                                action: "keep".into(),
                                edits: Vec::new(),
                                ..verdict
                            };
                        }
                    }
                }
                if verdict.action == "keep" {
                    kept += 1;
                    continue;
                }
                let shown = if kind_found == "file_name" {
                    relative.rsplit('/').next().unwrap_or(&relative).to_string()
                } else {
                    first.text.clone()
                };
                let mut item = Map::new();
                item.insert("s".into(), json!(s));
                item.insert("path".into(), json!(relative));
                item.insert("line".into(), json!(first.line));
                item.insert("col".into(), json!(first.col));
                item.insert("kind".into(), json!(kind_found));
                item.insert("text".into(), json!(clip(&shown)));
                item.insert(
                    "table".into(),
                    json!(verdict
                        .renames
                        .iter()
                        .map(|r| r.old.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")),
                );
                if !verdict.edits.is_empty() {
                    let new = if kind_found == "file_name" {
                        let edited = with_edits(&path_chars, &verdict.edits, 0, path_chars.len());
                        edited.rsplit('/').next().unwrap_or(&edited).to_string()
                    } else {
                        with_edits(&chars, &verdict.edits, offset, offset + first.length)
                    };
                    item.insert("should_be".into(), json!(clip(&new)));
                }
                if verdict.action == "ambiguous" {
                    item.insert(
                        "may_also_name".into(),
                        json!(verdict.outside.iter().take(5).collect::<Vec<_>>()),
                    );
                    ambiguous.push(Value::Object(item));
                } else if file_generated {
                    generated.push(Value::Object(item));
                } else {
                    left.push(Value::Object(item));
                }
            }
        }
    }
    let books_seen = found_books.len();
    let (books_left, book_problems) = workbooks_left(
        &found_books.into_values().collect::<Vec<_>>(),
        renames,
        buffers,
    );
    not_searched.extend(book_problems);
    // A path that could not be searched (a folder that is gone, an unreadable file or workbook,
    // a search cut short) may still hold an old name, so the check cannot pass over it.
    let passed = left.is_empty()
        && (options.ignore_generated || generated.is_empty())
        && (options.ignore_workbooks || books_left.is_empty())
        && not_searched.is_empty();
    let counted = left.len()
        + if options.ignore_generated {
            0
        } else {
            generated.len()
        }
        + if options.ignore_workbooks {
            0
        } else {
            books_left.len()
        };
    let (check_status, answer) = if passed {
        (
            "clean",
            format!(
                "clean: no reference to the old name(s) is left in {files} file(s) under {} folder(s)",
                roots.len()
            ),
        )
    } else if counted == 0 {
        let first = &not_searched[0];
        (
            "incomplete",
            format!(
                "incomplete: {} path(s) could not be searched ({}: {})",
                not_searched.len(),
                first.get("path").map(s_of).unwrap_or_default(),
                s_of(&first["reason"])
            ),
        )
    } else {
        let unsearched = if not_searched.is_empty() {
            String::new()
        } else {
            format!("; {} path(s) not searched", not_searched.len())
        };
        (
            "old references left",
            format!(
                "{counted} old reference(s) left: {} in files, {} in generated files, {} workbook data source(s){unsearched}",
                left.len(),
                generated.len(),
                books_left.len()
            ),
        )
    };
    let mut next = Vec::new();
    if !left.is_empty() {
        next.push("refresh the asset index and generate a new rename plan, or edit the remaining references by hand".to_string());
    }
    if !generated.is_empty() && !options.ignore_generated {
        next.push("regenerate the generated files (dbt compile, dataform compile), or plan with --edit-generated; --ignore-generated lets the check pass over them".into());
    }
    if !books_left.is_empty() && !options.ignore_workbooks {
        next.push("change each workbook with the command listed under workbooks (or plan with --edit-workbooks); --ignore-workbooks lets the check pass over them".into());
    }
    if !not_searched.is_empty() {
        next.push("fix the missing or unreadable paths listed under not_searched (or pass --root for the moved folder) and run --check again".into());
    }
    json!({
        "check": check_status,
        "passed": passed,
        "answer": answer,
        "renames": renames.iter().map(|r| json!({"old": r.old, "new": r.new_name()})).collect::<Vec<_>>(),
        "left": left,
        "generated": generated,
        "workbooks": books_left,
        "ambiguous": ambiguous,
        "kept": kept,
        "searched": {"files": files, "workbooks": books_seen,
                     "roots": numbers.iter().map(|(root, n)| (n.to_string(), json!(root))).collect::<Map<String, Value>>()},
        "not_searched": not_searched,
        "next": next,
    })
}

fn same_table(key: &str, rename: &Rename) -> bool {
    if key == rename.old || rename.keys().iter().any(|k| k == key) {
        return true;
    }
    let parts: Vec<&str> = key.split('.').collect();
    let old: Vec<String> = rename
        .old_parts
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| p.to_lowercase())
        .collect();
    parts.len() >= 2
        && parts.len() < old.len()
        && old[old.len() - parts.len()..]
            .iter()
            .map(String::as_str)
            .eq(parts.iter().copied())
}

fn workbooks_left(
    files: &[PathBuf],
    renames: &[Rename],
    buffers: Option<&Buffers<'_>>,
) -> (Vec<Value>, Vec<Value>) {
    let mut left: Vec<Value> = Vec::new();
    let mut problems = Vec::new();
    let mut sorted: Vec<&PathBuf> = files.iter().collect();
    sorted.sort_by_key(|p| posix(p));
    sorted.dedup();
    for file in sorted {
        let book = match buffers {
            Some(buffers) => {
                let label = posix(file);
                crate::bi_workbook::read_workbook(buffers[&label].as_bytes(), &label)
            }
            None if !file.exists() => continue, // a workbook that is gone reads nothing
            None => crate::bi_workbook::open_workbook(file),
        };
        let view = match book {
            Ok(book) => book.view(),
            Err(e) => {
                problems.push(json!({"path": posix(file), "reason": format!("workbook not read: {}", crate::answer::clip(&e.0, 160))}));
                continue;
            }
        };
        for entry in crate::bi_workbook::tables_read(&view) {
            for table in &entry.tables {
                let Some(name) = table_name(&table.table) else {
                    continue;
                };
                for rename in renames {
                    if same_table(&name.key, rename) {
                        let mut item = json!({"datasource": entry.datasource, "relation": table.relation,
                                          "table": rename.old});
                        if buffers.is_some() {
                            item["path"] = json!(posix(file));
                        } else {
                            item["file"] = json!(posix(file));
                            item["command"] =
                                json!(workbook_command(file, &entry.datasource, rename));
                        }
                        if !left.contains(&item) {
                            left.push(item);
                        }
                    }
                }
            }
        }
    }
    (left, problems)
}

/// [`check`] for a saved plan: its renames, its other tables, its workbooks and its roots (or
/// `roots` when given).
pub fn plan_check(
    plan: &Value,
    roots: &[PathBuf],
    options: CheckOptions,
) -> Result<Value, RenameError> {
    if plan.get("virtual_preview").is_some() {
        return err("use index_check_in_memory for a virtual preview");
    }
    let renames: Vec<Rename> = plan
        .get("renames")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(Rename::from_json)
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    let others: Vec<Target> = plan
        .get("others")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(target_from_json)
                .collect::<Option<Vec<_>>>()
        })
        .unwrap_or(Some(Vec::new()))
        .ok_or_else(|| RenameError("the plan's other tables are not readable".into()))?;
    let books: Vec<PathBuf> = plan
        .get("workbooks")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|w| w["file"].as_str().map(PathBuf::from))
                .collect()
        })
        .unwrap_or_default();
    let roots: Vec<PathBuf> = if roots.is_empty() {
        plan.get("roots")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        roots.to_vec()
    };
    Ok(check(&renames, &roots, &others, &books, options))
}

/// [`check`] for names, with the index's folders, other tables and workbooks (`roots` replace the
/// folders when given).
pub fn index_check(
    index: &AssetIndex,
    pairs: &[(String, String)],
    roots: &[PathBuf],
    options: CheckOptions,
) -> Result<Value, RenameError> {
    let targets: BTreeMap<String, Target> = name_targets(index)
        .into_iter()
        .map(|t| (t.asset.clone(), t))
        .collect();
    let renames = resolve_pairs(Some(index), pairs, Some(&targets), true)?;
    let keys: Vec<String> = renames.iter().flat_map(Rename::keys).collect();
    if roots.is_empty()
        && index
            .data
            .refs
            .iter()
            .any(|r| r.source == BUFFER_SOURCE && keys.contains(&r.asset))
    {
        return err("virtual references require index_check_in_memory with the scanned buffers");
    }
    let all: Vec<Target> = targets.values().cloned().collect();
    let others = others(&all, &renames);
    let roots: Vec<PathBuf> = if roots.is_empty() {
        index_roots(index)
    } else {
        roots.to_vec()
    };
    Ok(check(
        &renames,
        &roots,
        &others,
        &index_workbooks(index, &keys),
        options,
    ))
}

// ------------------------------------------------------------------------------------- text for people

fn left_alone(actions: &Value) -> String {
    let words = [
        ("regenerate", "to regenerate"),
        ("ambiguous", "ambiguous"),
        ("by_hand", "to change by hand"),
        ("workbook", "workbook data source(s) for workbook patch"),
    ];
    words
        .iter()
        .filter_map(|(action, word)| {
            actions
                .get(*action)
                .and_then(Value::as_u64)
                .filter(|n| *n > 0)
                .map(|n| format!("{n} {word}"))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn s_of(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A plan as text, grouped by kind.
pub fn render_plan(plan: &Value, limit: usize) -> String {
    let summary = &plan["summary"];
    let renames = plan["renames"].as_array().cloned().unwrap_or_default();
    let mut lines = vec![format!(
        "RENAME PLAN: {} table(s); {} reference(s) in {} file(s). --apply would make {} edit(s) in {} file(s), rename {} file(s) and patch {} workbook(s).",
        renames.len(),
        s_of(&summary["references"]),
        s_of(&summary["files"]),
        s_of(&summary["edits"]),
        s_of(&summary["files_to_edit"]),
        s_of(&summary["files_to_rename"]),
        summary["workbooks_to_patch"].as_u64().unwrap_or(0)
    )];
    lines.extend(
        renames
            .iter()
            .map(|r| format!("  {} -> {}", s_of(&r["old"]), s_of(&r["new"]))),
    );
    let mut groups: indexmap::IndexMap<String, Vec<&Value>> = indexmap::IndexMap::new();
    let references = plan["references"].as_array().cloned().unwrap_or_default();
    for item in &references {
        let group = if item.get("generated").and_then(Value::as_bool) == Some(true) {
            "generated".to_string()
        } else {
            s_of(&item["kind"])
        };
        groups.entry(group).or_default().push(item);
    }
    let mut names: Vec<&String> = groups.keys().collect();
    names.sort_by_key(|g| KIND_ORDER.iter().position(|k| k == g).unwrap_or(99));
    for group in names {
        let items = &groups[group];
        lines.push(String::new());
        lines.push(format!("{} ({}):", kind_title(group), items.len()));
        for item in items.iter().take(limit) {
            let line = item["line"].as_u64().unwrap_or(0);
            let place = if line > 0 {
                format!(
                    "[{}] {}:{}:{}",
                    s_of(&item["s"]),
                    s_of(&item["path"]),
                    line,
                    s_of(&item["col"])
                )
            } else {
                format!("[{}] {}", s_of(&item["s"]), s_of(&item["path"]))
            };
            let change = match item.get("new") {
                Some(new) => format!("{}  ->  {}", s_of(&item["text"]), s_of(new)),
                None => s_of(&item["text"]),
            };
            let action = s_of(&item["action"]);
            let tag = if action == "edit" || action == "rename_file" {
                String::new()
            } else {
                format!("  [{action}]")
            };
            lines.push(format!("  {place}  {change}{tag}"));
            if let Some(reason) = item.get("reason").filter(|r| !s_of(r).is_empty()) {
                lines.push(format!("      {}", s_of(reason)));
            }
        }
        if items.len() > limit {
            lines.push(format!(
                "  ... {} more (raise --limit, or see --json / -o PLAN.json)",
                items.len() - limit
            ));
        }
    }
    if let Some(by_hand) = plan["check_by_hand"].as_array().filter(|a| !a.is_empty()) {
        lines.push(String::new());
        lines.push("check by hand:".into());
        for c in by_hand {
            let place = if c.get("path").is_some_and(|p| !s_of(p).is_empty()) {
                format!("[{}] {}", s_of(&c["s"]), s_of(&c["path"]))
            } else {
                s_of(&c["table"])
            };
            lines.push(format!("  {place}: {}", s_of(&c["reason"])));
        }
    }
    if let Some(warnings) = plan["warnings"].as_array().filter(|a| !a.is_empty()) {
        lines.push(String::new());
        lines.push("warnings:".into());
        lines.extend(warnings.iter().map(|w| format!("  ! {}", s_of(w))));
    }
    if let Some(unknown) = plan["unknown"].as_array().filter(|a| !a.is_empty()) {
        lines.push(String::new());
        lines.push("unknown:".into());
        lines.extend(
            unknown
                .iter()
                .map(|u| format!("  ? {}: {}", s_of(&u["what"]), s_of(&u["reason"]))),
        );
    }
    lines.push(String::new());
    lines.push("folders:".into());
    if let Some(locations) = plan["locations"].as_object() {
        let mut items: Vec<(&String, &Value)> = locations.iter().collect();
        items.sort_by_key(|(n, _)| n.parse::<usize>().unwrap_or(0));
        lines.extend(
            items
                .into_iter()
                .map(|(n, loc)| format!("  [{n}] {}", s_of(loc))),
        );
    }
    lines.push(String::new());
    if plan["ready"].as_bool() == Some(true) {
        let alone = left_alone(&summary["by_action"]);
        lines.push(format!(
            "READY. Nothing was written (this is a plan).{}",
            if alone.is_empty() {
                String::new()
            } else {
                format!(" Left alone by --apply: {alone}.")
            }
        ));
    } else {
        let refused = plan["refused"].as_array().cloned().unwrap_or_default();
        lines.push(format!(
            "NOT READY: --apply would refuse ({} problem(s)); nothing was written:",
            refused.len()
        ));
        lines.extend(refused.iter().take(limit).map(|r| {
            format!(
                "  [{}] {}: {}",
                s_of(&r["s"]),
                s_of(&r["file"]),
                s_of(&r["reason"])
            )
        }));
        if refused.iter().any(|r| {
            let reason = s_of(&r["reason"]);
            reason.contains("changed since") || reason.contains("cannot be read now")
        }) {
            lines.push(
                "Refresh the asset index or enable rescanning, then generate a new plan.".into(),
            );
        }
    }
    lines.join("\n")
}

/// A check result as text.
pub fn render_check(result: &Value, limit: usize) -> String {
    let passed = result["passed"].as_bool() == Some(true);
    let mut lines = vec![format!(
        "{}{}",
        if passed {
            "CHECK PASSED: "
        } else {
            "CHECK FAILED: "
        },
        s_of(&result["answer"])
    )];
    for (title, key) in [
        ("left", "left"),
        ("in generated files", "generated"),
        (
            "ambiguous (not counted: they may name another table)",
            "ambiguous",
        ),
    ] {
        let items = result[key].as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            continue;
        }
        lines.push(String::new());
        lines.push(format!("{title} ({}):", items.len()));
        for item in items.iter().take(limit) {
            let line = item["line"].as_u64().unwrap_or(0);
            let place = if line > 0 {
                format!(
                    "[{}] {}:{}:{}",
                    s_of(&item["s"]),
                    s_of(&item["path"]),
                    line,
                    s_of(&item["col"])
                )
            } else {
                format!("[{}] {}", s_of(&item["s"]), s_of(&item["path"]))
            };
            let should = item
                .get("should_be")
                .map(|s| format!("  (should be {})", s_of(s)))
                .unwrap_or_default();
            lines.push(format!(
                "  {place}  {}  {}{should}",
                s_of(&item["kind"]),
                s_of(&item["text"])
            ));
        }
        if items.len() > limit {
            lines.push(format!("  ... {} more (see --json)", items.len() - limit));
        }
    }
    let books = result["workbooks"].as_array().cloned().unwrap_or_default();
    if !books.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "workbook data sources still reading an old table ({}):",
            books.len()
        ));
        for w in books.iter().take(limit) {
            lines.push(format!(
                "  {}: {} reads {}\n      {}",
                s_of(&w["file"]),
                s_of(&w["datasource"]),
                s_of(&w["table"]),
                s_of(&w["command"])
            ));
        }
    }
    let not_searched = result["not_searched"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !not_searched.is_empty() {
        lines.push(String::new());
        lines.push(format!("not searched ({}):", not_searched.len()));
        lines.extend(
            not_searched
                .iter()
                .take(limit)
                .map(|n| format!("  {}: {}", s_of(&n["path"]), s_of(&n["reason"]))),
        );
        if not_searched.len() > limit {
            lines.push(format!(
                "  ... {} more (see --json)",
                not_searched.len() - limit
            ));
        }
    }
    if let Some(roots) = result["searched"]["roots"]
        .as_object()
        .filter(|r| !r.is_empty())
    {
        lines.push(String::new());
        lines.push("folders:".into());
        let mut items: Vec<(&String, &Value)> = roots.iter().collect();
        items.sort_by_key(|(n, _)| n.parse::<usize>().unwrap_or(0));
        lines.extend(
            items
                .into_iter()
                .map(|(n, root)| format!("  [{n}] {}", s_of(root))),
        );
    }
    if let Some(next) = result["next"].as_array().filter(|n| !n.is_empty()) {
        lines.push(String::new());
        lines.push("next:".into());
        lines.extend(next.iter().map(|n| format!("  {}", s_of(n))));
    }
    lines.join("\n")
}

/// An apply result as text.
pub fn render_apply(result: &Value, plan: &Value) -> String {
    let refused = result["refused"].as_array().cloned().unwrap_or_default();
    if !refused.is_empty() {
        let mut lines = vec!["REFUSED: nothing was written.".to_string()];
        lines.extend(refused.iter().map(|r| {
            format!(
                "  [{}] {}: {}",
                s_of(&r["s"]),
                s_of(&r["file"]),
                s_of(&r["reason"])
            )
        }));
        lines.push(
            "Refresh the asset index or enable rescanning, then generate and apply a new plan."
                .into(),
        );
        return lines.join("\n");
    }
    let count = |key: &str| result[key].as_array().map_or(0, Vec::len);
    let mut lines = vec![if result["applied"].as_bool() == Some(true) {
        format!(
            "APPLIED: {} file(s) edited, {} renamed, {} workbook(s) patched; each was checked against the plan's sha256 first and replaced whole.",
            count("written"),
            count("renamed"),
            count("patched")
        )
    } else {
        "APPLIED IN PART: the operating system refused a write.".to_string()
    }];
    for w in result["written"].as_array().into_iter().flatten() {
        lines.push(format!(
            "  edited  [{}] {} ({} edit(s))",
            s_of(&w["s"]),
            s_of(&w["file"]),
            s_of(&w["edits"])
        ));
    }
    for r in result["renamed"].as_array().into_iter().flatten() {
        lines.push(format!(
            "  renamed [{}] {} -> {}",
            s_of(&r["s"]),
            s_of(&r["file"]),
            s_of(&r["to"])
        ));
    }
    for p in result["patched"].as_array().into_iter().flatten() {
        lines.push(format!(
            "  patched [{}] {} ({} value(s), re-parsed and diffed)",
            s_of(&p["s"]),
            s_of(&p["file"]),
            s_of(&p["values_changed"])
        ));
    }
    for f in result["failed"].as_array().into_iter().flatten() {
        lines.push(format!(
            "  FAILED  [{}] {}: {}",
            s_of(&f["s"]),
            s_of(&f["file"]),
            s_of(&f["reason"])
        ));
    }
    let alone = left_alone(&plan["summary"]["by_action"]);
    if !alone.is_empty() {
        lines.push(format!("Left alone (see the plan): {alone}."));
    }
    lines.join("\n")
}

/// Apply a plan and check the result: `(apply result, check result, exit code)`. The exit code is
/// 0 when applied and clean, 1 when old references are left, 3 when refused or a write failed.
pub fn apply_and_check(plan: &Value, options: CheckOptions) -> (Value, Option<Value>, i32) {
    let result = apply_plan(plan);
    let refused = result["refused"].as_array().is_some_and(|r| !r.is_empty());
    let checked = if refused {
        None
    } else {
        plan_check(plan, &[], options).ok()
    };
    let failed = result["failed"].as_array().is_some_and(|f| !f.is_empty());
    let code = if refused || failed {
        EXIT_REFUSED
    } else if checked
        .as_ref()
        .is_some_and(|c| c["passed"].as_bool() == Some(true))
    {
        EXIT_OK
    } else {
        EXIT_LEFT
    };
    (result, checked, code)
}
