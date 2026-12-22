//! BI workbooks as compact text, one-call questions, and patches checked by parsing the result again.
//!
//! Only Tableau is read today: `.twb` (XML) and `.twbx` (a zip holding one `.twb`). The view is a
//! [`WorkbookView`] built by the format module ([`tableau`]); [`render_text`], [`find_field`],
//! [`find_table`] and [`tables_read`] work on that view. Patches are in [`patch`].
//!
//! ```no_run
//! use kumosql_assets::bi_workbook::{open_workbook, render_text, find_field, DEFAULT_MAX_CHARS};
//! let book = open_workbook("sales_overview.twb").unwrap();
//! let view = book.view();
//! println!("{}", render_text(&view, &kumosql_assets::bi_workbook::TextOptions::default()));
//! let answer = find_field(&view, "Profit Ratio", None);
//! assert_eq!(answer.matches[0].formula.as_deref(), Some("SUM([Profit]) / SUM([Sales])"));
//! ```

pub mod patch;
pub mod refs;
pub mod tableau;
pub mod tree;
pub mod twbx;
pub mod xml_edit;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use tableau::py_repr;
pub use tableau::{
    build_view, DashboardView, DatasourceView, FieldRef, FieldView, FilterView, Overrides,
    ParameterView, RelationView, SheetView, SqlTable, WorkbookView,
};
pub use tree::XmlTree;

/// The file suffixes read as workbooks.
pub const SUFFIXES: &[&str] = &[".twb", ".twbx"];
/// The default cap of [`render_text`], in characters.
pub const DEFAULT_MAX_CHARS: usize = 12_000;

/// The file is not a workbook this module can read; the message says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct WorkbookError(pub String);

/// `.twb` or `.twbx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkbookKind {
    Twb,
    Twbx,
}

/// A loaded workbook: the bytes of its XML, where they came from, and the parsed tree.
#[derive(Debug, Clone)]
pub struct Workbook {
    /// The file name, for messages.
    pub name: String,
    pub kind: WorkbookKind,
    /// The `.twb` document's bytes.
    pub xml: Vec<u8>,
    /// The `.twb`'s name inside a `.twbx`.
    pub member: Option<String>,
    /// The whole `.twbx` archive, for a `.twbx`.
    pub package: Option<Vec<u8>>,
    /// Where it was read from, when it came from a file.
    pub path: Option<PathBuf>,
    pub tree: XmlTree,
}

fn suffix_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default()
}

fn file_name(name: &str) -> String {
    Path::new(name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(name)
        .to_string()
}

/// The declared encoding of an XML document's first bytes, lower case (`None` when not declared).
pub fn declared_encoding(data: &[u8]) -> Option<String> {
    let head: String = data
        .iter()
        .take(200)
        .map(|&b| if b.is_ascii() { b as char } else { '?' })
        .collect::<String>()
        .to_lowercase();
    let at = head.find("encoding")?;
    let rest = head[at + "encoding".len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let quote = rest.chars().next().filter(|c| *c == '\'' || *c == '"')?;
    let body = &rest[1..];
    let end = body.find(quote)?;
    let value = &body[..end];
    value
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .then(|| value.to_string())
}

/// The text of the XML bytes (a UTF-8 BOM dropped), decoded as the declaration says.
pub fn decode_xml(data: &[u8], label: &str) -> Result<String, WorkbookError> {
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    if let Some(encoding) = declared_encoding(data) {
        let normal = encoding.replace('_', "-");
        if normal != "utf-8" && normal != "utf8" {
            let Some(found) = encoding_rs::Encoding::for_label(encoding.as_bytes()) else {
                return Err(WorkbookError(format!(
                    "{label} declares the encoding {encoding}, which cannot be read"
                )));
            };
            let (text, _, bad) = found.decode(data);
            if bad {
                return Err(WorkbookError(format!(
                    "{label} is not valid {encoding} text"
                )));
            }
            return Ok(text.into_owned());
        }
    }
    String::from_utf8(data.to_vec()).map_err(|e| {
        WorkbookError(format!(
            "{label} is not valid UTF-8 (at byte {})",
            e.utf8_error().valid_up_to()
        ))
    })
}

impl Workbook {
    fn new(
        name: String,
        kind: WorkbookKind,
        xml: Vec<u8>,
        member: Option<String>,
        package: Option<Vec<u8>>,
    ) -> Result<Workbook, WorkbookError> {
        let label = match &member {
            Some(m) => format!("{name}!{m}"),
            None => name.clone(),
        };
        let text = decode_xml(&xml, &label)?;
        let tree = XmlTree::parse(&text)
            .map_err(|e| WorkbookError(format!("{label} is not well-formed XML: {e}")))?;
        if tree.tag(0) != "workbook" {
            return Err(WorkbookError(format!(
                "{label} is XML but not a Tableau workbook (its root is <{}>)",
                tree.tag(0)
            )));
        }
        Ok(Workbook {
            name,
            kind,
            xml,
            member,
            package,
            path: None,
            tree,
        })
    }

    /// `name`, or `name!member` for a `.twbx`.
    pub fn label(&self) -> String {
        match &self.member {
            Some(m) => format!("{}!{m}", self.name),
            None => self.name.clone(),
        }
    }

    /// The file's bytes as read: the archive for a `.twbx`, the XML for a `.twb`.
    pub fn original(&self) -> &[u8] {
        self.package.as_deref().unwrap_or(&self.xml)
    }

    /// The structured view of the workbook as it is.
    pub fn view(&self) -> WorkbookView {
        let mut view = build_view(&self.tree, &Overrides::default(), Some(&self.label()));
        if self.kind == WorkbookKind::Twbx {
            view.package = Some(tableau::PackageView {
                workbook: self.member.clone().unwrap_or_default(),
            });
        }
        view
    }
}

fn twbx_member(names: &[String], label: &str) -> Result<String, WorkbookError> {
    let candidates: Vec<&String> = names
        .iter()
        .filter(|n| n.to_lowercase().ends_with(".twb") && !n.ends_with('/'))
        .collect();
    let top: Vec<&String> = candidates
        .iter()
        .copied()
        .filter(|n| !n.trim_end_matches('/').contains('/'))
        .collect();
    let chosen = if top.is_empty() { &candidates } else { &top };
    if chosen.len() != 1 {
        let mut found: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
        found.sort();
        let found = if found.is_empty() {
            "none".to_string()
        } else {
            found.join(", ")
        };
        return Err(WorkbookError(format!(
            "{label} must hold exactly one .twb workbook at its top level; found {found}"
        )));
    }
    Ok(chosen[0].clone())
}

/// A workbook from bytes; `name` decides the format by its suffix.
pub fn read_workbook(data: &[u8], name: &str) -> Result<Workbook, WorkbookError> {
    let suffix = suffix_of(name);
    let label = file_name(name);
    match suffix.as_str() {
        ".twbx" => {
            let names = twbx::member_names(data).map_err(|e| {
                WorkbookError(format!(
                    "{label} is not a zip archive, so not a packaged workbook: {e}"
                ))
            })?;
            let member = twbx_member(&names, &label)?;
            let xml = twbx::read_member(data, &member)
                .map_err(|e| WorkbookError(format!("{label}: {e}")))?;
            Workbook::new(
                label,
                WorkbookKind::Twbx,
                xml,
                Some(member),
                Some(data.to_vec()),
            )
        }
        ".twb" => Workbook::new(label, WorkbookKind::Twb, data.to_vec(), None, None),
        _ => Err(WorkbookError(format!(
            "{label}: only Tableau workbooks are read ({})",
            SUFFIXES.join(", ")
        ))),
    }
}

/// Read a `.twb` or `.twbx` file.
pub fn open_workbook(path: impl AsRef<Path>) -> Result<Workbook, WorkbookError> {
    let path = path.as_ref();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string();
    if !SUFFIXES.contains(&suffix_of(&name).as_str()) {
        return Err(WorkbookError(format!(
            "{name}: only Tableau workbooks are read ({})",
            SUFFIXES.join(", ")
        )));
    }
    let data = kumosql_core::fs_paths::read(path).map_err(|e| {
        WorkbookError(format!(
            "cannot read {}: {e}",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    let mut book = read_workbook(&data, &name)?;
    book.path = Some(path.to_path_buf());
    Ok(book)
}

// ------------------------------------------------------------------------------- the lineage hook

/// One table a data source reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableRead {
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_from: Option<String>,
    /// `table` for a connection's table, `custom_sql` for a table named in custom SQL.
    pub via: String,
    pub relation: String,
}

/// Custom SQL that could not be parsed: its tables are unknown, never guessed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unparsed {
    pub relation: String,
    pub reason: String,
}

/// The tables one data source reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasourceTables {
    pub datasource: String,
    pub name: String,
    pub connection_class: Option<String>,
    pub tables: Vec<TableRead>,
    pub unparsed: Vec<Unparsed>,
}

/// The warehouse tables each data source reads, for lineage: who reads which table.
pub fn tables_read(view: &WorkbookView) -> Vec<DatasourceTables> {
    let mut out = Vec::new();
    for ds in &view.datasources {
        let mut tables = Vec::new();
        let mut unparsed = Vec::new();
        for relation in &ds.relations {
            if relation.kind == "table" {
                if let Some(table) = relation.table.as_deref().filter(|t| !t.is_empty()) {
                    tables.push(TableRead {
                        table: table.to_string(),
                        written: None,
                        completed_from: relation.completed_from.clone(),
                        via: "table".into(),
                        relation: relation.name.clone(),
                    });
                }
            } else if let Some(reason) = &relation.unparsed {
                unparsed.push(Unparsed {
                    relation: relation.name.clone(),
                    reason: reason.clone(),
                });
            } else {
                for table in relation.tables.iter().flatten() {
                    tables.push(TableRead {
                        table: table.table.clone(),
                        written: table.written.clone(),
                        completed_from: table.completed_from.clone(),
                        via: "custom_sql".into(),
                        relation: relation.name.clone(),
                    });
                }
            }
        }
        let classes: BTreeSet<&str> = ds
            .connections
            .iter()
            .filter_map(|c| c.get("class").map(String::as_str))
            .filter(|c| !c.is_empty())
            .collect();
        out.push(DatasourceTables {
            datasource: ds.caption.clone(),
            name: ds.name.clone(),
            connection_class: (!classes.is_empty())
                .then(|| classes.into_iter().collect::<Vec<_>>().join(", ")),
            tables,
            unparsed,
        });
    }
    out
}

// ------------------------------------------------------------------------------------------- find

/// A name as people type it: trimmed, brackets optional, case and spacing ignored.
pub fn norm(text: &str) -> String {
    let mut text = text.trim().to_string();
    if text.len() >= 2 && text.starts_with('[') && text.ends_with(']') && !text.contains("].[") {
        text = text[1..text.len() - 1].replace("]]", "]");
    }
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// A sheet that reaches a field only through calculated fields, with the chain of captions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Through {
    pub sheet: String,
    pub via: Vec<String>,
}

/// A filter on a field: on a sheet, or on its data source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterHit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datasource: Option<String>,
    pub summary: String,
}

/// A dashboard showing some of the sheets that use a field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashboardHit {
    pub name: String,
    pub sheets: Vec<String>,
}

/// One field or parameter [`find_field`] matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldMatch {
    pub datasource: String,
    pub name: String,
    pub caption: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datatype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    pub reads: Vec<String>,
    pub read_by: Vec<String>,
    pub sheets: Vec<String>,
    pub sheets_through_calculations: Vec<Through>,
    pub filters: Vec<FilterHit>,
    pub dashboards: Vec<DashboardHit>,
}

/// The answer of [`find_field`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindResult {
    pub query: String,
    pub matches: Vec<FieldMatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestions: Option<Vec<String>>,
}

type Key = (String, String);

/// Answer "which sheets use field X, and what is its formula?" in one call.
///
/// Matches a field or parameter by caption or internal name (case and spacing ignored, brackets
/// optional), optionally within one data source (caption or internal name). Each match lists its
/// formula (with captions, and as stored), the fields it reads, the calculated fields that read
/// it, the sheets that use it directly and those that reach it only through calculated fields
/// (with the path), the filters on it, and the dashboards showing any of those sheets. Nothing
/// matched: `matches` is empty and `suggestions` holds near names.
pub fn find_field(view: &WorkbookView, query: &str, datasource: Option<&str>) -> FindResult {
    let want = norm(query);
    let ds_filter = datasource.map(norm).filter(|d| !d.is_empty());
    let mut candidates: Vec<(String, FieldView)> = Vec::new();
    for ds in &view.datasources {
        if let Some(filter) = &ds_filter {
            if *filter != norm(&ds.caption) && *filter != norm(&ds.name) {
                continue;
            }
        }
        for item in &ds.fields {
            candidates.push((ds.caption.clone(), item.clone()));
        }
    }
    if ds_filter.as_deref().is_none_or(|f| f == "parameters") {
        for p in &view.parameters {
            candidates.push((
                tableau::PARAMETERS.to_string(),
                FieldView {
                    name: p.name.clone(),
                    caption: p.caption.clone(),
                    kind: "parameter".into(),
                    datatype: p.datatype.clone(),
                    value: p.value.clone(),
                    domain: p.domain.clone(),
                    ..FieldView::default()
                },
            ));
        }
    }
    let matches: Vec<&(String, FieldView)> = candidates
        .iter()
        .filter(|(_, item)| want == norm(&item.caption) || want == norm(&item.name))
        .collect();
    let mut result = FindResult {
        query: query.to_string(),
        matches: Vec::new(),
        suggestions: None,
    };
    if matches.is_empty() {
        let near: BTreeSet<String> = candidates
            .iter()
            .filter(|(_, item)| !want.is_empty() && norm(&item.caption).contains(&want))
            .map(|(_, item)| item.caption.clone())
            .collect();
        result.suggestions = Some(near.into_iter().take(10).collect());
        return result;
    }
    let mut reads: BTreeMap<Key, Vec<Key>> = BTreeMap::new();
    let mut captions: HashMap<Key, String> = candidates
        .iter()
        .map(|(ds, item)| ((ds.clone(), item.name.clone()), item.caption.clone()))
        .collect();
    for ds in &view.datasources {
        for item in &ds.fields {
            let key = (ds.caption.clone(), item.name.clone());
            captions.insert(key.clone(), item.caption.clone());
            reads.insert(
                key,
                item.references
                    .iter()
                    .flatten()
                    .map(|r| (r.datasource.clone(), r.name.clone()))
                    .collect(),
            );
        }
    }
    let caption_of = |key: &Key| captions.get(key).cloned().unwrap_or_else(|| key.1.clone());
    // every field `start` reads, directly or not, with the chain of captions that leads to it
    let reached = |start: &Key| -> HashMap<Key, Vec<String>> {
        let mut paths: HashMap<Key, Vec<String>> = HashMap::new();
        let mut todo: VecDeque<(Key, Vec<String>)> = VecDeque::from([(start.clone(), Vec::new())]);
        while let Some((node, path)) = todo.pop_front() {
            for next in reads.get(&node).into_iter().flatten() {
                if !paths.contains_key(next) && next != start {
                    let mut chain = path.clone();
                    chain.push(caption_of(&node));
                    paths.insert(next.clone(), chain.clone());
                    todo.push_back((next.clone(), chain));
                }
            }
        }
        paths
    };
    for (ds_caption, item) in matches {
        let key = (ds_caption.clone(), item.name.clone());
        let mut read_by: Vec<String> = reads
            .iter()
            .filter(|(_, targets)| targets.contains(&key))
            .map(|(k, _)| caption_of(k))
            .collect();
        read_by.sort();
        let mut direct = Vec::new();
        let mut through = Vec::new();
        for sheet in &view.worksheets {
            let uses: Vec<Key> = sheet
                .fields
                .iter()
                .map(|f| (f.datasource.clone(), f.name.clone()))
                .collect();
            if uses.contains(&key) {
                direct.push(sheet.name.clone());
                continue;
            }
            let mut via: Option<Vec<String>> = None;
            for used in &uses {
                if let Some(path) = reached(used).get(&key) {
                    if via.as_ref().is_none_or(|v| path.len() < v.len()) {
                        via = Some(path.clone());
                    }
                }
            }
            if let Some(via) = via {
                through.push(Through {
                    sheet: sheet.name.clone(),
                    via,
                });
            }
        }
        let mut filters = Vec::new();
        for sheet in &view.worksheets {
            for filt in &sheet.filters {
                if (filt.datasource.as_str(), filt.field.as_str())
                    == (key.0.as_str(), key.1.as_str())
                {
                    filters.push(FilterHit {
                        sheet: Some(sheet.name.clone()),
                        datasource: None,
                        summary: filt.summary.clone(),
                    });
                }
            }
        }
        for ds in &view.datasources {
            for filt in &ds.filters {
                if (filt.datasource.as_str(), filt.field.as_str())
                    == (key.0.as_str(), key.1.as_str())
                {
                    filters.push(FilterHit {
                        sheet: None,
                        datasource: Some(ds.caption.clone()),
                        summary: filt.summary.clone(),
                    });
                }
            }
        }
        let shown: HashSet<&String> = direct
            .iter()
            .chain(through.iter().map(|t| &t.sheet))
            .collect();
        let dashboards = view
            .dashboards
            .iter()
            .filter(|d| d.sheets.iter().any(|s| shown.contains(s)))
            .map(|d| DashboardHit {
                name: d.name.clone(),
                sheets: d
                    .sheets
                    .iter()
                    .filter(|s| shown.contains(s))
                    .cloned()
                    .collect(),
            })
            .collect();
        result.matches.push(FieldMatch {
            datasource: ds_caption.clone(),
            name: item.name.clone(),
            caption: item.caption.clone(),
            kind: item.kind.clone(),
            formula: item.formula.clone(),
            formula_raw: item.formula_raw.clone(),
            value: item.value.clone(),
            datatype: item.datatype.clone(),
            default_format: item.default_format.clone(),
            remote: item.remote.clone(),
            reads: item
                .references
                .iter()
                .flatten()
                .map(|r| {
                    if &r.datasource == ds_caption {
                        r.caption.clone()
                    } else {
                        format!("{}.{}", r.datasource, r.caption)
                    }
                })
                .collect(),
            read_by,
            sheets: direct,
            sheets_through_calculations: through,
            filters,
            dashboards,
        });
    }
    result
}

/// A data source that reads the table [`find_table`] asked about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableHit {
    pub datasource: String,
    #[serde(flatten)]
    pub read: TableRead,
}

/// Custom SQL that could not be parsed, so might read the table too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownRead {
    pub datasource: String,
    pub relation: String,
    pub reason: String,
}

/// The answer of [`find_table`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindTableResult {
    pub query: String,
    pub reads: Vec<TableHit>,
    pub sheets: Vec<String>,
    pub dashboards: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown: Vec<UnknownRead>,
}

/// Which data sources read a warehouse table (`dataset.table` or `project.dataset.table`; a suffix
/// matches), and which sheets and dashboards use those data sources.
pub fn find_table(view: &WorkbookView, table: &str) -> FindTableResult {
    let want = table.trim().trim_matches('`').to_lowercase();
    let all = tables_read(view);
    let mut hits = Vec::new();
    for entry in &all {
        for item in &entry.tables {
            let name = item.table.to_lowercase();
            if name == want || name.ends_with(&format!(".{want}")) {
                hits.push(TableHit {
                    datasource: entry.datasource.clone(),
                    read: item.clone(),
                });
            }
        }
    }
    let names: HashSet<&String> = hits.iter().map(|h| &h.datasource).collect();
    let sheets: Vec<String> = view
        .worksheets
        .iter()
        .filter(|s| s.datasources.iter().any(|d| names.contains(d)))
        .map(|s| s.name.clone())
        .collect();
    let dashboards = view
        .dashboards
        .iter()
        .filter(|d| d.sheets.iter().any(|s| sheets.contains(s)))
        .map(|d| d.name.clone())
        .collect();
    let unknown = all
        .iter()
        .flat_map(|e| {
            e.unparsed.iter().map(|u| UnknownRead {
                datasource: e.datasource.clone(),
                relation: u.relation.clone(),
                reason: u.reason.clone(),
            })
        })
        .collect();
    FindTableResult {
        query: table.to_string(),
        reads: hits,
        sheets,
        dashboards,
        unknown,
    }
}

// ------------------------------------------------------------------------------------------- text

/// `12345` -> `12,345`.
pub fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

fn clip_lines(lines: &[String], max_chars: usize, hint: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut used = 0;
    for (number, line) in lines.iter().enumerate() {
        if used + chars(line) + 1 > max_chars {
            let rest = &lines[number..];
            let cut: usize = rest.iter().map(|l| chars(l) + 1).sum();
            out.push(format!(
                "... cut: {} more lines ({} characters) past the {}-character cap; {hint}",
                rest.len(),
                thousands(cut),
                thousands(max_chars)
            ));
            break;
        }
        out.push(line.clone());
        used += chars(line) + 1;
    }
    out.join("\n")
}

fn list(items: &[String]) -> String {
    list_limit(items, 40)
}

fn list_limit(items: &[String], limit: usize) -> String {
    if items.len() <= limit {
        return items.join(", ");
    }
    format!(
        "{}, ... and {} more",
        items[..limit].join(", "),
        items.len() - limit
    )
}

fn count(number: usize, noun: &str) -> String {
    if number == 1 {
        format!("{number} {noun}")
    } else {
        format!("{number} {noun}s")
    }
}

fn sheet_fields(fields: &[FieldRef], many: bool) -> String {
    if !many {
        return list(&fields.iter().map(|f| f.caption.clone()).collect::<Vec<_>>());
    }
    let mut groups: indexmap::IndexMap<&str, Vec<String>> = indexmap::IndexMap::new();
    for f in fields {
        groups
            .entry(&f.datasource)
            .or_default()
            .push(f.caption.clone());
    }
    groups
        .iter()
        .map(|(ds, names)| format!("{ds}: {}", list(names)))
        .collect::<Vec<_>>()
        .join("; ")
}

fn color_lines(colors: &[tableau::MemberColor]) -> Vec<String> {
    let mut groups: indexmap::IndexMap<&str, Vec<String>> = indexmap::IndexMap::new();
    for c in colors {
        groups.entry(&c.caption).or_default().push(format!(
            "{} {}",
            c.member,
            c.color.as_deref().unwrap_or("None")
        ));
    }
    groups
        .iter()
        .map(|(caption, items)| format!("  colors of {caption}: {}", list(items)))
        .collect()
}

/// Options of [`render_text`].
#[derive(Debug, Clone)]
pub struct TextOptions {
    pub max_chars: usize,
    /// Only this worksheet (and the dashboards showing it).
    pub sheet: Option<String>,
    /// Only this data source (caption or internal name) and the sheets that use it.
    pub datasource: Option<String>,
    /// Lines of each custom SQL query to show.
    pub sql_lines: usize,
}

impl Default for TextOptions {
    fn default() -> Self {
        TextOptions {
            max_chars: DEFAULT_MAX_CHARS,
            sheet: None,
            datasource: None,
            sql_lines: 30,
        }
    }
}

fn one_line_formula(formula: &str) -> String {
    if formula.contains("//") {
        formula
            .lines()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" / ")
    } else {
        formula.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// The view as compact, deterministic text, cut at `max_chars` with a note saying how much was cut.
pub fn render_text(view: &WorkbookView, options: &TextOptions) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut datasources: Vec<&DatasourceView> = view.datasources.iter().collect();
    let mut worksheets: Vec<&SheetView> = view.worksheets.iter().collect();
    let mut dashboards: Vec<&DashboardView> = view.dashboards.iter().collect();
    let mut parameters: Vec<&ParameterView> = view.parameters.iter().collect();
    if let Some(sheet) = options.sheet.as_deref().filter(|s| !s.is_empty()) {
        worksheets.retain(|s| norm(&s.name) == norm(sheet));
        if worksheets.is_empty() {
            let names: Vec<String> = view.worksheets.iter().map(|s| s.name.clone()).collect();
            return format!(
                "no worksheet named {}; sheets: {}",
                py_repr(sheet),
                list(&names)
            );
        }
        let keep = worksheets[0].name.clone();
        datasources.clear();
        dashboards.retain(|d| d.sheets.contains(&keep));
        parameters.clear();
    } else if let Some(datasource) = options.datasource.as_deref().filter(|d| !d.is_empty()) {
        datasources
            .retain(|d| norm(datasource) == norm(&d.caption) || norm(datasource) == norm(&d.name));
        if datasources.is_empty() {
            let names: Vec<String> = view.datasources.iter().map(|d| d.caption.clone()).collect();
            return format!(
                "no data source named {}; data sources: {}",
                py_repr(datasource),
                list(&names)
            );
        }
        let keep = datasources[0].caption.clone();
        worksheets.retain(|s| s.datasources.contains(&keep));
        dashboards.clear();
        parameters.clear();
    }
    let mut head = format!("Tableau workbook {}", view.file.as_deref().unwrap_or(""))
        .trim_end()
        .to_string();
    if let Some(version) = &view.version {
        head.push_str(&format!(" (version {version})"));
    }
    lines.push(format!(
        "{head}: {}",
        [
            count(view.datasources.len(), "data source"),
            count(view.parameters.len(), "parameter"),
            count(view.worksheets.len(), "worksheet"),
            count(view.dashboards.len(), "dashboard"),
            count(view.problems.len(), "problem"),
        ]
        .join(", ")
    ));
    for ds in &datasources {
        lines.push(String::new());
        lines.push(format!("DATA SOURCE {}  [{}]", ds.caption, ds.name));
        for conn in &ds.connections {
            let detail: Vec<String> = conn
                .iter()
                .filter(|(k, _)| k.as_str() != "class" && k.as_str() != "name")
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            lines.push(
                format!(
                    "  connection: {} {}",
                    conn.get("class").map(String::as_str).unwrap_or("?"),
                    detail.join(" ")
                )
                .trim_end()
                .to_string(),
            );
        }
        for relation in &ds.relations {
            if relation.kind == "table" {
                lines.push(format!(
                    "  table {}: {}",
                    relation.name,
                    relation.table.as_deref().unwrap_or("None")
                ));
                continue;
            }
            if let Some(reason) = &relation.unparsed {
                lines.push(format!(
                    "  custom SQL {}: tables unknown ({reason})",
                    py_repr(&relation.name)
                ));
            } else {
                let names: Vec<String> = relation
                    .tables
                    .iter()
                    .flatten()
                    .map(|t| t.table.clone())
                    .collect();
                let shown = list(&names);
                lines.push(format!(
                    "  custom SQL {} reads: {}",
                    py_repr(&relation.name),
                    if shown.is_empty() {
                        "no table".into()
                    } else {
                        shown
                    }
                ));
            }
            let sql = relation.sql.as_deref().unwrap_or("");
            let mut sql_lines: Vec<&str> = sql.lines().collect();
            if sql_lines.is_empty() {
                sql_lines.push("");
            }
            for line in sql_lines.iter().take(options.sql_lines) {
                lines.push(format!("    | {line}"));
            }
            if sql_lines.len() > options.sql_lines {
                lines.push(format!(
                    "    | ... {} more lines of SQL (the JSON form has all of it)",
                    sql_lines.len() - options.sql_lines
                ));
            }
        }
        let calcs: Vec<&FieldView> = ds
            .fields
            .iter()
            .filter(|f| f.kind == "calculated")
            .collect();
        if !calcs.is_empty() {
            lines.push(format!("  calculated fields ({}):", calcs.len()));
            for f in calcs {
                lines.push(format!(
                    "    {} = {}   {}",
                    f.caption,
                    one_line_formula(f.formula.as_deref().unwrap_or("")),
                    f.name
                ));
            }
        }
        let others: Vec<String> = ds
            .fields
            .iter()
            .filter(|f| f.kind != "calculated")
            .map(|f| {
                if f.kind == "group" || f.kind == "bin" {
                    format!(
                        "{} ({} of {})",
                        f.caption,
                        f.kind,
                        f.source.as_deref().unwrap_or("?")
                    )
                } else {
                    f.caption.clone()
                }
            })
            .collect();
        if !others.is_empty() {
            lines.push(format!(
                "  other fields ({}): {}",
                others.len(),
                list(&others)
            ));
        }
        let formats: Vec<String> = ds
            .fields
            .iter()
            .filter_map(|f| {
                f.default_format
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .map(|v| format!("{} {v}", f.caption))
            })
            .collect();
        if !formats.is_empty() {
            lines.push(format!("  default formats: {}", list(&formats)));
        }
        for filt in &ds.filters {
            lines.push(format!("  data source filter: {}", filt.summary));
        }
        lines.extend(color_lines(&ds.member_colors));
    }
    if !parameters.is_empty() {
        lines.push(String::new());
        lines.push("PARAMETERS".into());
        for p in &parameters {
            lines.push(format!(
                "  {} ({}) = {}   {}",
                p.caption,
                p.datatype.as_deref().unwrap_or("?"),
                p.value.as_deref().unwrap_or("?"),
                p.name
            ));
        }
    }
    for s in &worksheets {
        let sources: HashSet<&String> = s
            .fields
            .iter()
            .chain(&s.through_calculations)
            .map(|f| &f.datasource)
            .collect();
        let many = sources.len() > 1;
        lines.push(String::new());
        lines.push(format!("WORKSHEET {}", s.name));
        lines.push(format!("  data sources: {}", list(&s.datasources)));
        let uses = sheet_fields(&s.fields, many);
        lines.push(format!(
            "  uses: {}",
            if uses.is_empty() {
                "nothing".into()
            } else {
                uses
            }
        ));
        if !s.through_calculations.is_empty() {
            lines.push(format!(
                "  through calculations: {}",
                sheet_fields(&s.through_calculations, many)
            ));
        }
        for filt in &s.filters {
            lines.push(format!("  filter: {}", filt.summary));
        }
        if !s.shelves.is_empty() {
            lines.push(format!(
                "  {}",
                s.shelves
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect::<Vec<_>>()
                    .join("   ")
            ));
        }
        if !s.marks.is_empty() {
            let mut line = format!("  marks: {}", list(&s.marks));
            if !s.mark_colors.is_empty() {
                line.push_str(&format!(", color {}", list(&s.mark_colors)));
            }
            lines.push(line);
        }
        for fmt in &s.formats {
            lines.push(format!(
                "  format: {} as {}",
                fmt.caption,
                fmt.format.as_deref().unwrap_or("None")
            ));
        }
        lines.extend(color_lines(&s.member_colors));
    }
    for d in &dashboards {
        lines.push(String::new());
        let sheets = list(&d.sheets);
        lines.push(format!(
            "{} {}: {}",
            d.kind.to_uppercase(),
            d.name,
            if sheets.is_empty() {
                "no sheets".into()
            } else {
                sheets
            }
        ));
        for control in &d.filter_controls {
            lines.push(format!(
                "  filter control: {} (on {})",
                control.caption,
                control.sheet.as_deref().unwrap_or("None")
            ));
        }
        for control in &d.parameter_controls {
            lines.push(format!("  parameter control: {control}"));
        }
    }
    if !view.problems.is_empty() {
        lines.push(String::new());
        lines.push(format!("PROBLEMS ({})", view.problems.len()));
        lines.extend(view.problems.iter().map(|p| format!("  {p}")));
    }
    clip_lines(
        &lines,
        options.max_chars,
        "narrow it with --sheet or --datasource, raise --max-chars, or use --format json",
    )
}

/// [`find_field`]'s answer as a few lines of text.
pub fn render_find(result: &FindResult) -> String {
    if result.matches.is_empty() {
        let near = result.suggestions.clone().unwrap_or_default();
        return format!(
            "no field or parameter named {}{}",
            py_repr(&result.query),
            if near.is_empty() {
                String::new()
            } else {
                format!("; similar: {}", list(&near))
            }
        );
    }
    let none = |s: String| if s.is_empty() { "none".to_string() } else { s };
    let mut lines = Vec::new();
    for m in &result.matches {
        let kind = match m.kind.as_str() {
            "calculated" => "calculated field",
            "column" => "field",
            "parameter" => "parameter",
            other => other,
        };
        lines.push(format!(
            "{}: {kind} of {}, internal name {}",
            m.caption, m.datasource, m.name
        ));
        if let Some(formula) = &m.formula {
            lines.push(format!("  formula: {formula}"));
            if m.formula_raw.as_ref() != Some(formula) {
                lines.push(format!(
                    "  as stored: {}",
                    m.formula_raw.as_deref().unwrap_or("None")
                ));
            }
        }
        if m.kind == "parameter" {
            if let Some(value) = &m.value {
                lines.push(format!("  value: {value}"));
            }
        }
        if !m.reads.is_empty() {
            lines.push(format!("  reads: {}", list(&m.reads)));
        }
        if let Some(remote) = m.remote.as_deref().filter(|r| !r.is_empty()) {
            lines.push(format!("  warehouse column: {remote}"));
        }
        lines.push(format!(
            "  read by calculated fields: {}",
            none(list(&m.read_by))
        ));
        lines.push(format!(
            "  used directly by {}: {}",
            count(m.sheets.len(), "sheet"),
            none(list(&m.sheets))
        ));
        let through: Vec<String> = m
            .sheets_through_calculations
            .iter()
            .map(|t| format!("{} (via {})", t.sheet, t.via.join(" -> ")))
            .collect();
        lines.push(format!(
            "  used through calculated fields by {}: {}",
            count(through.len(), "sheet"),
            none(list(&through))
        ));
        let filters: Vec<String> = m
            .filters
            .iter()
            .map(|f| match &f.sheet {
                Some(sheet) => format!("{sheet}: {}", f.summary),
                None => format!(
                    "data source {}: {}",
                    f.datasource.as_deref().unwrap_or(""),
                    f.summary
                ),
            })
            .collect();
        lines.push(format!("  filters on it: {}", none(list(&filters))));
        let dashboards: Vec<String> = m
            .dashboards
            .iter()
            .map(|d| format!("{} ({})", d.name, d.sheets.join(", ")))
            .collect();
        lines.push(format!("  on dashboards: {}", none(list(&dashboards))));
    }
    lines.join("\n")
}

/// [`tables_read`] as text: one line per table, then the custom SQL that could not be read.
pub fn render_tables(view: &WorkbookView) -> String {
    let mut lines = Vec::new();
    for entry in tables_read(view) {
        lines.push(format!(
            "{} ({}):",
            entry.datasource,
            entry.connection_class.as_deref().unwrap_or("no connection")
        ));
        for t in &entry.tables {
            let how = if t.via == "table" {
                "table".to_string()
            } else {
                format!("custom SQL {}", py_repr(&t.relation))
            };
            let note = match &t.written {
                Some(written) => format!(
                    ", written {written}, completed from the {}",
                    t.completed_from.as_deref().unwrap_or("connection")
                ),
                None => String::new(),
            };
            lines.push(format!("  {}  ({how}{note})", t.table));
        }
        for u in &entry.unparsed {
            lines.push(format!(
                "  unknown: custom SQL {} ({})",
                py_repr(&u.relation),
                u.reason
            ));
        }
        if entry.tables.is_empty() && entry.unparsed.is_empty() {
            lines.push("  no warehouse table".into());
        }
    }
    if lines.is_empty() {
        return "no data sources".into();
    }
    lines.join("\n")
}

/// [`find_table`]'s answer as a few lines of text.
pub fn render_find_table(result: &FindTableResult) -> String {
    let count = result.reads.len();
    let mut lines = vec![format!(
        "{}: read by {count} {}",
        result.query,
        if count == 1 { "relation" } else { "relations" }
    )];
    for r in &result.reads {
        let how = if r.read.via == "custom_sql" {
            format!("custom SQL {}", py_repr(&r.read.relation))
        } else {
            "table".to_string()
        };
        lines.push(format!("  {}: {} ({how})", r.datasource, r.read.table));
    }
    let none = |items: &[String]| {
        if items.is_empty() {
            "none".to_string()
        } else {
            items.join(", ")
        }
    };
    lines.push(format!("  sheets: {}", none(&result.sheets)));
    lines.push(format!("  dashboards: {}", none(&result.dashboards)));
    for u in &result.unknown {
        lines.push(format!(
            "  unknown: custom SQL {} of {} could not be parsed ({})",
            py_repr(&u.relation),
            u.datasource,
            u.reason
        ));
    }
    lines.join("\n")
}
