//! Structured patches for Tableau workbooks, each checked by parsing the result again and diffing it.
//!
//! Four patches ([`Patch`]): rename a field (its caption, everywhere it is declared), swap a data
//! source (its project, dataset, billing project, tables and warehouse columns, custom SQL
//! included), set a color (a sheet's mark color or a dimension member's palette color) and set a
//! format (a field's default number format, or a sheet's own).
//!
//! Every patch goes through [`run`] in the same five steps:
//!
//! 1. **Plan** the edit as a few byte spans of the original XML text ([`super::xml_edit`]), plus the
//!    *intent*: the same change stated on the structured view ([`Overrides`]), with no knowledge
//!    of where the XML holds it.
//! 2. **Re-parse** the edited text with the independent XML parser and the span scanner.
//! 3. **Diff the XML** element by element: the same elements in the same order, and the only
//!    attributes or texts that differ are the ones the plan touched.
//! 4. **Diff the view**: the view of the edited file must equal the view of the original with the
//!    intent applied. A copy of a declaration the plan missed, a formula left pointing at a field
//!    that no longer resolves, or any other side effect makes the two differ, and the patch is
//!    refused.
//! 5. **Show** the change as a diff of the text view and of the XML lines. Nothing is written
//!    unless the caller asks ([`write_result`]).
//!
//! Unrelated bytes stay as they were: quoting, entities, attribute order, whitespace, line endings
//! and comments are untouched outside the edited values.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use kumosql_sql::ast::{Ident, ObjectName, Statement, TableFactor};
use kumosql_sql::token::{Punct, TokenKind};

use super::refs::{self as R, bracket, split_ref};
use super::tableau::{
    self, connection_view, connections_of, py_repr, relation_table, ConnectionView, FieldView,
    Overrides, RelationView, WorkbookView, PARAMETERS,
};
use super::twbx::replace_member;
use super::xml_edit::{apply_edits, scan, Document, Edit};
use super::{norm, render_text, TextOptions, Workbook, WorkbookKind};

/// The patch was not applied; the message says why, and nothing was written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PatchRefused(pub String);

fn refuse<T>(message: impl Into<String>) -> Result<T, PatchRefused> {
    Err(PatchRefused(message.into()))
}

impl From<super::xml_edit::XmlEditError> for PatchRefused {
    fn from(e: super::xml_edit::XmlEditError) -> Self {
        PatchRefused(e.0)
    }
}

/// A planned edit: the spans to change, what they touch, and the intended change on the view.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub description: String,
    pub edits: Vec<Edit>,
    /// `(element index, attribute name or "#text")`.
    pub touched: BTreeSet<(usize, String)>,
    pub overrides: Overrides,
    pub warnings: Vec<String>,
    /// Extra checks the plan ran, for the report.
    pub checks: Vec<String>,
}

impl Plan {
    pub fn new(description: impl Into<String>) -> Self {
        Plan {
            description: description.into(),
            ..Plan::default()
        }
    }
}

/// A verified patch: the new file's bytes and what changed. Nothing is written until
/// [`write_result`].
#[derive(Debug, Clone)]
pub struct PatchResult {
    pub kind: String,
    pub description: String,
    /// The workbook's label (`name` or `name!member`).
    pub file: String,
    /// Where the workbook was read from, when it came from a file.
    pub source: Option<PathBuf>,
    /// The file's bytes (`.twb` or `.twbx`).
    pub original: Vec<u8>,
    pub patched: Vec<u8>,
    /// Every difference between the structured views, as `path: old -> new`.
    pub changes: Vec<String>,
    pub view_diff: Vec<String>,
    pub xml_diff: Vec<String>,
    /// Attribute values and texts that differ in the XML.
    pub values_changed: usize,
    pub checks: Vec<String>,
    pub warnings: Vec<String>,
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

impl PatchResult {
    /// The JSON report (`--json`): the change, the checks, the diffs and both hashes.
    pub fn report(&self, max_diff_lines: Option<usize>) -> Value {
        let diff: Vec<&String> = match max_diff_lines {
            Some(limit) => self.xml_diff.iter().take(limit).collect(),
            None => self.xml_diff.iter().collect(),
        };
        json!({
            "patch": self.kind, "description": self.description, "file": self.file,
            "values_changed": self.values_changed, "changes": self.changes, "view_diff": self.view_diff,
            "xml_diff": diff, "xml_diff_lines": self.xml_diff.len(),
            "checks": self.checks, "warnings": self.warnings,
            "sha256_before": sha256_hex(&self.original), "sha256_after": sha256_hex(&self.patched),
        })
    }

    /// The verified change as text; `written` names the file written, `None` for a preview.
    pub fn render(&self, max_diff_lines: usize, written: Option<&str>, file_name: &str) -> String {
        let limit = max_diff_lines;
        let mut lines = vec![
            format!("PATCH {}: {}", self.kind, self.description),
            String::new(),
            "verified:".to_string(),
        ];
        lines.extend(self.checks.iter().map(|c| format!("  - {c}")));
        lines.extend(self.warnings.iter().map(|w| format!("  ! {w}")));
        lines.push(String::new());
        lines.push(format!(
            "changes in the structured view ({}):",
            self.changes.len()
        ));
        lines.extend(self.changes.iter().take(limit).map(|c| format!("  {c}")));
        if self.changes.len() > limit {
            lines.push(format!(
                "  ... {} more changes (raise --max-diff-lines, or use --json)",
                self.changes.len() - limit
            ));
        }
        if !self.view_diff.is_empty() {
            let text_diff: Vec<&String> = self.view_diff.iter().skip(2).collect();
            lines.push(String::new());
            lines.push("text view diff:".into());
            lines.extend(text_diff.iter().take(limit).map(|l| format!("  {l}")));
            if text_diff.len() > limit {
                lines.push(format!("  ... {} more lines", text_diff.len() - limit));
            }
        }
        lines.push(String::new());
        lines.push(format!(
            "XML diff ({} values changed, {} diff lines):",
            self.values_changed,
            self.xml_diff.len()
        ));
        lines.extend(self.xml_diff.iter().take(limit).cloned());
        if self.xml_diff.len() > limit {
            lines.push(format!(
                "... {} more diff lines (raise --max-diff-lines, or use --json)",
                self.xml_diff.len() - limit
            ));
        }
        lines.push(String::new());
        match written {
            Some(path) => lines.push(format!("written: {path}")),
            None => lines.push(format!(
                "not written: this was a preview. Add --apply to change {file_name}, or --output PATH to write a copy."
            )),
        }
        lines.join("\n")
    }
}

/// One patch, as the command line names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Patch {
    /// Rename a field (or parameter) as people see it: its caption in the data source and in every
    /// sheet's copy. Formulas, shelves and filters refer to the internal name, which does not change.
    RenameField {
        field: String,
        new_caption: String,
        datasource: Option<String>,
    },
    /// Point a data source at other warehouse tables. `tables` and `columns` are `OLD=NEW` pairs.
    SwapDatasource {
        datasource: String,
        project: Option<String>,
        dataset: Option<String>,
        billing_project: Option<String>,
        tables: Vec<String>,
        columns: Vec<String>,
    },
    /// Set a sheet's fixed mark color (`sheet`), or the palette color of one member of a dimension
    /// (`field` and `member`).
    SetColor {
        color: String,
        sheet: Option<String>,
        field: Option<String>,
        member: Option<String>,
        datasource: Option<String>,
    },
    /// Set a field's default number format, or with `sheet` the format that sheet gives it.
    SetFormat {
        format: String,
        field: String,
        sheet: Option<String>,
        datasource: Option<String>,
    },
}

impl Patch {
    /// The command-line name: `rename-field`, `swap-datasource`, `set-color`, `set-format`.
    pub fn kind(&self) -> &'static str {
        match self {
            Patch::RenameField { .. } => "rename-field",
            Patch::SwapDatasource { .. } => "swap-datasource",
            Patch::SetColor { .. } => "set-color",
            Patch::SetFormat { .. } => "set-format",
        }
    }

    /// Plan this patch on a scanned document and its view.
    pub fn plan(&self, doc: &Document, view: &WorkbookView) -> Result<Plan, PatchRefused> {
        match self {
            Patch::RenameField {
                field,
                new_caption,
                datasource,
            } => plan_rename_field(doc, view, field, new_caption, datasource.as_deref()),
            Patch::SwapDatasource {
                datasource,
                project,
                dataset,
                billing_project,
                tables,
                columns,
            } => plan_swap_datasource(
                doc,
                view,
                datasource,
                project.as_deref(),
                dataset.as_deref(),
                billing_project.as_deref(),
                tables,
                columns,
            ),
            Patch::SetColor {
                color,
                sheet,
                field,
                member,
                datasource,
            } => plan_set_color(
                doc,
                view,
                color,
                sheet.as_deref(),
                field.as_deref(),
                member.as_deref(),
                datasource.as_deref(),
            ),
            Patch::SetFormat {
                format,
                field,
                sheet,
                datasource,
            } => plan_set_format(
                doc,
                view,
                format,
                field,
                sheet.as_deref(),
                datasource.as_deref(),
            ),
        }
    }
}

// ------------------------------------------------------------------------------------------ locating

fn decode_for_patch(book: &Workbook) -> Result<(String, Vec<u8>), PatchRefused> {
    let mut data: &[u8] = &book.xml;
    let mut bom = Vec::new();
    if let Some(rest) = data.strip_prefix(b"\xef\xbb\xbf") {
        bom = b"\xef\xbb\xbf".to_vec();
        data = rest;
    }
    if let Some(declared) = super::declared_encoding(data) {
        let normal = declared.replace('_', "-");
        if normal != "utf-8" && normal != "utf8" {
            return refuse(format!(
                "the workbook is encoded as {declared}; only UTF-8 workbooks are patched in place"
            ));
        }
    }
    match String::from_utf8(data.to_vec()) {
        Ok(text) => Ok((text, bom)),
        Err(e) => refuse(format!(
            "the workbook is not valid UTF-8 (invalid byte at {})",
            e.utf8_error().valid_up_to()
        )),
    }
}

/// A data source as the planners see it (the Parameters pseudo data source included).
#[derive(Debug, Clone)]
pub struct DsRef {
    pub name: String,
    pub caption: String,
    pub fields: Vec<FieldView>,
    pub relations: Vec<RelationView>,
}

fn datasources(
    view: &WorkbookView,
    name: Option<&str>,
    include_parameters: bool,
) -> Result<Vec<DsRef>, PatchRefused> {
    let mut items: Vec<DsRef> = view
        .datasources
        .iter()
        .map(|d| DsRef {
            name: d.name.clone(),
            caption: d.caption.clone(),
            fields: d.fields.clone(),
            relations: d.relations.clone(),
        })
        .collect();
    if include_parameters {
        items.push(DsRef {
            name: PARAMETERS.into(),
            caption: PARAMETERS.into(),
            fields: view
                .parameters
                .iter()
                .map(|p| FieldView {
                    name: p.name.clone(),
                    caption: p.caption.clone(),
                    kind: "parameter".into(),
                    datatype: p.datatype.clone(),
                    value: p.value.clone(),
                    domain: p.domain.clone(),
                    ..FieldView::default()
                })
                .collect(),
            relations: Vec::new(),
        });
    }
    let Some(name) = name else {
        return Ok(items);
    };
    let found: Vec<DsRef> = items
        .into_iter()
        .filter(|ds| norm(name) == norm(&ds.caption) || norm(name) == norm(&ds.name))
        .collect();
    if found.is_empty() {
        let names: Vec<&str> = view
            .datasources
            .iter()
            .map(|d| d.caption.as_str())
            .collect();
        return refuse(format!(
            "no data source named {}; data sources: {}",
            py_repr(name),
            names.join(", ")
        ));
    }
    Ok(found)
}

/// The one `(data source, field)` a name means, or a refusal that lists the candidates.
pub fn find_one_field(
    view: &WorkbookView,
    query: &str,
    datasource: Option<&str>,
) -> Result<(DsRef, FieldView), PatchRefused> {
    let mut matches = Vec::new();
    for ds in datasources(view, datasource, true)? {
        for item in &ds.fields {
            if norm(query) == norm(&item.caption) || norm(query) == norm(&item.name) {
                matches.push((ds.clone(), item.clone()));
            }
        }
    }
    if matches.is_empty() {
        return refuse(format!(
            "no field named {}{}",
            py_repr(query),
            datasource
                .map(|d| format!(" in data source {}", py_repr(d)))
                .unwrap_or_default()
        ));
    }
    if matches.len() > 1 {
        let place: Vec<String> = matches
            .iter()
            .map(|(ds, item)| format!("{} {}", ds.caption, item.name))
            .collect();
        return refuse(format!(
            "{} names {} fields ({}); say which with --datasource",
            py_repr(query),
            matches.len(),
            place.join(", ")
        ));
    }
    Ok(matches.remove(0))
}

fn root_children(doc: &Document, name: &str) -> Vec<usize> {
    doc.tree
        .child_named(0, name)
        .map(|holder| doc.tree.children(holder).to_vec())
        .unwrap_or_default()
}

/// The `<datasource>` element named `ds_name`.
pub fn ds_element(doc: &Document, ds_name: &str) -> Result<usize, PatchRefused> {
    root_children(doc, "datasources")
        .into_iter()
        .find(|&e| doc.tree.local(e) == "datasource" && doc.tree.get(e, "name") == Some(ds_name))
        .ok_or_else(|| {
            PatchRefused(format!(
                "data source {} is not in the XML",
                py_repr(ds_name)
            ))
        })
}

/// The data source's own `<column>` for a field, and every copy of it in a sheet's
/// `<datasource-dependencies>`.
pub fn declarations(
    doc: &Document,
    ds_name: &str,
    field_name: &str,
) -> Result<(Option<usize>, Vec<usize>), PatchRefused> {
    let t = &doc.tree;
    let bracketed = bracket(field_name);
    let own = t
        .children(ds_element(doc, ds_name)?)
        .iter()
        .copied()
        .find(|&c| t.local(c) == "column" && t.get(c, "name") == Some(bracketed.as_str()));
    let mut copies = Vec::new();
    for sheet in root_children(doc, "worksheets") {
        for deps in t.iter(sheet) {
            if t.local(deps) == "datasource-dependencies"
                && t.get(deps, "datasource") == Some(ds_name)
            {
                copies.extend(t.children(deps).iter().copied().filter(|&c| {
                    t.local(c) == "column" && t.get(c, "name") == Some(bracketed.as_str())
                }));
            }
        }
    }
    Ok((own, copies))
}

/// Change or add an attribute; a new one goes where Tableau would put it (Tableau writes
/// attributes alphabetically).
pub fn set_attr(
    doc: &Document,
    plan: &mut Plan,
    element: usize,
    key: &str,
    value: &str,
) -> Result<(), PatchRefused> {
    let node = doc.node(element);
    if node.has_attr(key) {
        plan.edits.extend(doc.set_value(element, key, value)?);
    } else {
        let mut later: Vec<&str> = node
            .attrs
            .iter()
            .map(|a| a.name.as_str())
            .filter(|n| *n > key && !n.contains(':'))
            .collect();
        later.sort();
        plan.edits
            .extend(doc.insert_attr(element, key, value, later.first().copied())?);
    }
    plan.touched.insert((node.index, key.to_string()));
    Ok(())
}

fn set_text(
    doc: &Document,
    plan: &mut Plan,
    element: usize,
    value: &str,
) -> Result<(), PatchRefused> {
    plan.edits.extend(doc.set_value(element, "#text", value)?);
    plan.touched.insert((element, "#text".to_string()));
    Ok(())
}

fn first_name(item: &FieldView) -> String {
    split_ref(&item.name)
        .and_then(|p| p.into_iter().next())
        .unwrap_or_default()
}

// ------------------------------------------------------------------------------------------ patches

fn plan_rename_field(
    doc: &Document,
    view: &WorkbookView,
    field: &str,
    new_caption: &str,
    datasource: Option<&str>,
) -> Result<Plan, PatchRefused> {
    let (ds, item) = find_one_field(view, field, datasource)?;
    let name = first_name(&item);
    let caption = new_caption.trim();
    if caption.is_empty() {
        return refuse("the new name is empty");
    }
    if caption == item.caption {
        return refuse(format!(
            "{} already has that name; nothing to change",
            py_repr(&item.caption)
        ));
    }
    for other in &ds.fields {
        if other.name != item.name
            && (norm(caption) == norm(&other.caption) || norm(caption) == norm(&other.name))
        {
            return refuse(format!(
                "data source {} already has a field named {} ({}); renaming {} to it would make formulas that name it ambiguous",
                py_repr(&ds.caption),
                py_repr(&other.caption),
                other.name,
                py_repr(&item.caption)
            ));
        }
    }
    let (own, copies) = declarations(doc, &ds.name, &name)?;
    let Some(own) = own else {
        return refuse(format!(
            "{} has no <column> declaration in data source {} to hold a caption; rename it once in Tableau, then patches can rename it again",
            py_repr(&item.caption),
            py_repr(&ds.caption)
        ));
    };
    let mut out = Plan::new(format!(
        "rename {} field {} ({}) to {}",
        ds.caption,
        py_repr(&item.caption),
        item.name,
        py_repr(caption)
    ));
    for element in std::iter::once(own).chain(copies.iter().copied()) {
        set_attr(doc, &mut out, element, "caption", caption)?;
    }
    out.overrides
        .captions
        .insert((ds.name.clone(), name), caption.to_string());
    out.checks.push(format!(
        "caption set on the data source declaration and {} sheet copies",
        copies.len()
    ));
    Ok(out)
}

fn hex_color(color: &str) -> Result<String, PatchRefused> {
    let c = color.trim();
    let valid =
        c.len() == 7 && c.starts_with('#') && c[1..].chars().all(|ch| ch.is_ascii_hexdigit());
    if !valid {
        return refuse(format!(
            "{} is not a color; give it as #rrggbb, for example #4e79a7",
            py_repr(color)
        ));
    }
    Ok(c.to_string())
}

fn sheet_named(doc: &Document, sheet: &str) -> Option<usize> {
    root_children(doc, "worksheets")
        .into_iter()
        .find(|&s| norm(doc.tree.get_or(s, "name", "")) == norm(sheet))
}

fn plan_set_color(
    doc: &Document,
    view: &WorkbookView,
    color: &str,
    sheet: Option<&str>,
    field: Option<&str>,
    member: Option<&str>,
    datasource: Option<&str>,
) -> Result<Plan, PatchRefused> {
    let t = &doc.tree;
    let value = hex_color(color)?;
    if sheet.is_none() == field.is_none() {
        return refuse("give either --sheet (the sheet's mark color) or --field with --member (a member's color)");
    }
    if let Some(sheet) = sheet {
        let Some(target) = sheet_named(doc, sheet) else {
            return refuse(format!("no worksheet named {}", py_repr(sheet)));
        };
        let sheet_name = t.get_or(target, "name", "").to_string();
        let formats: Vec<usize> = t
            .iter(target)
            .filter(|&pane| t.local(pane) == "pane")
            .flat_map(|pane| t.iter(pane))
            .filter(|&fmt| t.local(fmt) == "format" && t.get(fmt, "attr") == Some("mark-color"))
            .collect::<BTreeSet<usize>>()
            .into_iter()
            .collect();
        if formats.is_empty() {
            return refuse(format!(
                "sheet {} has no fixed mark color to change (its marks are colored by a field or by Tableau's default); set one in Tableau first",
                py_repr(&sheet_name)
            ));
        }
        let mut out = Plan::new(format!(
            "set the mark color of sheet {} to {value}",
            py_repr(&sheet_name)
        ));
        for fmt in formats {
            set_attr(doc, &mut out, fmt, "value", &value)?;
        }
        out.overrides.mark_colors.insert(sheet_name, value);
        return Ok(out);
    }
    let field = field.expect("checked above");
    let Some(member) = member else {
        return refuse("--field needs --member: the value whose color to set");
    };
    let (ds, item) = find_one_field(view, field, datasource)?;
    let name = first_name(&item);
    let mut out = Plan::new(format!(
        "set the color of {} = {} ({}) to {value}",
        item.caption,
        py_repr(member),
        ds.caption
    ));
    let mut found = Vec::new();
    for encoding in t.iter(0) {
        if t.local(encoding) != "encoding" || t.get(encoding, "attr") != Some("color") {
            continue;
        }
        if encoding_field(doc, encoding) != Some((ds.name.clone(), name.clone())) {
            continue;
        }
        for &mapping in t.children(encoding) {
            if t.local(mapping) != "map" {
                continue;
            }
            if t.children(mapping)
                .iter()
                .any(|&b| t.local(b) == "bucket" && tableau::member_name(t.text(b)) == member)
            {
                found.push(mapping);
            }
        }
    }
    if found.is_empty() {
        let known: BTreeSet<String> = view
            .datasources
            .iter()
            .flat_map(|d| d.member_colors.iter())
            .filter(|c| c.datasource == ds.caption && c.field == item.name)
            .map(|c| c.member.clone())
            .collect();
        let known: Vec<String> = known.into_iter().collect();
        return refuse(format!(
            "{} = {} has no assigned color to change{}",
            item.caption,
            py_repr(member),
            if known.is_empty() {
                String::new()
            } else {
                format!("; members with colors: {}", known.join(", "))
            }
        ));
    }
    for mapping in found {
        set_attr(doc, &mut out, mapping, "to", &value)?;
    }
    out.overrides
        .member_colors
        .insert((ds.name.clone(), name, member.to_string()), value);
    Ok(out)
}

/// `(data source, field)` of an `<encoding field=...>`: qualified in a sheet, or unqualified inside
/// a data source.
fn encoding_field(doc: &Document, encoding: usize) -> Option<(String, String)> {
    let t = &doc.tree;
    let parts = split_ref(t.get(encoding, "field").unwrap_or("")).filter(|p| !p.is_empty())?;
    let mut holder = t.parent(encoding);
    while let Some(h) = holder {
        if matches!(t.local(h), "datasource" | "worksheet") {
            break;
        }
        holder = t.parent(h);
    }
    let (ds_name, instance) = if parts.len() == 2 {
        (parts[0].clone(), parts[1].clone())
    } else {
        let h = holder.filter(|&h| t.local(h) == "datasource")?;
        (t.get_or(h, "name", "").to_string(), parts[0].clone())
    };
    if let Some(h) = holder {
        let wanted = bracket(&instance);
        for element in t.iter(h) {
            if t.local(element) != "column-instance"
                || t.get(element, "name") != Some(wanted.as_str())
            {
                continue;
            }
            let scope = t.parent(element);
            if t.local(h) == "worksheet"
                && scope.is_none_or(|s| t.get(s, "datasource") != Some(ds_name.as_str()))
            {
                continue;
            }
            if let Some(column) =
                split_ref(t.get(element, "column").unwrap_or("")).filter(|c| !c.is_empty())
            {
                return Some((ds_name, column[0].clone()));
            }
        }
    }
    Some((ds_name, R::instance_field(&instance)))
}

fn plan_set_format(
    doc: &Document,
    view: &WorkbookView,
    number_format: &str,
    field: &str,
    sheet: Option<&str>,
    datasource: Option<&str>,
) -> Result<Plan, PatchRefused> {
    let t = &doc.tree;
    let value = number_format;
    if value.trim().is_empty() {
        return refuse("the format is empty");
    }
    let (ds, item) = find_one_field(view, field, datasource)?;
    let name = first_name(&item);
    let Some(sheet) = sheet else {
        let (own, copies) = declarations(doc, &ds.name, &name)?;
        let Some(own) = own else {
            return refuse(format!(
                "{} has no <column> declaration in data source {} to hold a default format; format it once in Tableau first",
                py_repr(&item.caption),
                py_repr(&ds.caption)
            ));
        };
        if item.default_format.as_deref() == Some(value) {
            return refuse(format!(
                "{} already has default format {}; nothing to change",
                py_repr(&item.caption),
                py_repr(value)
            ));
        }
        let mut out = Plan::new(format!(
            "set the default format of {} field {} to {}",
            ds.caption,
            py_repr(&item.caption),
            py_repr(value)
        ));
        for element in std::iter::once(own).chain(copies) {
            set_attr(doc, &mut out, element, "default-format", value)?;
        }
        out.overrides
            .default_formats
            .insert((ds.name.clone(), name), value.to_string());
        return Ok(out);
    };
    let Some(target) = sheet_named(doc, sheet) else {
        return refuse(format!("no worksheet named {}", py_repr(sheet)));
    };
    let sheet_name = t.get_or(target, "name", "").to_string();
    let sheet_view = view.worksheets.iter().find(|s| s.name == sheet_name);
    let mut instances: HashMap<String, String> = HashMap::new();
    for element in t.iter(target) {
        if t.local(element) == "column-instance" {
            let key = split_ref(t.get(element, "name").unwrap_or(""));
            let column = split_ref(t.get(element, "column").unwrap_or(""));
            if let (Some(key), Some(column)) = (key, column) {
                if !key.is_empty() && !column.is_empty() {
                    instances.insert(key[0].clone(), column[0].clone());
                }
            }
        }
    }
    let mut found = Vec::new();
    for element in t.iter(target) {
        if t.local(element) != "format" || t.get(element, "attr") != Some("text-format") {
            continue;
        }
        if let Some(parts) = split_ref(t.get(element, "field").unwrap_or("")) {
            if parts.len() == 2 && parts[0] == ds.name {
                let field_of = instances
                    .get(&parts[1])
                    .cloned()
                    .unwrap_or_else(|| R::instance_field(&parts[1]));
                if field_of == name {
                    found.push(element);
                }
            }
        }
    }
    if found.is_empty() {
        let have: Vec<String> = sheet_view
            .map(|s| s.formats.iter().map(|f| f.caption.clone()).collect())
            .unwrap_or_default();
        return refuse(format!(
            "sheet {} has no format of its own for {} (it has: {}); leave out --sheet to change the field's default format",
            py_repr(&sheet_name),
            py_repr(&item.caption),
            if have.is_empty() { "none".into() } else { have.join(", ") }
        ));
    }
    let mut out = Plan::new(format!(
        "set the format of {} on sheet {} to {}",
        py_repr(&item.caption),
        py_repr(&sheet_name),
        py_repr(value)
    ));
    for element in found {
        set_attr(doc, &mut out, element, "value", value)?;
    }
    out.overrides
        .sheet_formats
        .insert((sheet_name, ds.name.clone(), name), value.to_string());
    Ok(out)
}

fn parse_pairs(pairs: &[String], what: &str) -> Result<Vec<(String, String)>, PatchRefused> {
    let mut out = Vec::new();
    for pair in pairs {
        let Some((old, new)) = pair.split_once('=') else {
            return refuse(format!("{what} {} must be OLD=NEW", py_repr(pair)));
        };
        if old.trim().is_empty() || new.trim().is_empty() {
            return refuse(format!("{what} {} must be OLD=NEW", py_repr(pair)));
        }
        out.push((
            old.trim().trim_matches('`').to_string(),
            new.trim().trim_matches('`').to_string(),
        ));
    }
    Ok(out)
}

/// Where tables go in a swap: the project and dataset moves first, then a `--table` rename matched
/// on the table's name before the swap.
struct Mover<'a> {
    project: Option<&'a str>,
    dataset: Option<&'a str>,
    table_map: &'a [(String, String)],
    old_connections: &'a IndexMap<String, ConnectionView>,
    hits: RefCell<BTreeSet<String>>,
}

impl Mover<'_> {
    fn old_connection(&self, conn_name: &str) -> ConnectionView {
        self.old_connections
            .get(conn_name)
            .filter(|c| !c.is_empty())
            .or_else(|| self.old_connections.values().next())
            .cloned()
            .unwrap_or_default()
    }

    fn move_table(&self, full: &str, conn_name: &str) -> Result<String, PatchRefused> {
        let original: Vec<String> = full.split('.').map(str::to_string).collect();
        let mut parts = original.clone();
        let old = self.old_connection(conn_name);
        if parts.len() == 3 {
            let old_project = old.get("project").map(String::as_str);
            if let Some(project) = self.project {
                if Some(parts[0].as_str()) == old_project {
                    parts[0] = project.to_string();
                }
            }
            if let Some(dataset) = self.dataset {
                if Some(original[0].as_str()) == old_project
                    && Some(parts[1].as_str()) == old.get("dataset").map(String::as_str)
                {
                    parts[1] = dataset.to_string();
                }
            }
        }
        for (old_name, new_name) in self.table_map {
            let want: Vec<String> = old_name.split('.').map(str::to_lowercase).collect();
            if want.len() <= original.len() {
                let tail: Vec<String> = original[original.len() - want.len()..]
                    .iter()
                    .map(|p| p.to_lowercase())
                    .collect();
                if tail == want {
                    self.hits.borrow_mut().insert(old_name.clone());
                    let replacement: Vec<String> =
                        new_name.split('.').map(str::to_string).collect();
                    if replacement.len() > parts.len() {
                        return refuse(format!(
                            "--table {old_name}={new_name}: the new name has more parts than {full}"
                        ));
                    }
                    let keep = parts.len() - replacement.len();
                    parts.truncate(keep);
                    parts.extend(replacement);
                }
            }
        }
        Ok(parts.join("."))
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_swap_datasource(
    doc: &Document,
    view: &WorkbookView,
    datasource: &str,
    project: Option<&str>,
    dataset: Option<&str>,
    billing_project: Option<&str>,
    tables: &[String],
    columns: &[String],
) -> Result<Plan, PatchRefused> {
    let t = &doc.tree;
    let ds = datasources(view, Some(datasource), false)?.remove(0);
    if project.is_none()
        && dataset.is_none()
        && billing_project.is_none()
        && tables.is_empty()
        && columns.is_empty()
    {
        return refuse(
            "nothing to swap: give --project, --dataset, --billing-project, --table or --column",
        );
    }
    let table_map = parse_pairs(tables, "--table")?;
    let column_map: IndexMap<String, String> =
        parse_pairs(columns, "--column")?.into_iter().collect();
    let element = ds_element(doc, &ds.name)?;
    let connections = connections_of(t, element);
    if connections.is_empty() {
        return refuse(format!(
            "data source {} has no warehouse connection",
            py_repr(&ds.caption)
        ));
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(p) = project {
        parts.push(format!("project {p}"));
    }
    if let Some(d) = dataset {
        parts.push(format!("dataset {d}"));
    }
    if let Some(b) = billing_project {
        parts.push(format!("billing project {b}"));
    }
    parts.extend(table_map.iter().map(|(a, b)| format!("table {a} -> {b}")));
    parts.extend(column_map.iter().map(|(a, b)| format!("column {a} -> {b}")));
    let mut out = Plan::new(format!(
        "swap data source {}: {}",
        py_repr(&ds.caption),
        parts.join(", ")
    ));
    let mut old_connections: IndexMap<String, ConnectionView> = IndexMap::new();
    let mut new_connections: IndexMap<String, ConnectionView> = IndexMap::new();
    for (conn_name, conn) in &connections {
        let info = connection_view(t, *conn);
        if info.get("class").map(String::as_str) != Some("bigquery") {
            return refuse(format!(
                "data source {} connects with {}; only BigQuery connections are swapped",
                py_repr(&ds.caption),
                info.get("class")
                    .map(|c| py_repr(c))
                    .unwrap_or_else(|| "None".into())
            ));
        }
        old_connections.insert(conn_name.clone(), info.clone());
        let mut changed = info.clone();
        let settings: [(&str, Option<&str>, &[&str]); 3] = [
            ("project", project, &["CATALOG", "project"]),
            ("dataset", dataset, &["schema", "dataset", "bq_schema"]),
            ("billing_project", billing_project, &["EXECCATALOG"]),
        ];
        for (key, value, attrs) in settings {
            let Some(value) = value else {
                continue;
            };
            let present: Vec<&str> = attrs
                .iter()
                .copied()
                .filter(|a| t.get(*conn, a).is_some())
                .collect();
            if present.is_empty() {
                let shown = if conn_name.is_empty() {
                    &ds.caption
                } else {
                    conn_name
                };
                return refuse(format!(
                    "connection {} has no {key} attribute to change",
                    py_repr(shown)
                ));
            }
            for attr in present {
                set_attr(doc, &mut out, *conn, attr, value)?;
            }
            changed.insert(key.to_string(), value.to_string());
        }
        if changed != info {
            let diff: IndexMap<String, String> = changed
                .iter()
                .filter(|(k, v)| info.get(*k) != Some(*v))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            out.overrides
                .connections
                .insert((ds.name.clone(), conn_name.clone()), diff);
        }
        new_connections.insert(conn_name.clone(), changed);
    }
    let mover = Mover {
        project,
        dataset,
        table_map: &table_map,
        old_connections: &old_connections,
        hits: RefCell::new(BTreeSet::new()),
    };
    let pick = |map: &IndexMap<String, ConnectionView>, name: &str| -> ConnectionView {
        map.get(name)
            .filter(|c| !c.is_empty())
            .or_else(|| map.values().next())
            .cloned()
            .unwrap_or_default()
    };
    let mut moved_tables: Vec<String> = Vec::new();
    for relation in tableau::relations(t, element) {
        let conn_name = t.get_or(relation, "connection", "").to_string();
        let conn_info = pick(&old_connections, &conn_name);
        let new_info = pick(&new_connections, &conn_name);
        let rel_name = t.get_or(relation, "name", "").to_string();
        if t.get(relation, "type") == Some("table") {
            let (Some(full), _) = relation_table(t.get(relation, "table"), &conn_info) else {
                continue;
            };
            let target = mover.move_table(&full, &conn_name)?;
            if target == full
                && relation_table(t.get(relation, "table"), &new_info)
                    .0
                    .as_deref()
                    == Some(full.as_str())
            {
                continue; // not moving, and the new connection reads the same table from what is written
            }
            let written =
                write_relation_table(t.get_or(relation, "table", ""), &target, &new_info)?;
            set_attr(doc, &mut out, relation, "table", &written)?;
            out.overrides
                .tables
                .insert((ds.name.clone(), rel_name.clone()), target.clone());
            let line = format!("{full} -> {target}");
            if !moved_tables.contains(&line) {
                moved_tables.push(line);
            }
        } else if project.is_some()
            || dataset.is_some()
            || billing_project.is_some()
            || !table_map.is_empty()
        {
            // a column remap alone leaves custom SQL alone
            let sql = t.text(relation).unwrap_or("").to_string();
            let swapped = swap_sql(&sql, &conn_info, &new_info, &|table| {
                mover.move_table(table, &conn_name)
            })?;
            for (written, full) in &swapped.kept {
                out.warnings.push(format!(
                    "custom SQL {} wrote {written}, which would now resolve elsewhere; it is written out as {full} so it still reads the same table",
                    py_repr(&rel_name)
                ));
            }
            if swapped.sql != sql {
                let spans: Vec<(usize, usize, String)> = swapped
                    .replacements
                    .iter()
                    .map(|(start, end, text)| {
                        (char_pos(&sql, *start), char_pos(&sql, *end), text.clone())
                    })
                    .collect();
                out.edits
                    .extend(doc.replace_in_value(relation, "#text", &spans)?);
                out.touched.insert((relation, "#text".into()));
                out.overrides
                    .sql
                    .insert((ds.name.clone(), rel_name.clone()), swapped.sql.clone());
                moved_tables.extend(
                    swapped
                        .moved
                        .iter()
                        .map(|(a, b)| format!("{a} -> {b} (custom SQL {})", py_repr(&rel_name))),
                );
                out.checks.push(format!(
                    "custom SQL {} re-parsed with kumosql-sql: the same tree with its table names mapped",
                    py_repr(&rel_name)
                ));
            }
        }
    }
    let hits = mover.hits.borrow().clone();
    for (old_name, _) in &table_map {
        if !hits.contains(old_name) {
            return refuse(format!(
                "--table {old_name}: data source {} reads no such table",
                py_repr(&ds.caption)
            ));
        }
    }
    if !column_map.is_empty() {
        swap_columns(doc, &mut out, element, &ds, &column_map)?;
    }
    if out.edits.is_empty() {
        return refuse("the data source already reads those tables; nothing to change");
    }
    if !moved_tables.is_empty() {
        out.checks
            .push(format!("tables moved: {}", moved_tables.join("; ")));
    }
    Ok(out)
}

fn char_pos(text: &str, byte: usize) -> usize {
    text[..byte].chars().count()
}

/// The `table` attribute for `target` in the shape the original used (`[p.d].[t]`, `[p].[d].[t]`,
/// `[d].[t]`).
fn write_relation_table(
    written: &str,
    target: &str,
    connection: &ConnectionView,
) -> Result<String, PatchRefused> {
    let parts = split_ref(written).unwrap_or_default();
    let names: Vec<&str> = target.split('.').collect();
    let [project, dataset, table] = names.as_slice() else {
        return refuse(format!(
            "{target} is not project.dataset.table; the table cannot be written out"
        ));
    };
    let full = || {
        format!(
            "{}.{}",
            bracket(&format!("{project}.{dataset}")),
            bracket(table)
        )
    };
    if parts.len() == 2 && parts[0].contains('.') {
        return Ok(full());
    }
    if parts.len() == 3 {
        return Ok([project, dataset, table]
            .iter()
            .map(|p| bracket(p))
            .collect::<Vec<_>>()
            .join("."));
    }
    let conn_project = connection.get("project").map(String::as_str);
    if parts.len() == 2 {
        if conn_project != Some(*project) {
            return Ok(full());
        }
        return Ok(format!("{}.{}", bracket(dataset), bracket(table)));
    }
    if conn_project != Some(*project)
        || connection.get("dataset").map(String::as_str) != Some(*dataset)
    {
        return Ok(full());
    }
    Ok(bracket(table))
}

/// The result of [`swap_sql`].
#[derive(Debug, Clone, Default)]
pub struct SqlSwap {
    pub sql: String,
    /// `(old, new)` tables moved.
    pub moved: Vec<(String, String)>,
    /// `(written, full)` tables written out in full so they keep reading the same table.
    pub kept: Vec<(String, String)>,
    /// The replacements as `(start, end, text)` byte spans of the original SQL.
    pub replacements: Vec<(usize, usize, String)>,
}

/// Where one table name is written in SQL: its byte span and its parts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Written {
    start: usize,
    end: usize,
    parts: Vec<String>,
}

fn is_name_start(kind: &TokenKind, text: &str) -> bool {
    match kind {
        TokenKind::QuotedIdentifier(_) => true,
        TokenKind::Word => !kumosql_sql::token::is_reserved_keyword(text),
        _ => false,
    }
}

/// Every dotted name written right after `FROM`, `JOIN`, `,`, `INTO`, `UPDATE`, `TABLE`, `USING` or
/// `MERGE`: where a table name is spelled. Unquoted project names may hold dashes.
fn written_tables(sql: &str) -> Result<Vec<Written>, String> {
    let tokens = kumosql_sql::tokenize(sql).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let previous = i.checked_sub(1).map(|p| &tokens[p]);
        let after_table_keyword = previous.is_some_and(|p| {
            p.is_punct(Punct::Comma)
                || ["FROM", "JOIN", "INTO", "UPDATE", "TABLE", "USING", "MERGE"]
                    .iter()
                    .any(|k| p.is_keyword(k))
        });
        if !after_table_keyword || !is_name_start(&tokens[i].kind, &tokens[i].text) {
            i += 1;
            continue;
        }
        let start = tokens[i].span.start;
        let mut end = start;
        let mut parts: Vec<String> = Vec::new();
        let mut j = i;
        loop {
            // one part: a quoted name (which may hold dots), or words joined by dashes
            match &tokens[j].kind {
                TokenKind::QuotedIdentifier(value) => {
                    parts.extend(value.split('.').map(str::to_string));
                    end = tokens[j].span.end;
                    j += 1;
                }
                TokenKind::Word => {
                    let mut part = tokens[j].text.clone();
                    end = tokens[j].span.end;
                    j += 1;
                    while j + 1 < tokens.len()
                        && tokens[j].is_punct(Punct::Minus)
                        && tokens[j].span.start == end
                        && tokens[j + 1].span.start == tokens[j].span.end
                        && matches!(tokens[j + 1].kind, TokenKind::Word | TokenKind::Integer)
                    {
                        part.push('-');
                        part.push_str(&tokens[j + 1].text);
                        end = tokens[j + 1].span.end;
                        j += 2;
                    }
                    parts.push(part);
                }
                _ => break,
            }
            if j + 1 < tokens.len()
                && tokens[j].is_punct(Punct::Dot)
                && matches!(
                    tokens[j + 1].kind,
                    TokenKind::Word | TokenKind::QuotedIdentifier(_)
                )
            {
                j += 1;
                continue;
            }
            break;
        }
        let followed_by_call = tokens.get(j).is_some_and(|t| t.is_punct(Punct::LParen));
        if !followed_by_call && !parts.is_empty() {
            out.push(Written { start, end, parts });
        }
        i = j.max(i + 1);
    }
    Ok(out)
}

fn plain_identifier(part: &str) -> bool {
    let mut chars = part.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The statements with every table name spelled as plain parts (`` `p.d.t` `` and `p.d.t` alike),
/// and the names in `mapping` (lower-cased written parts -> new parts) replaced.
fn normalized(
    mut statements: Vec<Statement>,
    mapping: &HashMap<Vec<String>, Vec<String>>,
) -> Vec<Statement> {
    for statement in &mut statements {
        statement.visit_tables_mut(&mut |factor, is_cte| {
            if let TableFactor::Table { name, .. } = factor {
                let parts = name.parts();
                let key: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
                let new_parts = if is_cte {
                    parts
                } else {
                    mapping.get(&key).cloned().unwrap_or(parts)
                };
                *name = ObjectName(new_parts.into_iter().map(Ident::new).collect());
            }
        });
    }
    statements
}

/// Custom SQL with each table that moves rewritten at its span; refused if the result does not
/// re-parse to the same tree with the table names mapped.
pub fn swap_sql(
    sql: &str,
    old_conn: &ConnectionView,
    new_conn: &ConnectionView,
    move_table: &dyn Fn(&str) -> Result<String, PatchRefused>,
) -> Result<SqlSwap, PatchRefused> {
    let (_, reason) = tableau::custom_sql_tables(sql, old_conn);
    if let Some(reason) = reason {
        return refuse(format!(
            "custom SQL cannot be parsed, so whether its tables move cannot be told: {reason}"
        ));
    }
    let padded = tableau::without_parameters(sql);
    let trees = tableau::parse_bigquery(sql).map_err(PatchRefused)?;
    if trees.iter().any(|t| !matches!(t, Statement::Query(_))) {
        return refuse("the custom SQL is not a single query; its tables are not edited");
    }
    let spelled = written_tables(&padded).map_err(PatchRefused)?;
    let mut out = SqlSwap {
        sql: sql.to_string(),
        ..SqlSwap::default()
    };
    let mut mapping: HashMap<Vec<String>, Vec<String>> = HashMap::new();
    let mut done: HashSet<Vec<String>> = HashSet::new();
    for tree in &trees {
        for written in tableau::statement_tables(tree) {
            let key: Vec<String> = written.iter().map(|p| p.to_lowercase()).collect();
            if !done.insert(key.clone()) {
                continue;
            }
            let (full, _, _) = tableau::complete_sql_table(&written, old_conn);
            let mut target = move_table(&full)?;
            if target == full {
                let (still, _, _) = tableau::complete_sql_table(&written, new_conn);
                if still == full {
                    continue;
                }
                // the swap changes what a short name resolves to: write the table out in full
                target = full.clone();
                out.kept.push((written.join("."), full.clone()));
            }
            let (short, _, _) = tableau::complete_sql_table(&written, new_conn);
            if short == target {
                if target != full {
                    out.moved.push((full.clone(), target.clone()));
                }
                continue; // the short form still resolves to the moved table
            }
            let places: Vec<&Written> = spelled
                .iter()
                .filter(|w| w.parts.iter().map(|p| p.to_lowercase()).collect::<Vec<_>>() == key)
                .collect();
            if places.is_empty() {
                return refuse(format!(
                    "custom SQL table {}: where it is written could not be found",
                    written.join(".")
                ));
            }
            let quote_all = !target.split('.').all(plain_identifier);
            for place in places {
                let source = &sql[place.start..place.end];
                let plain: String = source.chars().filter(|c| *c != '`' && *c != ' ').collect();
                if plain.to_lowercase() != written.join(".").to_lowercase() {
                    return refuse(format!(
                        "custom SQL table {} is written as {}; not edited",
                        written.join("."),
                        py_repr(source)
                    ));
                }
                let text = if source.starts_with('`') || quote_all {
                    format!("`{target}`")
                } else {
                    target.clone()
                };
                out.replacements.push((place.start, place.end, text));
            }
            mapping.insert(key, target.split('.').map(str::to_string).collect());
            if target != full {
                out.moved.push((full.clone(), target.clone()));
            }
        }
    }
    if out.replacements.is_empty() {
        return Ok(out);
    }
    out.replacements.sort();
    for pair in out.replacements.windows(2) {
        if pair[1].0 < pair[0].1 {
            return refuse("two custom SQL tables overlap; not edited");
        }
    }
    let mut new_sql = String::with_capacity(sql.len());
    let mut cursor = 0;
    for (start, end, text) in &out.replacements {
        new_sql.push_str(&sql[cursor..*start]);
        new_sql.push_str(text);
        cursor = *end;
    }
    new_sql.push_str(&sql[cursor..]);
    let new_trees = tableau::parse_bigquery(&new_sql)
        .map_err(|e| PatchRefused(format!("the edited custom SQL does not parse: {e}")))?;
    let expected = normalized(trees, &mapping);
    let actual = normalized(new_trees, &HashMap::new());
    if expected != actual {
        return refuse(
            "the edited custom SQL is not the old query with the table names mapped; not edited",
        );
    }
    out.sql = new_sql;
    Ok(out)
}

/// Point fields at renamed warehouse columns: `<cols><map value>`, `<remote-name>` and `<remote-alias>`.
fn swap_columns(
    doc: &Document,
    out: &mut Plan,
    element: usize,
    ds: &DsRef,
    column_map: &IndexMap<String, String>,
) -> Result<(), PatchRefused> {
    let t = &doc.tree;
    let relations: HashMap<&str, &RelationView> =
        ds.relations.iter().map(|r| (r.name.as_str(), r)).collect();
    let Some(connection) = t.child_named(element, "connection") else {
        return refuse(format!(
            "data source {} has no connection",
            py_repr(&ds.caption)
        ));
    };
    let mut maps: HashMap<String, Vec<usize>> = HashMap::new();
    for mapping in t.iter(connection) {
        if t.local(mapping) == "map" {
            if let Some(key) = t.get_nonempty(mapping, "key") {
                maps.entry(key.to_string()).or_default().push(mapping);
            }
        }
    }
    let mut hits: IndexMap<String, usize> = column_map.keys().map(|k| (k.clone(), 0)).collect();
    let mut in_sql: HashMap<String, String> = HashMap::new();
    for record in t.iter(connection) {
        if t.local(record) != "metadata-record" || t.get(record, "class") != Some("column") {
            continue;
        }
        let child = |name: &str| {
            t.children(record)
                .iter()
                .copied()
                .find(|&c| t.local(c) == name)
        };
        let Some(remote) = child("remote-name") else {
            continue;
        };
        let remote_text = t.text(remote).unwrap_or("").to_string();
        let Some(new) = column_map.get(&remote_text) else {
            continue;
        };
        let relation = child("parent-name")
            .and_then(|p| split_ref(t.text(p).unwrap_or("")))
            .and_then(|p| p.into_iter().next())
            .unwrap_or_default();
        if relations.get(relation.as_str()).map(|r| r.kind.as_str()) != Some("table") {
            // a custom SQL column: its name comes from the SQL, which is not edited
            in_sql.insert(remote_text.clone(), relation);
            continue;
        }
        *hits.get_mut(&remote_text).expect("a column of the map") += 1;
        let field_name = child("local-name")
            .and_then(|l| split_ref(t.text(l).unwrap_or("")))
            .and_then(|p| p.into_iter().next())
            .unwrap_or_default();
        set_text(doc, out, remote, new)?;
        if let Some(alias) = child("remote-alias") {
            if t.text(alias) == Some(remote_text.as_str()) {
                set_text(doc, out, alias, new)?;
            }
        }
        for &mapping in maps.get(&bracket(&field_name)).into_iter().flatten() {
            if let Some(parts) = split_ref(t.get(mapping, "value").unwrap_or("")) {
                if parts.last() == Some(&remote_text) && (parts.len() == 1 || parts[0] == relation)
                {
                    let mut written: Vec<String> = parts[..parts.len() - 1]
                        .iter()
                        .map(|p| bracket(p))
                        .collect();
                    written.push(bracket(new));
                    set_attr(doc, out, mapping, "value", &written.join("."))?;
                }
            }
        }
        out.overrides
            .remote_columns
            .insert((ds.name.clone(), field_name), new.clone());
    }
    for (old, count) in &hits {
        if *count > 0 {
            continue;
        }
        if let Some(relation) = in_sql.get(old) {
            return refuse(format!(
                "column {} comes from custom SQL {}; change the SQL instead",
                py_repr(old),
                py_repr(relation)
            ));
        }
        return refuse(format!(
            "data source {} reads no warehouse column {}",
            py_repr(&ds.caption),
            py_repr(old)
        ));
    }
    out.checks.push(format!(
        "columns remapped: {}; fields keep their internal names, so formulas, sheets and filters are unchanged",
        column_map
            .iter()
            .map(|(a, b)| format!("{a} -> {b}"))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    Ok(())
}

// ------------------------------------------------------------------------------------------- running

fn xml_differences(
    before: &Document,
    after: &Document,
) -> Result<BTreeSet<(usize, String)>, PatchRefused> {
    let (old, new) = (&before.tree, &after.tree);
    if old.len() != new.len() {
        return refuse(format!(
            "the edit changed the number of XML elements ({} -> {})",
            old.len(),
            new.len()
        ));
    }
    let mut changed = BTreeSet::new();
    for (number, (a, b)) in old.elements.iter().zip(&new.elements).enumerate() {
        if a.tag != b.tag {
            return refuse(format!(
                "element {number} changed from <{}> to <{}>",
                a.tag, b.tag
            ));
        }
        let a_attrs: BTreeMap<&str, &str> = a
            .attrs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let b_attrs: BTreeMap<&str, &str> = b
            .attrs
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let keys: BTreeSet<&str> = a_attrs.keys().chain(b_attrs.keys()).copied().collect();
        for key in keys {
            if a_attrs.get(key) != b_attrs.get(key) {
                changed.insert((number, key.to_string()));
            }
        }
        if a.text.as_deref().unwrap_or("") != b.text.as_deref().unwrap_or("") {
            changed.insert((number, "#text".to_string()));
        }
        if a.tail.as_deref().unwrap_or("") != b.tail.as_deref().unwrap_or("") {
            changed.insert((number, "#tail".to_string()));
        }
    }
    Ok(changed)
}

/// Python's `json.dumps(value, ensure_ascii=False, sort_keys=True)`.
pub fn py_json(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_default(),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_json).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            format!(
                "{{{}}}",
                keys.iter()
                    .map(|k| format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_default(),
                        py_json(&map[*k])
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }
}

fn short(value: &Value) -> String {
    let text = match value {
        Value::String(s) => py_repr(s),
        other => py_json(other),
    };
    if text.chars().count() <= 120 {
        text
    } else {
        format!("{}...", text.chars().take(117).collect::<String>())
    }
}

const IDENTITY: &[&str] = &["datasource", "name", "field", "member", "sheet"];

fn identity(item: &Value) -> Option<Vec<(String, String)>> {
    let map = item.as_object()?;
    let key: Vec<(String, String)> = IDENTITY
        .iter()
        .filter_map(|k| {
            map.get(*k)
                .and_then(Value::as_str)
                .map(|v| (k.to_string(), v.to_string()))
        })
        .collect();
    (!key.is_empty()).then_some(key)
}

fn label(key: &[(String, String)]) -> String {
    for wanted in ["name", "member", "field", "sheet"] {
        if let Some((_, v)) = key.iter().find(|(k, _)| k == wanted) {
            if !v.is_empty() {
                return v.clone();
            }
        }
    }
    format!("{key:?}")
}

/// Every difference between two views as `path: old -> new`.
///
/// List items that carry a name (fields, sheets, filters, colors) are matched by it, so a renamed
/// field that sorts elsewhere is reported once, as a changed caption, and not as a shuffled list.
pub fn view_changes(before: &Value, after: &Value, path: &str) -> Vec<String> {
    if let (Value::Object(a), Value::Object(b)) = (before, after) {
        let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
        let mut out = Vec::new();
        for key in keys {
            match (a.get(key), b.get(key)) {
                (None, Some(new)) => out.push(format!("{path}/{key}: added {}", short(new))),
                (Some(old), None) => {
                    out.push(format!("{path}/{key}: removed (was {})", short(old)))
                }
                (Some(old), Some(new)) if old != new => {
                    out.extend(view_changes(old, new, &format!("{path}/{key}")))
                }
                _ => {}
            }
        }
        return out;
    }
    if let (Value::Array(a), Value::Array(b)) = (before, after) {
        let old_keys: Vec<Option<Vec<(String, String)>>> = a.iter().map(identity).collect();
        let new_keys: Vec<Option<Vec<(String, String)>>> = b.iter().map(identity).collect();
        let unique = |keys: &[Option<Vec<(String, String)>>]| {
            keys.iter().collect::<HashSet<_>>().len() == keys.len()
        };
        let keyed = old_keys.iter().all(Option::is_some)
            && new_keys.iter().all(Option::is_some)
            && unique(&old_keys)
            && unique(&new_keys);
        if keyed {
            let old_items: HashMap<&Vec<(String, String)>, &Value> =
                old_keys.iter().flatten().zip(a.iter()).collect();
            let new_items: HashMap<&Vec<(String, String)>, &Value> =
                new_keys.iter().flatten().zip(b.iter()).collect();
            let mut order: Vec<&Vec<(String, String)>> = old_keys.iter().flatten().collect();
            order.extend(
                new_keys
                    .iter()
                    .flatten()
                    .filter(|k| !old_items.contains_key(k)),
            );
            let mut out = Vec::new();
            for key in order {
                let shown = format!("{path}[{}]", label(key));
                match (old_items.get(key), new_items.get(key)) {
                    (Some(_), None) => out.push(format!("{shown}: removed")),
                    (None, Some(new)) => out.push(format!("{shown}: added {}", short(new))),
                    (Some(old), Some(new)) if old != new => {
                        out.extend(view_changes(old, new, &shown))
                    }
                    _ => {}
                }
            }
            if out.is_empty() && old_keys != new_keys {
                out.push(format!("{path}: same items in another order"));
            }
            return out;
        }
        if a.len() == b.len() {
            let mut out = Vec::new();
            for (number, (x, y)) in a.iter().zip(b).enumerate() {
                if x != y {
                    out.extend(view_changes(x, y, &format!("{path}[{number}]")));
                }
            }
            return out;
        }
    }
    vec![format!(
        "{}: {} -> {}",
        if path.is_empty() { "/" } else { path },
        short(before),
        short(after)
    )]
}

/// Where two views differ, as short paths, for a refusal message.
fn diff_paths(before: &Value, after: &Value, path: &str) -> Vec<String> {
    let same_type = std::mem::discriminant(before) == std::mem::discriminant(after);
    if !same_type {
        return vec![if path.is_empty() {
            "/".into()
        } else {
            path.to_string()
        }];
    }
    match (before, after) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            let mut out = Vec::new();
            for key in keys {
                let (x, y) = (
                    a.get(key).unwrap_or(&Value::Null),
                    b.get(key).unwrap_or(&Value::Null),
                );
                if x != y {
                    out.extend(diff_paths(x, y, &format!("{path}/{key}")));
                }
            }
            out
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                return vec![format!("{path} ({} -> {} items)", a.len(), b.len())];
            }
            let mut out = Vec::new();
            for (number, (x, y)) in a.iter().zip(b).enumerate() {
                if x != y {
                    let shown = x
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|n| !n.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| number.to_string());
                    out.extend(diff_paths(x, y, &format!("{path}[{shown}]")));
                }
            }
            out
        }
        _ if before != after => vec![if path.is_empty() {
            "/".into()
        } else {
            path.to_string()
        }],
        _ => Vec::new(),
    }
}

fn format_range(start: usize, stop: usize) -> String {
    let length = stop - start;
    let beginning = start + 1;
    match length {
        1 => format!("{beginning}"),
        0 => format!("{},0", beginning - 1),
        _ => format!("{beginning},{length}"),
    }
}

/// A unified diff in the shape of Python's `difflib.unified_diff(..., lineterm="")`.
pub fn unified(old: &[&str], new: &[&str], from: &str, to: &str, context: usize) -> Vec<String> {
    let ops = similar::capture_diff_slices(similar::Algorithm::Myers, old, new);
    let groups = similar::group_diff_ops(ops, context);
    if groups.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!("--- {from}"), format!("+++ {to}")];
    for group in groups {
        let (first, last) = (&group[0], &group[group.len() - 1]);
        let (old_start, new_start) = (first.old_range().start, first.new_range().start);
        let (old_end, new_end) = (last.old_range().end, last.new_range().end);
        out.push(format!(
            "@@ -{} +{} @@",
            format_range(old_start, old_end),
            format_range(new_start, new_end)
        ));
        for op in &group {
            match op.tag() {
                similar::DiffTag::Equal => {
                    out.extend(old[op.old_range()].iter().map(|l| format!(" {l}")))
                }
                similar::DiffTag::Delete => {
                    out.extend(old[op.old_range()].iter().map(|l| format!("-{l}")))
                }
                similar::DiffTag::Insert => {
                    out.extend(new[op.new_range()].iter().map(|l| format!("+{l}")))
                }
                similar::DiffTag::Replace => {
                    out.extend(old[op.old_range()].iter().map(|l| format!("-{l}")));
                    out.extend(new[op.new_range()].iter().map(|l| format!("+{l}")));
                }
            }
        }
    }
    out
}

/// A unified diff of two texts. Most patches change values inside lines, so when the line counts
/// agree the lines are compared pairwise (linear); otherwise a full diff is made.
pub fn unified_diff(old: &[&str], new: &[&str], name: &str, context: usize) -> Vec<String> {
    if old.len() != new.len() {
        return unified(
            old,
            new,
            &format!("a/{name}"),
            &format!("b/{name}"),
            context,
        );
    }
    let changed: Vec<usize> = (0..old.len()).filter(|&i| old[i] != new[i]).collect();
    if changed.is_empty() {
        return Vec::new();
    }
    let mut out = vec![format!("--- a/{name}"), format!("+++ b/{name}")];
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for number in changed {
        match groups.last_mut() {
            Some(group) if number - group[group.len() - 1] <= 2 * context + 1 => group.push(number),
            _ => groups.push(vec![number]),
        }
    }
    for group in groups {
        let start = group[0].saturating_sub(context);
        let end = (group[group.len() - 1] + context + 1).min(old.len());
        out.push(format!(
            "@@ -{},{} +{},{} @@",
            start + 1,
            end - start,
            start + 1,
            end - start
        ));
        for number in start..end {
            if old[number] == new[number] {
                out.push(format!(" {}", old[number]));
            } else {
                out.push(format!("-{}", old[number]));
                out.push(format!("+{}", new[number]));
            }
        }
    }
    out
}

/// Python's `str.splitlines()`: `\n`, `\r\n` and `\r` end a line; no empty last line.
pub fn split_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                out.push(&text[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                out.push(&text[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

fn view_json(view: &WorkbookView) -> Value {
    serde_json::to_value(view).unwrap_or(Value::Null)
}

/// Plan, apply in memory, re-parse, diff and check one patch (see the module documentation).
pub fn run(book: &Workbook, patch: &Patch) -> Result<PatchResult, PatchRefused> {
    run_with(book, patch.kind(), &|doc, view| patch.plan(doc, view))
}

/// [`run`] with any planner: a plan that is wrong is caught by the same checks.
pub fn run_with(
    book: &Workbook,
    kind: &str,
    planner: &dyn Fn(&Document, &WorkbookView) -> Result<Plan, PatchRefused>,
) -> Result<PatchResult, PatchRefused> {
    let label = book.label();
    let (text, bom) = decode_for_patch(book)?;
    let doc = scan(&text)
        .map_err(|e| PatchRefused(format!("the workbook cannot be edited in place: {e}")))?;
    let before = tableau::build_view(&doc.tree, &Overrides::default(), Some(&label));
    let plan = planner(&doc, &before)?;
    let new_text = apply_edits(&text, &plan.edits)?;
    let new_doc = scan(&new_text).map_err(|e| {
        PatchRefused(format!(
            "the edited workbook does not parse again ({e}); nothing was written"
        ))
    })?;
    let changed = xml_differences(&doc, &new_doc)?;
    let extra: Vec<&(usize, String)> = changed.difference(&plan.touched).take(5).collect();
    if !extra.is_empty() {
        return refuse(format!(
            "the edit changed XML it did not plan to: {}",
            extra
                .iter()
                .map(|(i, k)| format!("({i}, {})", py_repr(k)))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    let touched_unchanged = plan.touched.difference(&changed).count();
    let expected = tableau::build_view(&doc.tree, &plan.overrides, Some(&label));
    let actual = tableau::build_view(&new_doc.tree, &Overrides::default(), Some(&label));
    if actual != expected {
        let where_: Vec<String> = diff_paths(&view_json(&expected), &view_json(&actual), "")
            .into_iter()
            .take(8)
            .collect();
        return refuse(format!(
            "the patched workbook differs from the intended change at {}; nothing was written",
            where_.join(", ")
        ));
    }
    let old_problems: HashSet<&String> = before.problems.iter().collect();
    let new_problems: Vec<&String> = actual
        .problems
        .iter()
        .filter(|p| !old_problems.contains(p))
        .collect();
    if !new_problems.is_empty() {
        return refuse(format!(
            "the patch would add problems: {}",
            new_problems
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    let mut new_xml = bom;
    new_xml.extend_from_slice(new_text.as_bytes());
    let original = book.original().to_vec();
    let mut checks_package = Vec::new();
    let patched = if book.kind == WorkbookKind::Twbx {
        let archive = book.package.as_deref().unwrap_or_default();
        let member = book.member.as_deref().unwrap_or_default();
        let rewritten = replace_member(archive, member, &new_xml).map_err(|e| {
            PatchRefused(format!(
                "the packaged workbook cannot be rewritten safely: {e}"
            ))
        })?;
        checks_package.push(
            "the .twbx was read back: every other member is byte for byte the same".to_string(),
        );
        rewritten
    } else {
        new_xml
    };
    let everything = TextOptions {
        max_chars: usize::MAX / 2,
        ..TextOptions::default()
    };
    let before_text = render_text(&before, &everything);
    let after_text = render_text(&actual, &everything);
    let view_diff: Vec<String> = unified(
        &split_lines(&before_text),
        &split_lines(&after_text),
        "before",
        "after",
        0,
    )
    .into_iter()
    .filter(|line| !line.starts_with("@@"))
    .collect();
    let name = book.member.clone().unwrap_or_else(|| book.name.clone());
    let xml_diff = unified_diff(&split_lines(&text), &split_lines(&new_text), &name, 1);
    let mut checks = vec![
        "re-parsed with the XML parser and the span scanner".to_string(),
        format!(
            "XML diff: {} {} changed, all of them planned; same {} elements in the same order",
            changed.len(),
            if changed.len() == 1 {
                "value"
            } else {
                "values"
            },
            new_doc.tree.len()
        ),
        "view diff: the patched view equals the original view with the intended change".to_string(),
    ];
    checks.extend(plan.checks.iter().cloned());
    checks.extend(checks_package);
    if touched_unchanged > 0 {
        checks.push(format!(
            "{touched_unchanged} planned values already had the new value"
        ));
    }
    Ok(PatchResult {
        kind: kind.to_string(),
        description: plan.description,
        file: label,
        source: book.path.clone(),
        original,
        patched,
        changes: view_changes(&view_json(&before), &view_json(&actual), ""),
        view_diff,
        xml_diff,
        values_changed: changed.len(),
        checks,
        warnings: plan.warnings,
    })
}

/// Write the patched file atomically. Writing over the source checks first that it still holds
/// what was read.
pub fn write_result(result: &PatchResult, target: &Path) -> Result<(), PatchRefused> {
    let same = result
        .source
        .as_deref()
        .is_some_and(|source| crate::fsutil::path_key(source) == crate::fsutil::path_key(target));
    if same {
        let source = result.source.as_deref().expect("checked");
        let now = kumosql_core::fs_paths::read(source).map_err(|e| {
            PatchRefused(format!(
                "{} cannot be read: {e}",
                kumosql_core::fs_paths::display_path(source)
            ))
        })?;
        if now != result.original {
            return refuse(format!(
                "{} changed on disk since it was read; nothing was written",
                kumosql_core::fs_paths::display_path(source)
            ));
        }
    } else if target.is_dir() {
        return refuse(format!(
            "{} is a folder",
            kumosql_core::fs_paths::display_path(target)
        ));
    }
    crate::fsutil::write_atomic(target, &result.patched).map_err(|e| {
        PatchRefused(format!(
            "{} could not be written: {e}",
            kumosql_core::fs_paths::display_path(target)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_table_spans_with_dashes_quotes_and_commas() {
        let sql = "SELECT a FROM `p-1.d.t` AS x JOIN my-proj.ds.u ON TRUE, d2.v";
        let found = written_tables(sql).unwrap();
        let parts: Vec<Vec<String>> = found.iter().map(|w| w.parts.clone()).collect();
        assert_eq!(
            parts,
            vec![
                vec!["p-1".to_string(), "d".into(), "t".into()],
                vec!["my-proj".to_string(), "ds".into(), "u".into()],
                vec!["d2".to_string(), "v".into()],
            ]
        );
        assert_eq!(&sql[found[1].start..found[1].end], "my-proj.ds.u");
    }

    #[test]
    fn unified_diff_matches_difflib_headers() {
        let old = ["a", "b", "c"];
        let new = ["a", "x", "c", "d"];
        let diff = unified(&old, &new, "before", "after", 0);
        assert_eq!(diff[0], "--- before");
        assert!(diff.iter().any(|l| l.starts_with("@@ -2 +2 @@")));
        assert!(diff.contains(&"+d".to_string()));
    }
}
