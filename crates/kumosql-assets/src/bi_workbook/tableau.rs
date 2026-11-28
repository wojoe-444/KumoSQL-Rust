//! Read a Tableau workbook (`.twb`, or the `.twb` inside a `.twbx`) into a compact, deterministic view.
//!
//! The view ([`WorkbookView`], plain data with a JSON form) holds:
//!
//! * `datasources`: each data source's caption and internal name, its connections (class, project,
//!   dataset), its relations (warehouse tables and custom SQL, with the tables the SQL reads), its
//!   fields (calculated fields with their formula as written and with internal names such as
//!   `[Calculation_1368…]` replaced by captions), data source filters, default formats and member
//!   colors;
//! * `parameters`;
//! * `worksheets`: the data sources each sheet uses, the fields it uses directly, the fields it
//!   reaches only through calculated fields, its filters, shelves, mark colors and number formats;
//! * `dashboards`: the sheets on each dashboard or story, and its filter and parameter controls;
//! * `problems`: what does not add up, such as a formula naming a field the data source does not
//!   have, or two copies of one field declaration that disagree.
//!
//! [`build_view`] takes [`Overrides`]: the semantic change a patch intends ("this field's caption is
//! now X"). The patch module compares the view of the patched file against the view of the
//! original with the override, so a patch is accepted only when the file changed exactly as
//! intended (see [`super::patch`]).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

use kumosql_sql::ast::{Statement, TableName as SqlTableName};

use super::refs::{self as R, bracket, split_ref};
use super::tree::XmlTree;

pub const PARAMETERS: &str = "Parameters";
pub const USER_NS: &str = "{http://www.tableausoftware.com/xml/user}";

// ------------------------------------------------------------------------------------------ the view

/// A connection's details: `class`, `project`, `dataset`, `billing_project`, `server`, ... and, for a
/// named connection of a federated data source, `name`. Keys keep the order they are read in.
pub type ConnectionView = IndexMap<String, String>;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkbookView {
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub datasources: Vec<DatasourceView>,
    pub parameters: Vec<ParameterView>,
    pub worksheets: Vec<SheetView>,
    pub dashboards: Vec<DashboardView>,
    pub problems: Vec<String>,
    /// For a `.twbx`: the workbook member it was read from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PackageView {
    pub workbook: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DatasourceView {
    pub name: String,
    pub caption: String,
    pub connections: Vec<ConnectionView>,
    pub relations: Vec<RelationView>,
    pub fields: Vec<FieldView>,
    pub filters: Vec<FilterView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_colors: Vec<MemberColor>,
}

/// A warehouse table (`type: "table"`) or a custom SQL query (`type: "custom_sql"`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RelationView {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tables: Option<Vec<SqlTable>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unparsed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
}

/// A table a custom SQL query reads: completed to `project.dataset.table`, with how it was written
/// when the query left parts out.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, PartialOrd, Ord)]
pub struct SqlTable {
    pub table: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_from: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FieldView {
    pub name: String,
    pub caption: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datatype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formula_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<FieldRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// A field named from elsewhere: its data source caption, internal name (bracketed) and caption.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Hash)]
pub struct FieldRef {
    pub datasource: String,
    pub name: String,
    pub caption: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FilterView {
    pub datasource: String,
    pub field: String,
    pub caption: String,
    pub class: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ParameterView {
    pub name: String,
    pub caption: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub datatype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SheetView {
    pub name: String,
    pub datasources: Vec<String>,
    pub fields: Vec<FieldRef>,
    pub through_calculations: Vec<FieldRef>,
    pub filters: Vec<FilterView>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub shelves: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mark_colors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<FormatView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_colors: Vec<MemberColor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FormatView {
    pub datasource: String,
    pub field: String,
    pub caption: String,
    pub format: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MemberColor {
    pub datasource: String,
    pub field: String,
    pub caption: String,
    pub member: String,
    pub color: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DashboardView {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub sheets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filter_controls: Vec<FilterControl>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameter_controls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FilterControl {
    pub sheet: Option<String>,
    pub caption: String,
}

// ------------------------------------------------------------------------------------------ overrides

/// What a patch means to change, keyed by internal names. Empty means "read the file as it is".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    /// (datasource, field) -> caption
    pub captions: BTreeMap<(String, String), String>,
    /// (datasource, connection) -> key -> value
    pub connections: BTreeMap<(String, String), IndexMap<String, String>>,
    /// (datasource, relation) -> project.dataset.table
    pub tables: BTreeMap<(String, String), String>,
    /// (datasource, relation) -> custom SQL text
    pub sql: BTreeMap<(String, String), String>,
    /// (datasource, field) -> warehouse column
    pub remote_columns: BTreeMap<(String, String), String>,
    /// (datasource, field) -> format
    pub default_formats: BTreeMap<(String, String), String>,
    /// (sheet, datasource, field) -> format
    pub sheet_formats: BTreeMap<(String, String, String), String>,
    /// sheet -> color
    pub mark_colors: BTreeMap<String, String>,
    /// (datasource, field, member) -> color
    pub member_colors: BTreeMap<(String, String, String), String>,
}

fn key2(a: &str, b: &str) -> (String, String) {
    (a.to_string(), b.to_string())
}

fn unbracket(name: Option<&str>) -> String {
    let name = name.unwrap_or("");
    match split_ref(name) {
        Some(parts) if !parts.is_empty() => parts.last().cloned().unwrap_or_default(),
        _ => name.to_string(),
    }
}

// ---------------------------------------------------------------------------------------- connections

const CONNECTION_KEYS: &[(&str, &[&str])] = &[
    ("class", &["class"]),
    ("project", &["CATALOG", "project"]),
    ("dataset", &["schema", "dataset"]),
    ("billing_project", &["EXECCATALOG"]),
    ("server", &["server"]),
    ("dbname", &["dbname"]),
    ("warehouse", &["warehouse"]),
    ("filename", &["filename"]),
];

/// The details of one `<connection>` element.
pub fn connection_view(tree: &XmlTree, conn: usize) -> ConnectionView {
    let mut out = IndexMap::new();
    for (key, attrs) in CONNECTION_KEYS {
        for attr in *attrs {
            if let Some(value) = tree.get_nonempty(conn, attr) {
                out.insert(key.to_string(), value.to_string());
                break;
            }
        }
    }
    out
}

fn conn_get<'a>(connection: &'a ConnectionView, key: &str) -> Option<&'a str> {
    connection
        .get(key)
        .map(String::as_str)
        .filter(|v| !v.is_empty())
}

/// The warehouse table of a `table='[project.dataset].[table]'` attribute, filled from the
/// connection when the attribute leaves out the project or dataset. Returns the name and whether
/// it was complete as written.
pub fn relation_table(table: Option<&str>, connection: &ConnectionView) -> (Option<String>, bool) {
    let Some(parts) = split_ref(table.unwrap_or("")).filter(|p| !p.is_empty()) else {
        return (None, false);
    };
    let mut names: Vec<String> = Vec::new();
    for (number, part) in parts.iter().enumerate() {
        if number < parts.len() - 1 && part.contains('.') {
            // "[acme.sales].[orders]"; a project id may hold ":" but never "."
            let (a, b) = part.rsplit_once('.').expect("contains a dot");
            names.push(a.to_string());
            names.push(b.to_string());
        } else {
            names.push(part.clone());
        }
    }
    let complete = names.len() >= 3;
    if names.len() == 2 {
        if let Some(project) = conn_get(connection, "project") {
            names.insert(0, project.to_string());
        }
    } else if names.len() == 1 {
        if let Some(dataset) = conn_get(connection, "dataset") {
            names.insert(0, dataset.to_string());
        }
        if names.len() == 2 {
            if let Some(project) = conn_get(connection, "project") {
                names.insert(0, project.to_string());
            }
        }
    }
    (Some(names.join(".")), complete)
}

fn parameter_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"<\[Parameters\]\.\[(?:[^\]]|\]\])*\]>").expect("valid pattern")
    })
}

/// The SQL with each Tableau parameter (`<[Parameters].[Name]>`) replaced by `NULL` padded to the
/// same length in bytes, so offsets stay the same.
pub fn without_parameters(sql: &str) -> String {
    parameter_pattern()
        .replace_all(sql, |found: &regex::Captures| {
            let width = found[0].len();
            format!("{:<width$}", "NULL")
        })
        .into_owned()
}

/// The statements of `sql` in the BigQuery dialect, with Tableau parameters read as `NULL`.
pub fn parse_bigquery(sql: &str) -> Result<Vec<Statement>, String> {
    kumosql_sql::parse_statements(&without_parameters(sql)).map_err(|e| e.to_string())
}

fn statement_kind(statement: &Statement) -> &'static str {
    match statement {
        Statement::Query(_) => "Query",
        Statement::CreateTable(_) => "CreateTable",
        Statement::CreateView(_) => "CreateView",
        Statement::Insert(_) => "Insert",
        Statement::Update(_) => "Update",
        Statement::Delete(_) => "Delete",
        Statement::Merge(_) => "Merge",
        Statement::Raw(_) => "a statement the parser keeps as raw text",
        _ => "a script statement",
    }
}

fn is_query_like(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Query(_)
            | Statement::CreateTable(_)
            | Statement::CreateView(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_)
    )
}

/// The written parts of a table name (`[project, dataset, table]` without the missing ones).
pub fn sql_table_parts(name: &SqlTableName) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(project) = name.project.as_deref().filter(|p| !p.is_empty()) {
        parts.push(project.to_string());
    }
    if let Some(dataset) = name.dataset.as_deref().filter(|d| !d.is_empty()) {
        parts.push(dataset.to_string());
    }
    if !name.name.is_empty() {
        parts.push(name.name.clone());
    }
    parts
}

/// The tables a statement names (reads, and the table a DML or DDL statement writes), CTE names
/// left out, in first-seen order.
pub fn statement_tables(statement: &Statement) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut seen: HashSet<Vec<String>> = HashSet::new();
    let mut push = |parts: Vec<String>| {
        if parts.is_empty() {
            return;
        }
        let key: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        if seen.insert(key) {
            out.push(parts);
        }
    };
    if !matches!(statement, Statement::Query(_)) {
        if let Some(target) = statement.target_table() {
            push(sql_table_parts(&target));
        }
    }
    for table in statement.referenced_tables() {
        push(sql_table_parts(&table));
    }
    out
}

/// The warehouse tables a custom SQL query reads, parsed by `kumosql-sql` in the BigQuery dialect.
///
/// Returns `(tables, None)`, or `([], Some(reason))` when the SQL cannot be parsed: an unparsed
/// query is reported, never guessed at. Tableau parameters are values, so each is read as `NULL`.
///
/// BigQuery resolves `dataset.table` in the project that runs the query, which for a Tableau
/// connection is its billing project (`EXECCATALOG`) when it has one, else its project; such a
/// table is completed that way and keeps `written` and `completed_from`. A bare `table` is
/// completed with the connection's dataset too (`completed_from: "connection dataset"`).
pub fn custom_sql_tables(
    sql: &str,
    connection: &ConnectionView,
) -> (Vec<SqlTable>, Option<String>) {
    let statements = match parse_bigquery(sql) {
        Ok(statements) => statements,
        Err(message) => {
            let first: String = message
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect();
            return (
                Vec::new(),
                Some(format!(
                    "kumosql-sql could not parse it (BigQuery dialect): {first}"
                )),
            );
        }
    };
    if statements.is_empty() {
        return (Vec::new(), Some("the custom SQL is empty".into()));
    }
    for statement in &statements {
        if !is_query_like(statement) {
            return (
                Vec::new(),
                Some(format!(
                    "the custom SQL is not a query the parser understands ({})",
                    statement_kind(statement)
                )),
            );
        }
    }
    let mut found: BTreeMap<String, SqlTable> = BTreeMap::new();
    for statement in &statements {
        for parts in statement_tables(statement) {
            let (name, written, from) = complete_sql_table(&parts, connection);
            found.entry(name.clone()).or_insert(SqlTable {
                table: name,
                written,
                completed_from: from,
            });
        }
    }
    (found.into_values().collect(), None)
}

/// The project a `dataset.table` in custom SQL resolves in, and where that came from.
pub fn sql_default_project(connection: &ConnectionView) -> (Option<String>, &'static str) {
    if let Some(billing) = conn_get(connection, "billing_project") {
        return (Some(billing.to_string()), "billing project");
    }
    (
        conn_get(connection, "project").map(str::to_string),
        "connection project",
    )
}

/// `project.dataset.table` for the parts a custom SQL query wrote, with `written` and
/// `completed_from` when it was filled in.
pub fn complete_sql_table(
    parts: &[String],
    connection: &ConnectionView,
) -> (String, Option<String>, Option<String>) {
    let mut names: Vec<String> = parts.to_vec();
    let written = names.join(".");
    let mut sources: Vec<&str> = Vec::new();
    if names.len() == 1 {
        if let Some(dataset) = conn_get(connection, "dataset") {
            names.insert(0, dataset.to_string());
            sources.push("connection dataset");
        }
    }
    let (project, source) = sql_default_project(connection);
    if names.len() == 2 {
        if let Some(project) = project {
            names.insert(0, project);
            sources.push(source);
        }
    }
    let name = names.join(".");
    if name == written {
        return (name, None, None);
    }
    (name, Some(written), Some(sources.join(" and ")))
}

// ------------------------------------------------------------------------------------------ the model

#[derive(Debug, Clone, Default)]
struct FieldEntry {
    name: String,
    kind: String,
    datatype: Option<String>,
    role: Option<String>,
    caption: Option<String>,
    default_format: Option<String>,
    hidden: bool,
    value: Option<String>,
    domain: Option<String>,
    formula_raw: Option<String>,
    source: Option<String>,
    remote_record: Option<(String, String)>,
    remote_map: Option<(String, String)>,
    remote: Option<String>,
}

impl FieldEntry {
    fn new(name: &str) -> Self {
        FieldEntry {
            name: name.to_string(),
            kind: "column".into(),
            ..FieldEntry::default()
        }
    }
}

type Pair = (String, String);

/// Everything [`build_view`] reads, in one pass over the tree; captions resolved through the overrides.
struct Model<'a> {
    tree: &'a XmlTree,
    o: &'a Overrides,
    problems: Vec<String>,
    datasources: Vec<usize>,
    ds_by_name: IndexMap<String, usize>,
    ds_caption: IndexMap<String, String>,
    fields: IndexMap<String, IndexMap<String, FieldEntry>>,
}

impl<'a> Model<'a> {
    fn new(tree: &'a XmlTree, o: &'a Overrides) -> Self {
        let datasources = tree
            .child_named(0, "datasources")
            .map(|holder| tree.children_named(holder, "datasource"))
            .unwrap_or_default();
        let mut ds_by_name = IndexMap::new();
        for &ds in &datasources {
            ds_by_name.insert(tree.get_or(ds, "name", "").to_string(), ds);
        }
        let ds_caption = ds_by_name
            .iter()
            .map(|(name, &ds)| {
                (
                    name.clone(),
                    tree.get_nonempty(ds, "caption").unwrap_or(name).to_string(),
                )
            })
            .collect();
        let mut model = Model {
            tree,
            o,
            problems: Vec::new(),
            datasources,
            ds_by_name,
            ds_caption,
            fields: IndexMap::new(),
        };
        let names: Vec<(String, usize)> = model
            .ds_by_name
            .iter()
            .map(|(k, &v)| (k.clone(), v))
            .collect();
        for (name, ds) in names {
            let fields = model.read_fields(&name, ds);
            model.fields.insert(name, fields);
        }
        model.check_copies();
        model
    }

    fn ds_caption_of(&self, ds_name: &str) -> String {
        self.ds_caption
            .get(ds_name)
            .cloned()
            .unwrap_or_else(|| ds_name.to_string())
    }

    fn read_fields(&mut self, ds_name: &str, ds: usize) -> IndexMap<String, FieldEntry> {
        let t = self.tree;
        let mut fields: IndexMap<String, FieldEntry> = IndexMap::new();
        if let Some(connection) = t.child_named(ds, "connection") {
            for record in t.descendants_named(connection, "metadata-record") {
                if t.get(record, "class") != Some("column") {
                    continue;
                }
                let local_name = unbracket(t.child_text(record, "local-name"));
                if local_name.is_empty() {
                    continue;
                }
                let entry = fields
                    .entry(local_name.clone())
                    .or_insert_with(|| FieldEntry::new(&local_name));
                let remote = t
                    .child_text(record, "remote-name")
                    .unwrap_or("")
                    .to_string();
                let parent = unbracket(t.child_text(record, "parent-name"));
                entry.remote_record = Some((parent, remote));
                if let Some(local_type) =
                    t.child_text(record, "local-type").filter(|v| !v.is_empty())
                {
                    if entry.datatype.is_none() {
                        entry.datatype = Some(local_type.to_string());
                    }
                }
            }
            for cols in t.descendants_named(connection, "cols") {
                for mapping in t.children_named(cols, "map") {
                    let key = unbracket(t.get(mapping, "key"));
                    let value = split_ref(t.get(mapping, "value").unwrap_or(""));
                    if let Some(value) = value.filter(|v| !v.is_empty()) {
                        if key.is_empty() {
                            continue;
                        }
                        let entry = fields
                            .entry(key.clone())
                            .or_insert_with(|| FieldEntry::new(&key));
                        entry.remote_map = Some(if value.len() == 2 {
                            (value[0].clone(), value[1].clone())
                        } else {
                            (String::new(), value.last().cloned().unwrap_or_default())
                        });
                    }
                }
            }
        }
        for column in t.children_named(ds, "column") {
            let name = unbracket(t.get(column, "name"));
            if name.is_empty() {
                continue;
            }
            let entry = fields
                .entry(name.clone())
                .or_insert_with(|| FieldEntry::new(&name));
            if let Some(v) = t.get_nonempty(column, "datatype") {
                entry.datatype = Some(v.to_string());
            }
            if let Some(v) = t.get_nonempty(column, "role") {
                entry.role = Some(v.to_string());
            }
            if let Some(v) = t.get(column, "caption") {
                entry.caption = Some(v.to_string());
            }
            if let Some(v) = t.get(column, "default-format") {
                entry.default_format = Some(v.to_string());
            }
            if t.get(column, "hidden") == Some("true") {
                entry.hidden = true;
            }
            if let Some(calculation) = t.child_named(column, "calculation") {
                let cls = t.get(calculation, "class");
                let formula = t.get(calculation, "formula");
                if ds_name == PARAMETERS || t.get_nonempty(column, "param-domain-type").is_some() {
                    entry.kind = "parameter".into();
                    entry.value = t.get(column, "value").or(formula).map(str::to_string);
                    if let Some(domain) = t.get_nonempty(column, "param-domain-type") {
                        entry.domain = Some(domain.to_string());
                    }
                } else if cls == Some("tableau") && formula.is_some() {
                    entry.kind = "calculated".into();
                    entry.formula_raw = formula.map(str::to_string);
                } else if cls == Some("categorical-bin") {
                    entry.kind = "group".into();
                    entry.source = Some(unbracket(t.get(calculation, "column")));
                } else if matches!(cls, Some("bin") | Some("quantitative-bin")) {
                    entry.kind = "bin".into();
                    entry.source = Some(unbracket(t.get(calculation, "column")));
                    if let Some(f) = formula.filter(|f| !f.is_empty()) {
                        entry.formula_raw = Some(f.to_string());
                    }
                }
            }
        }
        let caption = self.ds_caption_of(ds_name);
        for entry in fields.values_mut() {
            let key = key2(ds_name, &entry.name);
            if let Some(column) = self.o.remote_columns.get(&key) {
                let relation = entry
                    .remote_record
                    .as_ref()
                    .or(entry.remote_map.as_ref())
                    .map(|r| r.0.clone())
                    .unwrap_or_default();
                entry.remote = Some(if relation.is_empty() {
                    column.clone()
                } else {
                    format!("{relation}.{column}")
                });
            } else {
                let chosen = entry.remote_record.as_ref().or(entry.remote_map.as_ref());
                if let Some((relation, column)) = chosen {
                    entry.remote = Some(if relation.is_empty() {
                        column.clone()
                    } else {
                        format!("{relation}.{column}")
                    });
                }
                if let (Some(record), Some(mapping)) = (&entry.remote_record, &entry.remote_map) {
                    let differs = record.1 != mapping.1
                        || (!record.0.is_empty() && !mapping.0.is_empty() && record.0 != mapping.0);
                    if differs {
                        self.problems.push(format!(
                            "data source {}: field [{}] maps to {}.{} in <cols> but its metadata record says {}.{}",
                            py_repr(&caption),
                            entry.name,
                            mapping.0,
                            mapping.1,
                            record.0,
                            record.1
                        ));
                    }
                }
            }
            if let Some(format) = self.o.default_formats.get(&key) {
                entry.default_format = Some(format.clone());
            }
        }
        fields
    }

    fn caption(&self, ds_name: &str, name: &str) -> String {
        if let Some(caption) = self.o.captions.get(&key2(ds_name, name)) {
            return caption.clone();
        }
        if let Some(caption) = self
            .fields
            .get(ds_name)
            .and_then(|f| f.get(name))
            .and_then(|e| e.caption.as_deref())
            .filter(|c| !c.is_empty())
        {
            return caption.to_string();
        }
        name.to_string()
    }

    fn known(&self, ds_name: &str, name: &str) -> bool {
        self.fields
            .get(ds_name)
            .is_some_and(|f| f.contains_key(name))
    }

    fn entry(&self, ds_name: &str, name: &str) -> Option<&FieldEntry> {
        self.fields.get(ds_name).and_then(|f| f.get(name))
    }

    /// A sheet keeps a copy of each field declaration it depends on; the copies must agree with
    /// the data source.
    fn check_copies(&mut self) {
        let t = self.tree;
        let mut problems = Vec::new();
        for sheet in self.worksheets() {
            let sheet_name = t.get(sheet, "name").unwrap_or("");
            for deps in t.descendants_named(sheet, "datasource-dependencies") {
                let ds_name = t.get_or(deps, "datasource", "");
                for column in t.children_named(deps, "column") {
                    let name = unbracket(t.get(column, "name"));
                    let Some(entry) = self.entry(ds_name, &name) else {
                        continue;
                    };
                    let key = key2(ds_name, &name);
                    if self.o.captions.contains_key(&key) {
                        continue; // a caption patch states the copies' caption too
                    }
                    let copy = t.get(column, "caption");
                    if let (Some(own), Some(copy)) = (entry.caption.as_deref(), copy) {
                        if copy != own {
                            problems.push(format!(
                                "sheet {} declares [{name}] with caption {}, the data source with {}",
                                py_repr(sheet_name),
                                py_repr(copy),
                                py_repr(own)
                            ));
                        }
                    }
                    if !self.o.default_formats.contains_key(&key) {
                        if let (Some(own), Some(copy)) = (
                            entry.default_format.as_deref(),
                            t.get(column, "default-format"),
                        ) {
                            if own != copy {
                                problems.push(format!(
                                    "sheet {} declares [{name}] with default format {}, the data source with {}",
                                    py_repr(sheet_name),
                                    py_repr(copy),
                                    py_repr(own)
                                ));
                            }
                        }
                    }
                    if let Some(calculation) = t.child_named(column, "calculation") {
                        if let Some(own) = entry.formula_raw.as_deref() {
                            if t.get(calculation, "formula") != Some(own) {
                                problems.push(format!(
                                    "sheet {} has a different formula for [{name}] than the data source",
                                    py_repr(sheet_name)
                                ));
                            }
                        }
                    }
                }
            }
        }
        self.problems.extend(problems);
    }

    fn worksheets(&self) -> Vec<usize> {
        self.tree
            .child_named(0, "worksheets")
            .map(|w| self.tree.children_named(w, "worksheet"))
            .unwrap_or_default()
    }

    fn dashboards(&self) -> Vec<usize> {
        self.tree
            .child_named(0, "dashboards")
            .map(|d| self.tree.children_named(d, "dashboard"))
            .unwrap_or_default()
    }

    /// `(datasource, field)` a formula reference names, or `None` when it names nothing known.
    fn resolve(&self, ds_name: &str, parts: &[String]) -> Option<Pair> {
        if parts.len() == 2 {
            let (target_ds, name) = (&parts[0], &parts[1]);
            if self.ds_by_name.contains_key(target_ds) && self.known(target_ds, name) {
                return Some((target_ds.clone(), name.clone()));
            }
            return None;
        }
        if self.known(ds_name, &parts[0]) {
            return Some(key2(ds_name, &parts[0]));
        }
        None
    }

    /// The formula with internal names replaced by captions, and the fields it references, in order.
    fn formula_text(&mut self, ds_name: &str, formula: &str, owner: &str) -> (String, Vec<Pair>) {
        let mut out = String::new();
        let mut cursor = 0;
        let mut used: Vec<Pair> = Vec::new();
        for found in R::formula_refs(formula) {
            let target = self.resolve(ds_name, &found.parts);
            out.push_str(&formula[cursor..found.start]);
            match target {
                None => {
                    out.push_str(&formula[found.start..found.end]);
                    if !(found.parts.len() == 1 && found.parts[0].starts_with(':')) {
                        let problem = format!(
                            "the formula of {} refers to {}, which is not a field of {}",
                            py_repr(owner),
                            &formula[found.start..found.end],
                            py_repr(&self.ds_caption_of(ds_name))
                        );
                        self.problems.push(problem);
                    }
                }
                Some(target) => {
                    let caption = self.caption(&target.0, &target.1);
                    if target.0 != ds_name || found.parts.len() == 2 {
                        out.push_str(&bracket(&self.ds_caption_of(&target.0)));
                        out.push('.');
                        out.push_str(&bracket(&caption));
                    } else {
                        out.push_str(&bracket(&caption));
                    }
                    if !used.contains(&target) {
                        used.push(target);
                    }
                }
            }
            cursor = found.end;
        }
        out.push_str(&formula[cursor..]);
        (out, used)
    }

    /// The fields a field reads directly: those its formula references, or a group's or bin's
    /// source field.
    fn depends(&self, ds_name: &str, name: &str) -> Vec<Pair> {
        let Some(entry) = self.entry(ds_name, name) else {
            return Vec::new();
        };
        if let Some(formula) = &entry.formula_raw {
            if entry.kind == "calculated" || entry.kind == "bin" {
                let mut used = Vec::new();
                for found in R::formula_refs(formula) {
                    if let Some(target) = self.resolve(ds_name, &found.parts) {
                        if !used.contains(&target) {
                            used.push(target);
                        }
                    }
                }
                return used;
            }
        }
        match entry.source.as_deref() {
            Some(source) if !source.is_empty() && self.known(ds_name, source) => {
                vec![key2(ds_name, source)]
            }
            _ => Vec::new(),
        }
    }

    fn closure(&self, start: &[Pair]) -> BTreeSet<Pair> {
        let mut seen: BTreeSet<Pair> = BTreeSet::new();
        let mut todo: Vec<Pair> = start.to_vec();
        while let Some(item) = todo.pop() {
            for dep in self.depends(&item.0, &item.1) {
                if seen.insert(dep.clone()) {
                    todo.push(dep);
                }
            }
        }
        seen
    }
}

/// Python's `repr()` of a string, as the original messages quote names.
pub fn py_repr(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

// -------------------------------------------------------------------------------------------- filters

fn member(value: Option<&str>) -> String {
    value.unwrap_or("?").to_string()
}

fn filter_view(
    model: &Model,
    filt: usize,
    ds_name: &str,
    field_name: &str,
    label: &str,
) -> FilterView {
    let t = model.tree;
    let cls = t.get_or(filt, "class", "");
    let mut summary: Option<String> = None;
    match cls {
        "categorical" => {
            summary = t
                .child_named(filt, "groupfilter")
                .and_then(|group| groupfilter_summary(t, group, label));
        }
        "quantitative" => {
            let low = t.child_text(filt, "min");
            let high = t.child_text(filt, "max");
            let included = t.get_nonempty(filt, "included-values");
            summary = match (low, high) {
                (Some(low), Some(high)) => Some(format!("{label} between {low} and {high}")),
                (Some(low), None) => Some(format!("{label} >= {low}")),
                (None, Some(high)) => Some(format!("{label} <= {high}")),
                (None, None) => included.map(|v| format!("{label}: {v}")),
            };
        }
        "relative-date" => {
            let period = t.get_or(filt, "period-type", "period");
            if let (Some(first), Some(last)) =
                (t.get(filt, "first-period"), t.get(filt, "last-period"))
            {
                summary = Some(format!(
                    "{label}: {period}s {first} to {last} relative to today"
                ));
            }
        }
        _ => {}
    }
    let summary = summary.unwrap_or_else(|| {
        format!(
            "{label}: {} filter",
            if cls.is_empty() { "filter" } else { cls }
        )
    });
    FilterView {
        datasource: model.ds_caption_of(ds_name),
        field: bracket(field_name),
        caption: label.to_string(),
        class: cls.to_string(),
        summary,
    }
}

fn groupfilter_summary(t: &XmlTree, group: usize, label: &str) -> Option<String> {
    let function = t.get(group, "function");
    let exclusive = t.get(group, &format!("{USER_NS}ui-enumeration")) == Some("exclusive");
    match function {
        Some("member") => {
            return Some(format!(
                "{label} {} {}",
                if exclusive { "!=" } else { "=" },
                member(t.get(group, "member"))
            ))
        }
        Some("union") => {
            let inner = t.children_named(group, "groupfilter");
            let members: Vec<String> = inner
                .iter()
                .filter(|&&g| t.get(g, "function") == Some("member"))
                .map(|&g| member(t.get(g, "member")))
                .collect();
            if members.len() == inner.len() {
                return Some(format!(
                    "{label} {} ({})",
                    if exclusive { "not in" } else { "in" },
                    members.join(", ")
                ));
            }
        }
        Some("except") => {
            let inner = t.children_named(group, "groupfilter");
            if inner.len() == 2 && t.get(inner[0], "function") == Some("level-members") {
                if let Some(rest) = groupfilter_members(t, inner[1]) {
                    return Some(format!("{label} not in ({})", rest.join(", ")));
                }
            }
        }
        _ => {}
    }
    match function {
        Some("level-members") => Some(format!("{label}: all values")),
        Some("range") => Some(format!(
            "{label} between {} and {}",
            t.get(group, "from").unwrap_or("?"),
            t.get(group, "to").unwrap_or("?")
        )),
        _ => None,
    }
}

fn groupfilter_members(t: &XmlTree, group: usize) -> Option<Vec<String>> {
    match t.get(group, "function") {
        Some("member") => Some(vec![member(t.get(group, "member"))]),
        Some("union") => {
            let inner = t.children_named(group, "groupfilter");
            if inner
                .iter()
                .all(|&g| t.get(g, "function") == Some("member"))
            {
                Some(inner.iter().map(|&g| member(t.get(g, "member"))).collect())
            } else {
                None
            }
        }
        _ => None,
    }
}

// --------------------------------------------------------------------------------------------- sheets

type Instances = IndexMap<Pair, String>;

/// `(datasource, instance name)` -> field name, from the sheet's `<column-instance>` declarations.
fn instances(t: &XmlTree, deps_list: &[usize]) -> Instances {
    let mut out = IndexMap::new();
    for &deps in deps_list {
        let ds_name = t.get_or(deps, "datasource", "");
        for instance in t.children_named(deps, "column-instance") {
            let name = unbracket(t.get(instance, "name"));
            let column = unbracket(t.get(instance, "column"));
            if !name.is_empty() && !column.is_empty() {
                out.insert(key2(ds_name, &name), column);
            }
        }
    }
    out
}

fn field_of_instance(
    model: &Model,
    instances: &Instances,
    ds_name: &str,
    instance: &str,
) -> Option<String> {
    if let Some(field) = instances.get(&key2(ds_name, instance)) {
        return Some(field.clone());
    }
    if model.known(ds_name, instance) {
        return Some(instance.to_string());
    }
    let name = R::instance_field(instance);
    model.known(ds_name, &name).then_some(name)
}

fn derivation(name: &str) -> Option<&'static str> {
    Some(match name {
        "sum" => "SUM",
        "avg" => "AVG",
        "min" => "MIN",
        "max" => "MAX",
        "cnt" => "CNT",
        "ctd" => "CNTD",
        "med" => "MEDIAN",
        "attr" => "ATTR",
        "yr" | "tyr" => "YEAR",
        "qr" | "tqr" => "QUARTER",
        "mn" | "tmn" => "MONTH",
        "wk" | "twk" => "WEEK",
        "dy" | "tdy" => "DAY",
        "agg" => "AGG",
        "stdev" => "STDEV",
        "var" => "VAR",
        _ => return None,
    })
}

/// How a sheet shows an instance: `SUM(Sales)` for `sum:sales:qk`, `Region` for `none:region:nk`.
fn instance_label(model: &Model, ds_name: &str, instance: &str, name: Option<&str>) -> String {
    let Some(name) = name else {
        return instance.to_string();
    };
    let caption = model.caption(ds_name, name);
    let prefix = if instance.contains(':') && instance != name {
        instance.split(':').next()
    } else {
        None
    };
    match prefix.and_then(derivation) {
        Some(function) => format!("{function}({caption})"),
        None => caption,
    }
}

/// Shelf text with `[ds].[instance]` replaced by its label (`SUM(Sales)`, `Region`).
fn resolve_text(model: &Model, text: &str, instances: &Instances) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    for found in R::qualified_refs(text) {
        let (ds_name, instance) = (&found.parts[0], &found.parts[1]);
        if !model.ds_by_name.contains_key(ds_name) {
            continue;
        }
        out.push_str(&text[cursor..found.start]);
        let field = field_of_instance(model, instances, ds_name, instance);
        out.push_str(&instance_label(model, ds_name, instance, field.as_deref()));
        cursor = found.end;
    }
    out.push_str(&text[cursor..]);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn field_list(model: &Model, items: &[Pair]) -> Vec<FieldRef> {
    let mut out: Vec<FieldRef> = items
        .iter()
        .map(|(ds, f)| FieldRef {
            datasource: model.ds_caption_of(ds),
            name: bracket(f),
            caption: model.caption(ds, f),
        })
        .collect();
    out.sort_by(|a, b| {
        (
            a.datasource.to_lowercase(),
            a.caption.to_lowercase(),
            &a.name,
        )
            .cmp(&(
                b.datasource.to_lowercase(),
                b.caption.to_lowercase(),
                &b.name,
            ))
    });
    out
}

fn formats(t: &XmlTree, element: Option<usize>, attr: &str) -> Vec<usize> {
    let Some(element) = element else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for rule in t.descendants_named(element, "style-rule") {
        for fmt in t.children_named(rule, "format") {
            if t.get(fmt, "attr") == Some(attr) {
                out.push(fmt);
            }
        }
    }
    out
}

/// `"East"` (quoted, as Tableau writes a string member) -> `East`; a number stays as written.
pub fn member_name(bucket: Option<&str>) -> String {
    let text = bucket.unwrap_or("").trim();
    if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        return text[1..text.len() - 1].replace("\"\"", "\"");
    }
    text.to_string()
}

/// Palette colors assigned to members of a dimension: `<encoding attr='color'><map to='#hex'><bucket>`.
fn member_colors(
    model: &Model,
    holder: usize,
    instances: &Instances,
    scope_ds: Option<&str>,
) -> Vec<MemberColor> {
    let t = model.tree;
    let mut out = Vec::new();
    for encoding in t.descendants_named(holder, "encoding") {
        if t.get(encoding, "attr") != Some("color") {
            continue;
        }
        let Some(parts) =
            split_ref(t.get(encoding, "field").unwrap_or("")).filter(|p| !p.is_empty())
        else {
            continue;
        };
        let (ds_name, instance) = if parts.len() == 2 {
            (parts[0].clone(), parts[1].clone())
        } else if let Some(scope) = scope_ds {
            (scope.to_string(), parts[0].clone())
        } else {
            continue;
        };
        let field_name =
            field_of_instance(model, instances, &ds_name, &instance).unwrap_or(instance);
        for mapping in t.children_named(encoding, "map") {
            for bucket in t.children_named(mapping, "bucket") {
                let member = member_name(t.text(bucket));
                let color = model
                    .o
                    .member_colors
                    .get(&(ds_name.clone(), field_name.clone(), member.clone()))
                    .cloned()
                    .or_else(|| t.get(mapping, "to").map(str::to_string));
                out.push(MemberColor {
                    datasource: model.ds_caption_of(&ds_name),
                    field: bracket(&field_name),
                    caption: model.caption(&ds_name, &field_name),
                    member,
                    color,
                });
            }
        }
    }
    out
}

fn sheet_view(model: &Model, sheet: usize) -> SheetView {
    let t = model.tree;
    let name = t.get_or(sheet, "name", "").to_string();
    let table = t.child_named(sheet, "table");
    let view = table.and_then(|tb| t.child_named(tb, "view"));
    let deps_list = t.descendants_named(sheet, "datasource-dependencies");
    let instances = instances(t, &deps_list);
    let mut used: Vec<Pair> = Vec::new();
    let add = |used: &mut Vec<Pair>, ds_name: &str, field: Option<String>| {
        if let Some(field) = field {
            let key = key2(ds_name, &field);
            if !field.is_empty() && !field.starts_with(':') && !used.contains(&key) {
                used.push(key);
            }
        }
    };
    for ((ds_name, _), field) in &instances {
        add(&mut used, ds_name, Some(field.clone()));
    }
    let skip: HashSet<usize> = deps_list.iter().flat_map(|&d| t.iter(d)).collect();
    for node in t.iter(sheet) {
        if skip.contains(&node) {
            continue;
        }
        let mut texts: Vec<&str> = t.elements[node]
            .attrs
            .iter()
            .map(|(_, v)| v.as_str())
            .collect();
        if let Some(text) = t.text(node).filter(|s| !s.trim().is_empty()) {
            texts.push(text);
        }
        for text in texts {
            for found in R::qualified_refs(text) {
                let (ds_name, instance) = (&found.parts[0], &found.parts[1]);
                if model.ds_by_name.contains_key(ds_name) {
                    let field = field_of_instance(model, &instances, ds_name, instance);
                    add(&mut used, ds_name, field);
                }
            }
        }
    }
    let closure = model.closure(&used);
    for &deps in &deps_list {
        let ds_name = t.get_or(deps, "datasource", "");
        for column in t.children_named(deps, "column") {
            let field = unbracket(t.get(column, "name"));
            if model.known(ds_name, &field) && !closure.contains(&key2(ds_name, &field)) {
                // a declared dependency the shelves do not explain: still a use
                add(&mut used, ds_name, Some(field));
            }
        }
    }
    let used_set: BTreeSet<Pair> = used.iter().cloned().collect();
    let through: Vec<Pair> = model
        .closure(&used)
        .into_iter()
        .filter(|p| !used_set.contains(p))
        .collect();
    let mut datasources = Vec::new();
    if let Some(view) = view {
        if let Some(holder) = t.child_named(view, "datasources") {
            for ds in t.children_named(holder, "datasource") {
                let ds_name = t.get_or(ds, "name", "");
                datasources.push(model.ds_caption.get(ds_name).cloned().unwrap_or_else(|| {
                    t.get_nonempty(ds, "caption").unwrap_or(ds_name).to_string()
                }));
            }
        }
    }
    let mut filters = Vec::new();
    if let Some(view) = view {
        for filt in t.children_named(view, "filter") {
            let Some(parts) =
                split_ref(t.get(filt, "column").unwrap_or("")).filter(|p| p.len() == 2)
            else {
                continue;
            };
            let (ds_name, instance) = (&parts[0], &parts[1]);
            let found = field_of_instance(model, &instances, ds_name, instance);
            let label = instance_label(model, ds_name, instance, found.as_deref());
            filters.push(filter_view(
                model,
                filt,
                ds_name,
                found.as_deref().unwrap_or(instance),
                &label,
            ));
        }
    }
    let mut shelves = IndexMap::new();
    if let Some(table) = table {
        for shelf in ["rows", "cols"] {
            if let Some(element) = t.child_named(table, shelf) {
                if let Some(text) = t.text(element).filter(|s| !s.trim().is_empty()) {
                    shelves.insert(shelf.to_string(), resolve_text(model, text, &instances));
                }
            }
        }
    }
    let mut marks = Vec::new();
    let mut colors = Vec::new();
    if let Some(panes) = table.and_then(|tb| t.child_named(tb, "panes")) {
        for pane in t.children_named(panes, "pane") {
            if let Some(mark) = t.child_named(pane, "mark") {
                if let Some(class) = t.get_nonempty(mark, "class") {
                    marks.push(class.to_string());
                }
            }
            for fmt in formats(t, Some(pane), "mark-color") {
                colors.push(t.get_or(fmt, "value", "").to_string());
            }
        }
    }
    if let Some(color) = model.o.mark_colors.get(&name) {
        colors = colors.iter().map(|_| color.clone()).collect();
    }
    let mut number_formats = Vec::new();
    for fmt in formats(t, table, "text-format") {
        let Some(parts) = split_ref(t.get(fmt, "field").unwrap_or("")).filter(|p| p.len() == 2)
        else {
            continue;
        };
        let (ds_name, instance) = (&parts[0], &parts[1]);
        let field = field_of_instance(model, &instances, ds_name, instance)
            .unwrap_or_else(|| instance.clone());
        let value = model
            .o
            .sheet_formats
            .get(&(name.clone(), ds_name.clone(), field.clone()))
            .cloned()
            .or_else(|| t.get(fmt, "value").map(str::to_string));
        number_formats.push(FormatView {
            datasource: model.ds_caption_of(ds_name),
            field: bracket(&field),
            caption: model.caption(ds_name, &field),
            format: value,
        });
    }
    SheetView {
        fields: field_list(model, &used),
        through_calculations: field_list(model, &through),
        member_colors: member_colors(model, sheet, &instances, None),
        name,
        datasources,
        filters,
        shelves,
        marks,
        mark_colors: colors,
        formats: number_formats,
    }
}

/// The `relation` elements of a data source's own connection that are tables or custom SQL.
pub fn relations(t: &XmlTree, ds: usize) -> Vec<usize> {
    let Some(connection) = t.child_named(ds, "connection") else {
        return Vec::new();
    };
    t.iter(connection)
        .filter(|&n| {
            t.local(n) == "relation" && matches!(t.get(n, "type"), Some("table") | Some("text"))
        })
        .collect()
}

/// `(name, element)` of each warehouse connection of a data source: named connections of a
/// federated one, else the data source's own connection.
pub fn connections_of(t: &XmlTree, ds: usize) -> Vec<(String, usize)> {
    let Some(connection) = t.child_named(ds, "connection") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in t.descendants_named(connection, "named-connection") {
        if let Some(inner) = t.child_named(item, "connection") {
            out.push((t.get_or(item, "name", "").to_string(), inner));
        }
    }
    if out.is_empty() {
        if let Some(class) = t.get_nonempty(connection, "class") {
            if class != "federated" {
                out.push((String::new(), connection));
            }
        }
    }
    out
}

fn datasource_view(model: &mut Model, ds: usize) -> DatasourceView {
    let t = model.tree;
    let ds_name = t.get_or(ds, "name", "").to_string();
    let mut connections: IndexMap<String, ConnectionView> = IndexMap::new();
    for (conn_name, element) in connections_of(t, ds) {
        let mut info = connection_view(t, element);
        if let Some(changes) = model
            .o
            .connections
            .get(&(ds_name.clone(), conn_name.clone()))
        {
            for (k, v) in changes {
                info.insert(k.clone(), v.clone());
            }
        }
        connections.insert(conn_name, info);
    }
    let default_connection = connections.values().next().cloned().unwrap_or_default();
    let mut relation_views: Vec<RelationView> = Vec::new();
    for relation in relations(t, ds) {
        let rel_name = t.get_or(relation, "name", "").to_string();
        let connection = connections
            .get(t.get_or(relation, "connection", ""))
            .unwrap_or(&default_connection);
        let mut item = if t.get(relation, "type") == Some("table") {
            let (table, complete) = match model.o.tables.get(&key2(&ds_name, &rel_name)) {
                Some(table) => (Some(table.clone()), true),
                None => relation_table(t.get(relation, "table"), connection),
            };
            RelationView {
                name: rel_name.clone(),
                kind: "table".into(),
                table,
                completed_from: (!complete).then(|| "connection".to_string()),
                ..RelationView::default()
            }
        } else {
            let sql = model
                .o
                .sql
                .get(&key2(&ds_name, &rel_name))
                .cloned()
                .unwrap_or_else(|| t.text(relation).unwrap_or("").to_string());
            let (tables, reason) = custom_sql_tables(&sql, connection);
            RelationView {
                name: rel_name.clone(),
                kind: "custom_sql".into(),
                sql: Some(sql),
                tables: Some(tables),
                unparsed: reason,
                ..RelationView::default()
            }
        };
        if let Some(conn) = t.get_nonempty(relation, "connection") {
            item.connection = Some(conn.to_string());
        }
        // Tableau writes the same relation twice (legacy and object-model forms)
        if !relation_views.contains(&item) {
            relation_views.push(item);
        }
    }
    let mut names: Vec<String> = model.fields[&ds_name].keys().cloned().collect();
    names.sort_by(|a, b| {
        (model.caption(&ds_name, a).to_lowercase(), a.clone())
            .cmp(&(model.caption(&ds_name, b).to_lowercase(), b.clone()))
    });
    let mut fields = Vec::new();
    for name in names {
        let entry = model.fields[&ds_name][&name].clone();
        let mut item = FieldView {
            name: bracket(&name),
            caption: model.caption(&ds_name, &name),
            kind: entry.kind.clone(),
            datatype: entry.datatype.clone(),
            role: entry.role.clone(),
            remote: entry.remote.clone(),
            default_format: entry.default_format.clone(),
            hidden: entry.hidden.then_some(true),
            value: entry.value.clone(),
            domain: entry.domain.clone(),
            ..FieldView::default()
        };
        let used = if let Some(formula) = &entry.formula_raw {
            let caption = item.caption.clone();
            let (text, used) = model.formula_text(&ds_name, formula, &caption);
            item.formula = Some(text);
            item.formula_raw = Some(formula.clone());
            used
        } else {
            model.depends(&ds_name, &name)
        };
        if !used.is_empty() {
            item.references = Some(
                used.iter()
                    .map(|(d, f)| FieldRef {
                        datasource: model.ds_caption_of(d),
                        name: bracket(f),
                        caption: model.caption(d, f),
                    })
                    .collect(),
            );
        }
        if let Some(source) = entry.source.as_deref().filter(|s| !s.is_empty()) {
            item.source = Some(model.caption(&ds_name, source));
        }
        fields.push(item);
    }
    let mut filters = Vec::new();
    for filt in t.children_named(ds, "filter") {
        let Some(parts) = split_ref(t.get(filt, "column").unwrap_or("")).filter(|p| !p.is_empty())
        else {
            continue;
        };
        let instance = parts.last().cloned().unwrap_or_default();
        let field = field_of_instance(model, &Instances::new(), &ds_name, &instance)
            .unwrap_or_else(|| instance.clone());
        let label = if model.known(&ds_name, &field) {
            model.caption(&ds_name, &field)
        } else {
            instance.clone()
        };
        filters.push(filter_view(model, filt, &ds_name, &field, &label));
    }
    let connections = connections
        .into_iter()
        .map(|(name, mut info)| {
            if !name.is_empty() {
                info.insert("name".into(), name);
            }
            info
        })
        .collect();
    DatasourceView {
        caption: model.ds_caption_of(&ds_name),
        member_colors: member_colors(model, ds, &Instances::new(), Some(&ds_name)),
        name: ds_name,
        connections,
        relations: relation_views,
        fields,
        filters,
    }
}

fn dashboard_view(model: &Model, dashboard: usize, sheet_names: &HashSet<String>) -> DashboardView {
    let t = model.tree;
    let mut sheets: Vec<String> = Vec::new();
    let mut filter_controls = Vec::new();
    let mut parameter_controls = Vec::new();
    for zone in t.descendants_named(dashboard, "zone") {
        let zone_name = t.get(zone, "name");
        let kind = t
            .get_nonempty(zone, "type-v2")
            .or_else(|| t.get_nonempty(zone, "type"));
        match kind {
            Some("filter") => {
                if let Some(parts) = split_ref(t.get(zone, "param").unwrap_or("")) {
                    if parts.len() == 2 && model.ds_by_name.contains_key(&parts[0]) {
                        let field =
                            field_of_instance(model, &Instances::new(), &parts[0], &parts[1])
                                .unwrap_or_else(|| parts[1].clone());
                        filter_controls.push(FilterControl {
                            sheet: zone_name.map(str::to_string),
                            caption: model.caption(&parts[0], &field),
                        });
                    }
                }
            }
            Some("paramctrl") => {
                if let Some(parts) = split_ref(t.get(zone, "param").unwrap_or("")) {
                    if parts.len() == 2 && parts[0] == PARAMETERS {
                        parameter_controls.push(model.caption(PARAMETERS, &parts[1]));
                    }
                }
            }
            _ => {
                if let Some(zone_name) = zone_name {
                    if sheet_names.contains(zone_name) && !sheets.iter().any(|s| s == zone_name) {
                        sheets.push(zone_name.to_string());
                    }
                }
            }
        }
    }
    DashboardView {
        name: t.get_or(dashboard, "name", "").to_string(),
        kind: if t.get(dashboard, "type") == Some("storyboard") {
            "story".into()
        } else {
            "dashboard".into()
        },
        sheets,
        filter_controls,
        parameter_controls,
    }
}

/// The structured view of a Tableau workbook's XML tree (see the module documentation).
pub fn build_view(tree: &XmlTree, overrides: &Overrides, file_name: Option<&str>) -> WorkbookView {
    let mut model = Model::new(tree, overrides);
    let all = model.datasources.clone();
    let mut datasources = Vec::new();
    for ds in all {
        if tree.get(ds, "name") != Some(PARAMETERS) {
            datasources.push(datasource_view(&mut model, ds));
        }
    }
    let mut parameters = Vec::new();
    if model.ds_by_name.contains_key(PARAMETERS) {
        let mut names: Vec<String> = model.fields[PARAMETERS].keys().cloned().collect();
        names.sort_by_key(|n| model.caption(PARAMETERS, n).to_lowercase());
        for name in names {
            let entry = &model.fields[PARAMETERS][&name];
            parameters.push(ParameterView {
                name: bracket(&name),
                caption: model.caption(PARAMETERS, &name),
                datatype: entry.datatype.clone(),
                value: entry.value.clone(),
                domain: entry.domain.clone(),
            });
        }
    }
    let worksheets: Vec<SheetView> = model
        .worksheets()
        .into_iter()
        .map(|sheet| sheet_view(&model, sheet))
        .collect();
    let names: HashSet<String> = worksheets.iter().map(|s| s.name.clone()).collect();
    let dashboards = model
        .dashboards()
        .into_iter()
        .map(|d| dashboard_view(&model, d, &names))
        .collect();
    for ds in &datasources {
        // two fields one name: a formula reading that name is ambiguous
        let mut seen: IndexMap<String, String> = IndexMap::new();
        for item in &ds.fields {
            let key = item.caption.to_lowercase();
            if let Some(previous) = seen.get(&key) {
                if previous != &item.name {
                    model.problems.push(format!(
                        "data source {} has two fields named {}: {} and {}",
                        py_repr(&ds.caption),
                        py_repr(&item.caption),
                        previous,
                        item.name
                    ));
                }
            }
            seen.entry(key).or_insert_with(|| item.name.clone());
        }
    }
    let problems: BTreeSet<String> = model.problems.iter().cloned().collect();
    WorkbookView {
        format: "tableau".into(),
        file: file_name.filter(|f| !f.is_empty()).map(str::to_string),
        version: tree.get_nonempty(0, "version").map(str::to_string),
        datasources,
        parameters,
        worksheets,
        dashboards,
        problems: problems.into_iter().collect(),
        package: None,
    }
}
