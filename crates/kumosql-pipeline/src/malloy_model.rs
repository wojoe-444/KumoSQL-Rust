//! A Malloy semantic model read as a whole: every source of a folder of `.malloy` files, with
//! imports followed across files, and field paths resolved through it.
//!
//! [`read_malloy_dir`] (or [`read_malloy_files`] on texts in hand) reads each file with
//! [`crate::malloy::read_malloy`], in import order, so a source may extend or join a source of a
//! file it imports:
//!
//! ```text
//! // base.malloy
//! source: customers is bigquery.table('shop.ds.customers') extend {
//!   primary_key: id
//!   dimension: region is upper(region_code)
//! }
//! // orders.malloy
//! import "base.malloy"
//! source: orders is bigquery.table('ds.orders') extend {
//!   join_one: customers with customer_id
//!   measure: revenue is amount.sum()
//! }
//! source: big_orders is orders extend { where: amount > 100 }
//! source: recent is bigquery.sql("SELECT o.id, o.amount AS total FROM ds.orders AS o")
//! ```
//!
//! Each [`MalloySourceRecord`] lists its table (connection prefix removed) or `sql: true`, the
//! source it extends, its `primary_key`, its dimensions, measures, joins and `where:` filters with
//! inherited ones included (`inherited_from` names the ancestor that defines each), and for a
//! SQL source the output columns of its query (`sql_columns: ["id", "total"]`) when they can be
//! read from the SELECT list. A `SELECT *`, an expression without a name, or SQL that does not
//! parse leaves `sql_columns` `None` with the reason in `sql_columns_unknown`: columns are never
//! guessed.
//!
//! [`resolve_fields`] follows paths such as `customers.region` (through joins at any depth) or
//! `customer.address.city` (into the records of a table, with a [`SchemaFile`]) and says whether
//! each one is `ok`, `unverified` (with why it cannot be confirmed) or `missing` (with what is
//! missing). Names match case-insensitively, as in Malloy and BigQuery.
//!
//! What cannot be read (a file over [`MAX_FILE`] bytes, an import that is not among the files, a
//! statement the reader does not recognise) is listed in [`MalloyModel::unknown`], never skipped
//! silently, and the reader never panics. Imports are followed only to files of the folder;
//! nothing is fetched or written. Sources are ordered by name then file.
//!
//! ```no_run
//! use std::path::Path;
//! use kumosql_pipeline::malloy_model::{read_malloy_dir, resolve_fields};
//! let model = read_malloy_dir(Path::new("models"));
//! let report = resolve_fields(&model, "orders", &["customers.region".to_string()], None);
//! assert_eq!(report.results.len(), 1);
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::malloy::{
    compile_ignore_globs, import_order, path_matches_ignore, read_malloy, read_run_joins,
    MalloySource, RESHAPED,
};
use crate::schema_file::{walk, SchemaFile};

/// Bytes per file read at most.
pub const MAX_FILE: u64 = crate::malloy::MAX_FILE;
/// Files read at most.
pub const MAX_FILES: usize = crate::malloy::MAX_FILES;

/// The reason [`crate::malloy::read_malloy`] gives a `sql(...)` source; a source whose query was
/// read does not repeat it.
const SQL_BASE_REASON: &str = "a source built from sql(...) or a query";

/// Every source of a set of Malloy files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyModel {
    /// Ordered by name, then file.
    pub sources: Vec<MalloySourceRecord>,
    /// The files read, relative, forward slashes, sorted.
    pub files: Vec<String>,
    /// What could not be read, sorted.
    pub unknown: Vec<MalloyUnknown>,
    /// Joins declared inside `run: <source> extend { ... }` blocks, sorted by file, line, source, alias.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_joins: Vec<MalloyRunJoinRecord>,
    /// The text of each file read, by its name in `files`.
    #[doc(hidden)]
    #[serde(skip)]
    pub texts: FileTexts,
}

/// The files' text, kept for callers that read the sources further. Never serialized, and ignored
/// when models are compared, as a model read back from JSON has none.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct FileTexts(BTreeMap<String, String>);

impl PartialEq for FileTexts {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for FileTexts {}

impl MalloyModel {
    /// What `import "spec"` in the file `from` names among the files read: `(file, text)`.
    /// With an empty `from`, `spec` is a name of `files`. A model built from its serialized form
    /// has no texts.
    pub fn import(&self, from: &str, spec: &str) -> Option<(String, String)> {
        let dir = from.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let name = normalize(&format!("{dir}/{spec}"))?;
        let text = self.texts.0.get(&name)?.clone();
        Some((name, text))
    }
}

/// A join declared inside an inline `run: <source> extend { ... }` statement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyRunJoinRecord {
    pub file: String,
    pub line: usize,
    pub source: String,
    pub alias: String,
    pub target: String,
    pub target_type: String,
    pub target_file: Option<String>,
    pub kind: String,
    pub on_columns: Vec<String>,
}

/// Something of a file that could not be read.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MalloyUnknown {
    /// The file it is about (empty: the folder as a whole).
    pub file: String,
    /// What: a source name, `line N`, `import "x.malloy"`, `file`.
    pub what: String,
    /// Why. Never quotes the file's text beyond names.
    pub reason: String,
}

/// One Malloy source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloySourceRecord {
    pub name: String,
    /// The file that defines it.
    pub file: String,
    /// The warehouse table (connection prefix removed), its own or its ancestor's.
    pub table: Option<String>,
    /// Built from `conn.sql("...")` (its own or its ancestor's).
    pub sql: bool,
    /// The source it extends.
    pub extends: Option<String>,
    pub primary_key: Option<String>,
    /// Inherited first; an own definition replaces an inherited one of the same name.
    pub dimensions: Vec<MalloyFieldRecord>,
    pub measures: Vec<MalloyFieldRecord>,
    /// Inherited first.
    pub joins: Vec<MalloyJoinRecord>,
    /// The `where:` conditions as written, inherited first.
    pub filters: Vec<String>,
    /// The names of its `view:` definitions, inherited first.
    #[serde(default)]
    pub views: Vec<String>,
    /// For a SQL source: the output columns of its SELECT list, in order, when every one is named.
    pub sql_columns: Option<Vec<String>>,
    /// For a SQL source whose columns cannot be read: why.
    pub sql_columns_unknown: Option<String>,
    /// What could not be read about this source.
    pub unknown: Vec<String>,
}

/// One `dimension:` or `measure:` of a source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyFieldRecord {
    pub name: String,
    /// As written, on one line, comments removed.
    pub expression: String,
    pub line: usize,
    /// The file where it is written.
    pub file: String,
    /// The ancestor source that defines it; `None` for the source's own.
    pub inherited_from: Option<String>,
}

/// One join of a source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MalloyJoinRecord {
    /// The name the join is used by.
    pub alias: String,
    /// The joined source's name or the joined table; empty when the reader could not tell.
    pub target: String,
    /// `source`, `table` or `unknown`.
    pub target_type: String,
    /// The file of the joined source; `None` for a table or a source not found.
    pub target_file: Option<String>,
    /// `one`, `many` or `cross`.
    pub kind: String,
    /// The columns the `on`/`with` condition reads, as written (`customer_id`, `c.id`), sorted.
    pub on_columns: Vec<String>,
    /// The ancestor source that defines it; `None` for the source's own.
    pub inherited_from: Option<String>,
    /// The condition as tokens, for planners. Never serialized or compared.
    #[serde(skip)]
    pub condition: crate::malloy::JoinCondition,
}

// ------------------------------------------------------------------------------ reading

/// Every source of every `.malloy` file under `models_dir` (recursive, at most [`MAX_FILES`]
/// files of at most [`MAX_FILE`] bytes; symbolic links are not followed).
pub fn read_malloy_dir(models_dir: &Path) -> MalloyModel {
    read_malloy_dir_ignoring(models_dir, &[])
}

/// [`read_malloy_dir`], skipping files whose relative path matches any glob in `ignore`.
pub fn read_malloy_dir_ignoring(models_dir: &Path, ignore: &[String]) -> MalloyModel {
    let mut unknown = Vec::new();
    let ignore_patterns = match compile_ignore_globs(ignore) {
        Ok(patterns) => patterns,
        Err(reason) => {
            unknown.push(MalloyUnknown {
                file: String::new(),
                what: "ignore".into(),
                reason,
            });
            return finish(Vec::new(), Vec::new(), unknown, Vec::new());
        }
    };
    if !models_dir.is_dir() {
        unknown.push(MalloyUnknown {
            file: String::new(),
            what: "folder".into(),
            reason: "the models folder does not exist or is not a folder".into(),
        });
        return finish(Vec::new(), Vec::new(), unknown, Vec::new());
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in walkdir::WalkDir::new(models_dir).follow_links(false) {
        match entry {
            Ok(e) => {
                if e.file_type().is_file()
                    && e.path()
                        .extension()
                        .is_some_and(|x| x.eq_ignore_ascii_case("malloy"))
                {
                    let rel = relative(models_dir, e.path());
                    if !path_matches_ignore(&rel, &ignore_patterns) {
                        paths.push(e.path().to_path_buf());
                    }
                }
            }
            Err(e) => unknown.push(MalloyUnknown {
                file: e
                    .path()
                    .map(|p| relative(models_dir, p))
                    .unwrap_or_default(),
                what: "folder".into(),
                reason: "a folder entry could not be read".into(),
            }),
        }
    }
    paths.sort();
    if paths.len() > MAX_FILES {
        unknown.push(MalloyUnknown {
            file: String::new(),
            what: "folder".into(),
            reason: format!(
                "{} .malloy files; only the first {MAX_FILES} (by path) were read",
                paths.len()
            ),
        });
        paths.truncate(MAX_FILES);
    }
    let mut files = Vec::new();
    for path in paths {
        let name = relative(models_dir, &path);
        match kumosql_core::fs_paths::metadata(&path) {
            Ok(m) if m.len() > MAX_FILE => unknown.push(MalloyUnknown {
                file: name,
                what: "file".into(),
                reason: format!("over {MAX_FILE} bytes; not read"),
            }),
            Ok(_) => match kumosql_core::fs_paths::read_to_string(&path) {
                Ok(text) => files.push((name, text.trim_start_matches('\u{feff}').to_string())),
                Err(_) => unknown.push(MalloyUnknown {
                    file: name,
                    what: "file".into(),
                    reason: "could not be read as UTF-8 text".into(),
                }),
            },
            Err(_) => unknown.push(MalloyUnknown {
                file: name,
                what: "file".into(),
                reason: "could not be read".into(),
            }),
        }
    }
    read_with(files, unknown)
}

/// Every source of `files` (`(relative path, text)`); imports name other entries of `files`
/// relative to the importing file.
pub fn read_malloy_files(files: &[(String, String)]) -> MalloyModel {
    read_with(files.to_vec(), Vec::new())
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// `a/./b/../c.malloy` -> `a/c.malloy`; `None` when it climbs above the root.
fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// One file being read.
struct FileState {
    text: String,
    /// `(import text, resolved file)` in the order written.
    imports: Vec<(String, Option<String>)>,
}

fn read_with(files: Vec<(String, String)>, mut unknown: Vec<MalloyUnknown>) -> MalloyModel {
    // the files, by normalized name
    let mut states: BTreeMap<String, FileState> = BTreeMap::new();
    let mut sorted = files;
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, text) in sorted {
        let Some(key) = normalize(&name).filter(|k| !k.is_empty()) else {
            unknown.push(MalloyUnknown {
                file: name.replace('\\', "/"),
                what: "file".into(),
                reason: "a file name outside the models folder; not read".into(),
            });
            continue;
        };
        if states.len() >= MAX_FILES {
            unknown.push(MalloyUnknown {
                file: key,
                what: "file".into(),
                reason: format!("more than {MAX_FILES} files; not read"),
            });
            continue;
        }
        if text.len() as u64 > MAX_FILE {
            unknown.push(MalloyUnknown {
                file: key,
                what: "file".into(),
                reason: format!("over {MAX_FILE} bytes; not read"),
            });
            continue;
        }
        if states.contains_key(&key) {
            unknown.push(MalloyUnknown {
                file: key,
                what: "file".into(),
                reason: "given twice; the first was read".into(),
            });
            continue;
        }
        states.insert(
            key,
            FileState {
                text,
                imports: Vec::new(),
            },
        );
    }
    // imports
    let names: BTreeSet<String> = states.keys().cloned().collect();
    for (name, state) in states.iter_mut() {
        let specs = read_malloy(&state.text, &BTreeMap::new()).imports;
        let dir = name.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        for spec in specs {
            let what = format!("import {spec:?}");
            let is_url = spec
                .split_once(':')
                .is_some_and(|(scheme, _)| scheme.len() > 1 && !scheme.contains('/'));
            let target = if is_url {
                unknown.push(MalloyUnknown {
                    file: name.clone(),
                    what,
                    reason: "an import from a URL is not followed; sources it defines are unknown"
                        .into(),
                });
                None
            } else {
                match normalize(&format!("{dir}/{spec}")) {
                    Some(t) if names.contains(&t) => Some(t),
                    Some(_) => {
                        unknown.push(MalloyUnknown {
                            file: name.clone(),
                            what,
                            reason: "the imported file is not among the files read; sources it defines are unknown".into(),
                        });
                        None
                    }
                    None => {
                        unknown.push(MalloyUnknown {
                            file: name.clone(),
                            what,
                            reason: "the import points outside the models folder and is not followed; sources it defines are unknown".into(),
                        });
                        None
                    }
                }
            };
            state.imports.push((spec, target));
        }
    }
    // read each file after the files it imports
    let (order, cut) = import_order(states.keys().cloned(), |name| {
        states[name]
            .imports
            .iter()
            .filter_map(|(_, target)| target.clone())
            .collect()
    });
    for (from, to) in &cut {
        unknown.push(MalloyUnknown {
            file: from.clone(),
            what: format!("import of {to}"),
            reason: "the files import each other in a cycle; this import was not followed".into(),
        });
    }
    // name -> (file, source) each file can see: what it imports, then its own
    let mut visible: BTreeMap<String, BTreeMap<String, (String, MalloySource)>> = BTreeMap::new();
    let mut read: BTreeMap<String, Vec<MalloySource>> = BTreeMap::new();
    let mut scopes: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut exported_sources: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for name in &order {
        let state = &states[name];
        let mut imported: BTreeMap<String, (String, MalloySource)> = BTreeMap::new();
        for (_, target) in &state.imports {
            let Some(target) = target else { continue };
            if cut.contains(&(name.clone(), target.clone())) {
                continue;
            }
            if let Some(seen) = visible.get(target) {
                imported.extend(seen.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        }
        let known: BTreeMap<String, MalloySource> = imported
            .iter()
            .map(|(k, (_, s))| (k.clone(), s.clone()))
            .collect();
        let result = read_malloy(&state.text, &known);
        let sql_sources: BTreeSet<&str> = result
            .sources
            .iter()
            .filter(|s| s.sql.is_some())
            .map(|s| s.name.as_str())
            .collect();
        for (what, reason) in &result.unknown {
            if sql_sources.contains(what.as_str()) && reason.starts_with(SQL_BASE_REASON) {
                continue;
            }
            unknown.push(MalloyUnknown {
                file: name.clone(),
                what: what.clone(),
                reason: reason.clone(),
            });
        }
        let scope: BTreeMap<String, String> = imported
            .iter()
            .map(|(k, (f, _))| (k.clone(), f.clone()))
            .collect();
        let mut mine = imported;
        for source in &result.sources {
            mine.insert(source.name.clone(), (name.clone(), source.clone()));
        }
        for exported in &result.exports {
            if let Some((def_file, _)) = mine.get(exported).or_else(|| {
                mine.iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(exported))
                    .map(|(_, v)| v)
            }) {
                exported_sources
                    .entry(exported.to_lowercase())
                    .or_default()
                    .insert(def_file.clone());
            }
        }
        visible.insert(name.clone(), mine);
        scopes.insert(name.clone(), scope);
        read.insert(name.clone(), result.sources);
        // per-source notes the file-level list holds
        let notes: Vec<(String, String)> = result.unknown;
        if let Some(sources) = read.get_mut(name) {
            for source in sources.iter_mut() {
                for (what, reason) in &notes {
                    if what == &source.name && !source.unknown.contains(reason) {
                        source.unknown.push(reason.clone());
                    }
                }
            }
        }
    }
    let world = World {
        index: read
            .iter()
            .flat_map(|(file, list)| {
                list.iter()
                    .map(move |s| ((file.as_str(), s.name.as_str()), s))
            })
            .collect(),
        scopes: &scopes,
        ancestors: Default::default(),
    };
    let mut sources: Vec<MalloySourceRecord> = Vec::new();
    for (file, list) in &read {
        for source in list {
            sources.push(world.record(file, source));
        }
    }
    // the same name in several files
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for s in &sources {
        by_name
            .entry(s.name.to_lowercase())
            .or_default()
            .push(s.file.clone());
    }
    for s in &sources {
        let key = s.name.to_lowercase();
        let files = &by_name[&key];
        if files.len() > 1 {
            let others: Vec<&str> = files
                .iter()
                .filter(|f| **f != s.file)
                .map(String::as_str)
                .collect();
            let reason = match exported_sources.get(&key) {
                Some(exported) if exported.len() == 1 => {
                    let canonical = exported.iter().next().expect("one");
                    if &s.file == canonical {
                        format!(
                            "a source of the same name is also defined in {} (not exported); both are listed",
                            others.join(", ")
                        )
                    } else {
                        format!(
                            "a source of the same name is exported from {canonical}; both are listed"
                        )
                    }
                }
                _ => format!(
                    "a source of the same name is also defined in {}; both are listed",
                    others.join(", ")
                ),
            };
            unknown.push(MalloyUnknown {
                file: s.file.clone(),
                what: s.name.clone(),
                reason,
            });
        }
    }
    let mut run_joins: Vec<MalloyRunJoinRecord> = Vec::new();
    for (file, state) in &states {
        for (source, line, j) in read_run_joins(&state.text) {
            let (target, target_type, target_file) = match (&j.source, &j.table) {
                (Some(s), _) => {
                    let found = world
                        .file_of(file, &source, s)
                        .or_else(|| world.source(file, s).map(|_| file.clone()))
                        .or_else(|| scopes.get(file).and_then(|sc| sc.get(s).cloned()));
                    (s.clone(), "source", found)
                }
                (None, Some(t)) => (t.clone(), "table", None),
                (None, None) => (String::new(), "unknown", None),
            };
            run_joins.push(MalloyRunJoinRecord {
                file: file.clone(),
                line,
                source,
                alias: j.name,
                target,
                target_type: target_type.to_string(),
                target_file,
                kind: j.kind,
                on_columns: j.on_columns,
            });
        }
    }
    let mut model = finish(
        sources,
        states.keys().cloned().collect(),
        unknown,
        run_joins,
    );
    model.texts = FileTexts(
        states
            .into_iter()
            .map(|(name, state)| (name, state.text))
            .collect(),
    );
    model
}

fn finish(
    mut sources: Vec<MalloySourceRecord>,
    mut files: Vec<String>,
    mut unknown: Vec<MalloyUnknown>,
    mut run_joins: Vec<MalloyRunJoinRecord>,
) -> MalloyModel {
    sources.sort_by(|a, b| (&a.name, &a.file).cmp(&(&b.name, &b.file)));
    files.sort();
    files.dedup();
    unknown.sort();
    unknown.dedup();
    run_joins.sort_by(|a, b| {
        (&a.file, a.line, &a.source, &a.alias).cmp(&(&b.file, b.line, &b.source, &b.alias))
    });
    MalloyModel {
        sources,
        files,
        unknown,
        run_joins,
        texts: FileTexts::default(),
    }
}

/// The sources read, and which file each imported name of a file means.
struct World<'a> {
    /// `(file, name)` -> source.
    index: BTreeMap<(&'a str, &'a str), &'a MalloySource>,
    scopes: &'a BTreeMap<String, BTreeMap<String, String>>,
    /// `(file, name, ancestor)` -> [`World::ancestor_file`], so a long `extends` chain is walked
    /// once, not once per source and field.
    ancestors: std::cell::RefCell<AncestorFiles>,
}

type AncestorFiles = BTreeMap<(String, String, String), Option<String>>;

impl World<'_> {
    fn source(&self, file: &str, name: &str) -> Option<&MalloySource> {
        self.index.get(&(file, name)).copied()
    }

    /// The file whose source `name` a source of `file` called `from` means by that name.
    fn file_of(&self, file: &str, from: &str, name: &str) -> Option<String> {
        if name != from && self.source(file, name).is_some() {
            return Some(file.to_string());
        }
        self.scopes.get(file)?.get(name).cloned()
    }

    /// The file of the ancestor `ancestor` of the source `name` of `file`, walking `extends`.
    fn ancestor_file(&self, file: &str, name: &str, ancestor: &str) -> Option<String> {
        let mut memo = self.ancestors.borrow_mut();
        let key = |(f, n): &(String, String)| (f.clone(), n.clone(), ancestor.to_string());
        let mut walked: Vec<(String, String)> = Vec::new();
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut here = (file.to_string(), name.to_string());
        let found = loop {
            if let Some(known) = memo.get(&key(&here)) {
                break known.clone();
            }
            // an `extends` cycle
            if !seen.insert(here.clone()) {
                break None;
            }
            walked.push(here.clone());
            let Some(parent) = self
                .source(&here.0, &here.1)
                .and_then(|s| s.extends.clone())
            else {
                break None;
            };
            let Some(parent_file) = self.file_of(&here.0, &here.1, &parent) else {
                break None;
            };
            if parent == ancestor {
                break Some(parent_file);
            }
            here = (parent_file, parent);
        };
        for step in &walked {
            memo.insert(key(step), found.clone());
        }
        found
    }

    fn record(&self, file: &str, source: &MalloySource) -> MalloySourceRecord {
        let origin = |inherited: &Option<String>| -> String {
            match inherited {
                None => file.to_string(),
                Some(a) => self
                    .ancestor_file(file, &source.name, a)
                    .unwrap_or_default(),
            }
        };
        let mut dimensions = Vec::new();
        let mut measures = Vec::new();
        for f in &source.fields {
            let record = MalloyFieldRecord {
                name: f.name.clone(),
                expression: f.expression.clone(),
                line: f.line,
                file: origin(&f.inherited_from),
                inherited_from: f.inherited_from.clone(),
            };
            if f.kind == "measure" {
                measures.push(record);
            } else {
                dimensions.push(record);
            }
        }
        let joins = source
            .joins
            .iter()
            .map(|j| {
                let (target, target_type, target_file) = match (&j.source, &j.table) {
                    (Some(s), _) => {
                        let (scope, from) = match &j.inherited_from {
                            None => (file.to_string(), source.name.clone()),
                            Some(a) => (origin(&j.inherited_from), a.clone()),
                        };
                        let found = self.file_of(&scope, &from, s).or_else(|| {
                            // a source joining itself
                            (s == &from && self.source(&scope, s).is_some()).then(|| scope.clone())
                        });
                        (s.clone(), "source", found)
                    }
                    (None, Some(t)) => (t.clone(), "table", None),
                    (None, None) => (String::new(), "unknown", None),
                };
                MalloyJoinRecord {
                    alias: j.name.clone(),
                    target,
                    target_type: target_type.to_string(),
                    target_file,
                    kind: j.kind.clone(),
                    on_columns: j.on_columns.clone(),
                    inherited_from: j.inherited_from.clone(),
                    condition: j.condition.clone(),
                }
            })
            .collect();
        let mut unknown: Vec<String> = source.unknown.clone();
        if source.sql.is_some() {
            unknown.retain(|r| {
                !(r.starts_with(SQL_BASE_REASON)
                    || (r.starts_with("the table of ") && source.table.is_none()))
            });
        }
        let (sql_columns, sql_columns_unknown) = match &source.sql {
            None => (None, None),
            Some(sql) => match sql_columns(sql) {
                Ok(columns) => (Some(columns), None),
                Err(reason) => (None, Some(reason)),
            },
        };
        MalloySourceRecord {
            name: source.name.clone(),
            file: file.to_string(),
            table: source.table.clone(),
            sql: source.sql.is_some() && source.table.is_none(),
            extends: source.extends.clone(),
            primary_key: source.primary_key.clone(),
            dimensions,
            measures,
            joins,
            filters: source.filters.clone(),
            views: source.views.clone(),
            sql_columns,
            sql_columns_unknown,
            unknown,
        }
    }
}

/// The output column names of a query's SELECT list, or why they cannot be read.
pub fn sql_columns(sql: &str) -> Result<Vec<String>, String> {
    let input = crate::lineage_input::query_sql(sql, None).map_err(|e| e.to_string())?;
    let query = kumosql_sql::parse_query(&input)
        .map_err(|_| "the SQL could not be parsed as one query".to_string())?;
    query_columns(&query)
}

fn query_columns(query: &kumosql_sql::Query) -> Result<Vec<String>, String> {
    if !query.pipes.is_empty() {
        return Err("a pipe query: its output columns are not read".into());
    }
    set_columns(&query.body)
}

fn set_columns(body: &kumosql_sql::SetExpr) -> Result<Vec<String>, String> {
    use kumosql_sql::{SelectItem, SetExpr};
    match body {
        SetExpr::Select(select) => {
            if select.select_as.is_some() {
                return Err("SELECT AS STRUCT or AS VALUE: one value, not named columns".into());
            }
            let mut names = Vec::new();
            for item in &select.projection {
                match item {
                    SelectItem::Wildcard(_) => {
                        return Err("SELECT *: the columns depend on the tables it reads".into())
                    }
                    SelectItem::QualifiedWildcard { .. } => {
                        return Err("SELECT t.*: the columns depend on the table it reads".into())
                    }
                    SelectItem::Expr { .. } => match item.output_name() {
                        Some(name) => names.push(name),
                        None => {
                            return Err(
                                "an expression without a name (no AS alias) in the SELECT list"
                                    .into(),
                            )
                        }
                    },
                }
            }
            Ok(names)
        }
        SetExpr::Query(inner) => query_columns(inner),
        SetExpr::SetOperation {
            left,
            corresponding,
            ..
        } => {
            if corresponding.is_some() {
                return Err("a set operation with CORRESPONDING: its columns are not read".into());
            }
            set_columns(left)
        }
        SetExpr::From(_) => Err("a pipe query: its output columns are not read".into()),
    }
}

// ------------------------------------------------------------------------------ resolving

/// How a field path resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldStatus {
    /// The field exists: a dimension, measure, join or view of the source reached, or a column the
    /// schema file (or a SQL source's SELECT list) confirms.
    Ok,
    /// The path reaches a source whose columns are not known, so it cannot be confirmed.
    Unverified,
    /// Something on the path does not exist.
    Missing,
}

/// Where a path ends.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedField {
    /// The source reached (`None` past a join to an inline table).
    pub source: Option<String>,
    /// The file of the source reached.
    pub file: Option<String>,
    /// The table of the source reached, or the joined table.
    pub table: Option<String>,
    /// The field as the model or schema spells it; a record path is dotted
    /// (`customer.address.city`).
    pub field: String,
    /// `dimension`, `measure`, `join`, `view`, `column` or `sql_column`.
    pub kind: String,
}

/// One path and how it resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldResolution {
    /// As given.
    pub path: String,
    pub status: FieldStatus,
    /// `None` when `ok`; else a code: `unknown_source`, `ambiguous_source`, `empty_path`,
    /// `no_such_join`, `no_such_field`, `not_a_record`, `join_target_unknown`,
    /// `sql_columns_unknown`, `sql_column_type_unknown`, `no_schema_for_table`,
    /// `record_fields_unknown`, `source_table_unknown`, `fields_reshaped`.
    pub reason: Option<String>,
    /// The reason in words: which part of the path, on which source or table.
    pub detail: Option<String>,
    /// Where the path ends (`ok` and `unverified`).
    pub resolved_to: Option<ResolvedField>,
}

/// Every path given, in the order given.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveReport {
    /// The source the paths start from, as given.
    pub source: String,
    pub results: Vec<FieldResolution>,
}

/// Resolve each of `paths` (`alias.alias2.field`, `record.child`) from `source` through its
/// joins (and their sources' joins) and, with `schema`, the records of its table.
///
/// An unknown `source` is not an error: every path is `missing` with reason `unknown_source`, or
/// `unverified` when a file, import or statement of the model could not be read (the source may
/// be defined there).
pub fn resolve_fields(
    model: &MalloyModel,
    source: &str,
    paths: &[String],
    schema: Option<&SchemaFile>,
) -> ResolveReport {
    let wanted = source.trim().trim_matches('`');
    let matches: Vec<usize> = (0..model.sources.len())
        .filter(|&i| model.sources[i].name.eq_ignore_ascii_case(wanted))
        .collect();
    let unread = model.unknown.iter().any(|u| {
        u.what == "file"
            || u.what == "folder"
            || u.what.starts_with("import \"")
            || u.what.starts_with("line ")
    });
    let results = paths
        .iter()
        .map(|path| match matches.as_slice() {
            [] if unread => FieldResolution {
                path: path.clone(),
                status: FieldStatus::Unverified,
                reason: Some("unknown_source".into()),
                detail: Some(format!(
                    "no source named {wanted} was read, but part of the model could not be read (see unknown)"
                )),
                resolved_to: None,
            },
            [] => miss(
                path,
                "unknown_source",
                format!("no source named {wanted} in the model"),
            ),
            [one] => Walk { model, schema }.path(*one, path),
            several => {
                let files: Vec<&str> = several
                    .iter()
                    .map(|&i| model.sources[i].file.as_str())
                    .collect();
                FieldResolution {
                    path: path.clone(),
                    status: FieldStatus::Unverified,
                    reason: Some("ambiguous_source".into()),
                    detail: Some(format!(
                        "sources named {wanted} are defined in {}",
                        files.join(", ")
                    )),
                    resolved_to: None,
                }
            }
        })
        .collect();
    ResolveReport {
        source: source.to_string(),
        results,
    }
}

fn miss(path: &str, reason: &str, detail: String) -> FieldResolution {
    FieldResolution {
        path: path.to_string(),
        status: FieldStatus::Missing,
        reason: Some(reason.into()),
        detail: Some(detail),
        resolved_to: None,
    }
}

struct Walk<'a> {
    model: &'a MalloyModel,
    schema: Option<&'a SchemaFile>,
}

impl Walk<'_> {
    fn path(&self, start: usize, path: &str) -> FieldResolution {
        let parts: Vec<String> = path
            .split('.')
            .map(|p| p.trim().trim_matches('`').to_string())
            .collect();
        if parts.iter().any(String::is_empty) {
            return miss(path, "empty_path", "the path has an empty part".into());
        }
        let mut here = start;
        for (i, part) in parts.iter().enumerate() {
            let source = &self.model.sources[here];
            let last = i + 1 == parts.len();
            // `rename:`, `accept:`, `except:` (or `include`) may have removed or renamed any
            // column or inherited field: only the source's own definitions are certain
            let reshaped = source.unknown.iter().any(|r| r == RESHAPED);
            let unconfirmed = |what: &str| {
                self.unverified(
                    path,
                    source,
                    None,
                    &parts[i..].join("."),
                    "fields_reshaped",
                    format!(
                        "{} of {} is not confirmed: rename:, accept:, except: or include change which fields it has",
                        what, source.name
                    ),
                )
            };
            if let Some(join) = source
                .joins
                .iter()
                .find(|j| j.alias.eq_ignore_ascii_case(part))
            {
                if reshaped && join.inherited_from.is_some() {
                    return unconfirmed(&format!("inherited join {}", join.alias));
                }
                if last {
                    return self.ok(path, source, &join.alias, "join");
                }
                match join.target_type.as_str() {
                    "source" => {
                        let next = join.target_file.as_ref().and_then(|f| {
                            self.model.sources.iter().position(|s| {
                                s.file == *f && s.name.eq_ignore_ascii_case(&join.target)
                            })
                        });
                        match next {
                            Some(n) => here = n,
                            None => {
                                return self.unverified(
                                    path,
                                    source,
                                    None,
                                    &parts[i + 1..].join("."),
                                    "join_target_unknown",
                                    format!(
                                        "join {} of {} names source {}, which the model does not define",
                                        join.alias, source.name, join.target
                                    ),
                                )
                            }
                        }
                    }
                    "table" => {
                        return self.table_path(path, None, &join.target, &parts[i + 1..]);
                    }
                    _ => {
                        return self.unverified(
                            path,
                            source,
                            None,
                            &parts[i + 1..].join("."),
                            "join_target_unknown",
                            format!(
                                "what join {} of {} reads could not be read",
                                join.alias, source.name
                            ),
                        )
                    }
                }
                continue;
            }
            let field = source
                .dimensions
                .iter()
                .map(|f| (f, "dimension"))
                .chain(source.measures.iter().map(|f| (f, "measure")))
                .find(|(f, _)| f.name.eq_ignore_ascii_case(part));
            if let Some((field, kind)) = field {
                if reshaped && field.inherited_from.is_some() {
                    return unconfirmed(&format!("inherited {kind} {}", field.name));
                }
                if last {
                    return self.ok(path, source, &field.name, kind);
                }
                return miss(
                    path,
                    "not_a_record",
                    format!(
                        "{} is a {kind} of {}, not a join or a record",
                        field.name, source.name
                    ),
                );
            }
            if let Some(view) = source.views.iter().find(|v| v.eq_ignore_ascii_case(part)) {
                if reshaped {
                    return unconfirmed(&format!("view {view}"));
                }
                if last {
                    return self.ok(path, source, view, "view");
                }
                return miss(
                    path,
                    "not_a_record",
                    format!(
                        "{view} is a view of {}, not a join or a record",
                        source.name
                    ),
                );
            }
            if reshaped {
                return unconfirmed(part);
            }
            return self.column_path(path, source, &parts[i..]);
        }
        // unreachable: the loop returns on the last part
        miss(path, "empty_path", "the path is empty".into())
    }

    fn ok(
        &self,
        path: &str,
        source: &MalloySourceRecord,
        field: &str,
        kind: &str,
    ) -> FieldResolution {
        FieldResolution {
            path: path.to_string(),
            status: FieldStatus::Ok,
            reason: None,
            detail: None,
            resolved_to: Some(ResolvedField {
                source: Some(source.name.clone()),
                file: Some(source.file.clone()),
                table: source.table.clone(),
                field: field.to_string(),
                kind: kind.to_string(),
            }),
        }
    }

    fn unverified(
        &self,
        path: &str,
        source: &MalloySourceRecord,
        table: Option<&str>,
        field: &str,
        reason: &str,
        detail: String,
    ) -> FieldResolution {
        FieldResolution {
            path: path.to_string(),
            status: FieldStatus::Unverified,
            reason: Some(reason.into()),
            detail: Some(detail),
            resolved_to: Some(ResolvedField {
                source: Some(source.name.clone()),
                file: Some(source.file.clone()),
                table: table.map(str::to_string).or_else(|| source.table.clone()),
                field: field.to_string(),
                kind: "column".into(),
            }),
        }
    }

    /// `rest` read as a column (and record children) of the source's table or query.
    fn column_path(
        &self,
        path: &str,
        source: &MalloySourceRecord,
        rest: &[String],
    ) -> FieldResolution {
        if let Some(table) = &source.table {
            return self.table_path(path, Some(source), table, rest);
        }
        if source.sql {
            let Some(columns) = &source.sql_columns else {
                return self.unverified(
                    path,
                    source,
                    None,
                    &rest.join("."),
                    "sql_columns_unknown",
                    format!(
                        "{} is a SQL source whose columns could not be read ({})",
                        source.name,
                        source.sql_columns_unknown.as_deref().unwrap_or("unknown")
                    ),
                );
            };
            let Some(column) = columns.iter().find(|c| c.eq_ignore_ascii_case(&rest[0])) else {
                return miss(
                    path,
                    "no_such_field",
                    format!(
                        "{} is not a dimension, measure or join of {}, nor a column of its SQL",
                        rest[0], source.name
                    ),
                );
            };
            if rest.len() == 1 {
                return self.ok(path, source, column, "sql_column");
            }
            return self.unverified(
                path,
                source,
                None,
                &rest.join("."),
                "sql_column_type_unknown",
                format!(
                    "{column} is a column of the SQL of {}, but whether it is a record is not known",
                    source.name
                ),
            );
        }
        self.unverified(
            path,
            source,
            None,
            &rest.join("."),
            "source_table_unknown",
            format!(
                "{} is not a dimension, measure or join of {}, and the table it reads is unknown",
                rest[0], source.name
            ),
        )
    }

    /// `rest` read through the schema of `table`.
    fn table_path(
        &self,
        path: &str,
        source: Option<&MalloySourceRecord>,
        table: &str,
        rest: &[String],
    ) -> FieldResolution {
        let owner = match source {
            Some(s) => format!("source {} (table {table})", s.name),
            None => format!("table {table}"),
        };
        let fields = self.schema.and_then(|s| s.fields(table));
        let Some(fields) = fields else {
            let detail = match self.schema {
                None => format!("no schema file was given, so columns of {owner} cannot be confirmed"),
                Some(_) => format!(
                    "the schema file has no (single) entry for table {table}, so columns of {owner} cannot be confirmed"
                ),
            };
            return FieldResolution {
                path: path.to_string(),
                status: FieldStatus::Unverified,
                reason: Some("no_schema_for_table".into()),
                detail: Some(detail),
                resolved_to: Some(ResolvedField {
                    source: source.map(|s| s.name.clone()),
                    file: source.map(|s| s.file.clone()),
                    table: Some(table.to_string()),
                    field: rest.join("."),
                    kind: "column".into(),
                }),
            };
        };
        let parts: Vec<&str> = rest.iter().map(String::as_str).collect();
        match walk(fields, &parts) {
            Ok(_) => {
                let spelled = spelled_path(fields, &parts);
                FieldResolution {
                    path: path.to_string(),
                    status: FieldStatus::Ok,
                    reason: None,
                    detail: None,
                    resolved_to: Some(ResolvedField {
                        source: source.map(|s| s.name.clone()),
                        file: source.map(|s| s.file.clone()),
                        table: Some(table.to_string()),
                        field: spelled,
                        kind: "column".into(),
                    }),
                }
            }
            Err(m) if m.reason == "record_fields_unknown" => FieldResolution {
                path: path.to_string(),
                status: FieldStatus::Unverified,
                detail: Some(format!(
                    "the schema file does not list the fields of {} of {owner}, so {} cannot be confirmed",
                    m.resolved.join("."),
                    m.missing
                )),
                reason: Some(m.reason),
                resolved_to: Some(ResolvedField {
                    source: source.map(|s| s.name.clone()),
                    file: source.map(|s| s.file.clone()),
                    table: Some(table.to_string()),
                    field: rest.join("."),
                    kind: "column".into(),
                }),
            },
            Err(m) => {
                let at = if m.resolved.is_empty() {
                    owner
                } else {
                    format!("{} of {owner}", m.resolved.join("."))
                };
                let head = source.is_some() && m.resolved.is_empty();
                if head && rest.len() > 1 {
                    // `x.y` where x is neither a join of the source nor a column of its table
                    return miss(
                        path,
                        "no_such_join",
                        format!(
                            "{} is not a join of the source, nor a column of {at}",
                            m.missing
                        ),
                    );
                }
                let detail = if m.reason == "not_a_record" {
                    format!("{at} is not a record, so it has no field {}", m.missing)
                } else if head {
                    format!(
                        "{} is not a dimension, measure or join of the source, nor a column of {at}",
                        m.missing
                    )
                } else {
                    format!("{at} has no field {}", m.missing)
                };
                miss(path, &m.reason, detail)
            }
        }
    }
}

/// The path as the schema spells it.
fn spelled_path(fields: &[crate::schema_file::SchemaField], parts: &[&str]) -> String {
    let mut out = Vec::new();
    let mut level = fields;
    for part in parts {
        match level.iter().find(|f| f.name.eq_ignore_ascii_case(part)) {
            Some(f) => {
                out.push(f.name.clone());
                level = &f.fields;
            }
            None => out.push((*part).to_string()),
        }
    }
    out.join(".")
}
