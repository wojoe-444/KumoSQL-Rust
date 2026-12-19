//! BI calculated fields as metric definitions.
//!
//! A Tableau workbook's calculated field (`SUM([refund_amount]) / SUM([gross_amount])`, captioned
//! "Refund Rate") is a metric like a warehouse model's `refund_rate` column, and the two can
//! disagree. This module reads the calculated fields of workbooks the asset scanner already
//! reads and writes each as a [`MetricDefinition`] with the same normal forms the warehouse
//! definitions use, so `cluster_metrics` and `diff_metrics` compare them unchanged.
//!
//! How a field becomes a definition:
//!
//! 1. The formula is read ([`formula`]) and written as the BigQuery `SELECT` expression with the
//!    same meaning (`COUNTD(x)` as `COUNT(DISTINCT x)`, `IIF(c, x, 0)` as `IF(c, x, 0)`, `ZN(x)`
//!    as `COALESCE(x, 0)`, `/` as `SAFE_DIVIDE`, because Tableau's `/` returns `NULL` for a zero
//!    denominator). Calculated fields the formula references are inlined.
//! 2. Each referenced field is resolved through the data source's mapping to a warehouse column
//!    (`col:<project>.<dataset>.<table>.<column>`, the meaning string warehouse definitions use).
//!    When the table is a model of the pipeline, the pipeline's own definition of the column is
//!    followed (a pass-through reads as its origin; an aggregate column stays a reference to the
//!    model column, with an `unresolved` entry that the re-aggregation was not composed).
//! 3. The expression goes into a temporary model of the pipeline and `metric_definition` derives
//!    the definition: aggregate, measure, condition, ratio, scale, null handling. The temporary
//!    models are removed before the function returns.
//! 4. The data source's filters become the row scope (origin `data_source_filter`).
//!
//! Anything that cannot be read (a level-of-detail expression, a table calculation, a
//! parameter, an unknown function, a blended field) is still emitted, with an `unresolved` entry
//! and a reason, and listed in [`BiMetrics::unparsed`].
//!
//! Everything is read from files. Nothing here connects to a service, and the SQL written for
//! the temporary models is never executed.

mod formula;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::Serialize;

use kumosql_analysis::metrics::{
    metric_definition, AggregateFunction, Measure, MetricCandidateInput, MetricDefinition,
    MetricDefinitionOptions, MetricGrain, MetricId, PredicateOrigin, SourceLocation, Unresolved,
};
use kumosql_pipeline::{Model, ModelKind, Pipeline, Target};

use crate::bi_workbook::refs::{instance_field, split_ref};
use crate::bi_workbook::tableau::USER_NS;
use crate::bi_workbook::{
    decode_xml, read_workbook, DatasourceView, FieldView, RelationView, Workbook, WorkbookView,
    SUFFIXES,
};
use formula::{looks_aggregated, parse, render, FieldSql, Notes};

/// The most bytes read from one workbook file.
pub const MAX_ASSET_BYTES: u64 = 256 * 1024 * 1024;

/// The reason an aggregate's grain is not known: a field is computed at the level of detail of
/// each view that uses it, which the workbook field does not state.
pub const VIZ_GRAIN: &str = "viz_level_of_detail";

/// A workbook file read from disk.
#[derive(Debug, Clone)]
pub struct BiAssetInput {
    /// The path the asset is reported by: project-relative when it is inside the project folder.
    pub path: String,
    pub bytes: Vec<u8>,
}

/// The workbook files (`.twb`, `.twbx`) under each root (a file or a folder), sorted by path.
/// Symbolic links are not followed. `base` makes labels project-relative.
pub fn read_bi_assets(roots: &[PathBuf], base: &Path) -> Result<Vec<BiAssetInput>, String> {
    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for root in roots {
        if root.is_file() {
            let label = crate::fsutil::relative_to(root, base).unwrap_or_else(|| {
                root.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            files.entry(label).or_insert_with(|| root.clone());
        } else if root.is_dir() {
            let mut found = Vec::new();
            walk(root, &mut found)?;
            for file in found {
                let label = crate::fsutil::relative_to(&file, base).unwrap_or_else(|| {
                    let inside = crate::fsutil::relative_to(&file, root).unwrap_or_default();
                    match root.file_name() {
                        Some(name) => format!("{}/{inside}", name.to_string_lossy()),
                        None => inside,
                    }
                });
                files.entry(label).or_insert(file);
            }
        } else {
            let name = root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            return Err(format!("{name} is not a file or a folder"));
        }
    }
    let mut out = Vec::new();
    for (path, file) in files {
        let lower = path.to_lowercase();
        if !SUFFIXES.iter().any(|s| lower.ends_with(s)) {
            return Err(format!("{path} is not a Tableau workbook (.twb or .twbx)"));
        }
        let size = std::fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        if size > MAX_ASSET_BYTES {
            return Err(format!("{path} is larger than {MAX_ASSET_BYTES} bytes"));
        }
        let bytes = std::fs::read(&file).map_err(|e| format!("{path} could not be read: {e}"))?;
        out.push(BiAssetInput { path, bytes });
    }
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("{} could not be read: {e}", dir.display()))?
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            walk(&path, out)?;
        } else if kind.is_file() {
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if SUFFIXES.iter().any(|s| name.ends_with(s)) {
                out.push(path);
            }
        }
    }
    Ok(())
}

/// What was read of one workbook file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BiAssetSummary {
    pub path: String,
    pub data_sources: usize,
    /// Calculated fields found.
    pub calculated_fields: usize,
    /// Calculated fields left out because they are dimensions that could not be read and do not
    /// look like metrics (a `YEAR([date])`). Row-level fields that were read are in `fields`.
    pub not_metrics: usize,
    /// Why the file could not be read, when it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// A calculated field read as a metric.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BiField {
    pub id: MetricId,
    /// The caption people see.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The workbook's data source (its caption).
    pub data_source: String,
    /// The formula with field names as captions, as the asset scanner prints it.
    pub formula: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// The sheets that use the field (directly or through another calculation).
    pub sheets: Vec<String>,
    /// The dashboards that show one of those sheets.
    pub dashboards: Vec<String>,
    /// The formula was read completely. False: see `unparsed` and the definition's `unresolved`.
    pub parsed: bool,
    /// What reads the field: the sheets and dashboards that use it, and the workbook.
    pub consumers: Vec<String>,
    pub definition: MetricDefinition,
}

impl BiField {
    /// Whether the field is compared as a metric: an aggregate or a ratio, or a formula that
    /// could not be read (it may be one).
    pub fn is_metric(&self) -> bool {
        !self.parsed || self.definition.aggregate.is_some() || self.definition.ratio.is_some()
    }
}

/// A calculated field that could not be read completely. Never dropped silently.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnparsedField {
    pub asset: String,
    pub data_source: String,
    /// The internal name (`Calculation_123`).
    pub field: String,
    pub name: String,
    pub formula: String,
    /// `level_of_detail_expression`, `table_calculation: RUNNING_SUM`, `parameter_reference`,
    /// `unknown_function: NAME`, `cross_data_source_reference`, `syntax_error: ...`, ...
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// A workbook that reads a column of a model of the pipeline.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ColumnReader {
    /// The model key.
    pub model: String,
    /// Lower case.
    pub column: String,
    pub asset: String,
}

/// Everything read from the workbooks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BiMetrics {
    pub assets: Vec<BiAssetSummary>,
    /// Sorted by id.
    pub fields: Vec<BiField>,
    pub unparsed: Vec<UnparsedField>,
    /// The workbooks that read each column of a pipeline model through a data source.
    pub column_readers: Vec<ColumnReader>,
}

impl BiMetrics {
    /// The fields as inputs of `cluster_metrics`: the metrics among them.
    pub fn candidate_inputs(&self) -> Vec<MetricCandidateInput> {
        self.fields
            .iter()
            .filter(|f| f.is_metric())
            .map(|f| MetricCandidateInput {
                id: f.id.clone(),
                name: f.name.clone(),
                description: f.description.clone(),
                definition: f.definition.clone(),
                consumers: f.consumers.clone(),
            })
            .collect()
    }

    /// `(model key, lower-case column)` to the workbooks reading it.
    pub fn readers_by_column(&self) -> BTreeMap<(String, String), BTreeSet<String>> {
        let mut map: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        for r in &self.column_readers {
            map.entry((r.model.clone(), r.column.clone()))
                .or_default()
                .insert(r.asset.clone());
        }
        map
    }
}

// ----------------------------------------------------------------------------- reading a workbook

/// Tables of the pipeline by lower-case key.
struct Known {
    /// Models and declared sources: lower-case key to the key as spelled.
    tables: BTreeMap<String, (String, bool)>,
    /// Lower-case keys with a declared column list.
    schema: BTreeSet<String>,
}

impl Known {
    fn new(pipeline: &Pipeline) -> Self {
        let mut tables = BTreeMap::new();
        for key in pipeline.sources.keys() {
            tables.insert(key.to_lowercase(), (key.clone(), false));
        }
        for key in pipeline.models.keys() {
            tables.insert(key.to_lowercase(), (key.clone(), true));
        }
        Known {
            tables,
            schema: pipeline
                .source_schema
                .keys()
                .map(|k| k.to_lowercase())
                .collect(),
        }
    }
}

fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

fn column_type(datatype: Option<&str>) -> &'static str {
    match datatype {
        Some("integer") => "INT64",
        Some("real") => "FLOAT64",
        Some("boolean") => "BOOL",
        Some("date") => "DATE",
        Some("datetime") => "TIMESTAMP",
        _ => "STRING",
    }
}

/// A member of a data-source filter as a SQL literal.
fn member_literal(text: &str) -> Result<String, String> {
    let t = text.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        let inner = t[1..t.len() - 1].replace("\"\"", "\"");
        return Ok(format!(
            "'{}'",
            inner.replace('\\', "\\\\").replace('\'', "\\'")
        ));
    }
    if t.parse::<f64>().is_ok() {
        return Ok(t.to_string());
    }
    match t {
        "true" | "false" => Ok(t.to_uppercase()),
        _ => Err("unsupported_member".into()),
    }
}

/// A data-source filter read from the XML: an inclusive list of members of one field.
struct DsFilter {
    field: String,
    members: Result<Vec<String>, String>,
}

fn datasource_filters(wb: &Workbook, ds_name: &str) -> Vec<DsFilter> {
    let t = &wb.tree;
    let Some(ds) = t.descendants_named(0, "datasource").into_iter().find(|&i| {
        t.get(i, "name") == Some(ds_name)
            && t.parent(i)
                .is_some_and(|p| t.local(p) == "datasources" && t.parent(p) == Some(0))
    }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for filter in t.children_named(ds, "filter") {
        let Some(parts) = split_ref(t.get(filter, "column").unwrap_or("")) else {
            continue;
        };
        let field = instance_field(parts.last().map(String::as_str).unwrap_or(""));
        let class = t.get_or(filter, "class", "");
        let members = if class != "categorical" {
            Err(format!("unsupported_filter_class: {class}"))
        } else if let Some(group) = t.child_named(filter, "groupfilter") {
            let exclusive = t.get(group, &format!("{USER_NS}ui-enumeration")) == Some("exclusive");
            let items: Vec<usize> = match t.get(group, "function") {
                Some("member") => vec![group],
                Some("union") => t.children_named(group, "groupfilter"),
                other => {
                    out.push(DsFilter {
                        field,
                        members: Err(format!(
                            "unsupported_filter_shape: {}",
                            other.unwrap_or("none")
                        )),
                    });
                    continue;
                }
            };
            if exclusive {
                Err("unsupported_filter_shape: exclusive_members".into())
            } else if items
                .iter()
                .any(|&g| t.get(g, "function") != Some("member"))
            {
                Err("unsupported_filter_shape: nested_groups".into())
            } else {
                items
                    .iter()
                    .map(|&g| member_literal(t.get(g, "member").unwrap_or("")))
                    .collect()
            }
        } else {
            Err("unsupported_filter_shape: no_members".into())
        };
        out.push(DsFilter { field, members });
    }
    out
}

fn field_descriptions(wb: &Workbook) -> BTreeMap<(String, String), String> {
    let t = &wb.tree;
    let mut out = BTreeMap::new();
    for column in t.descendants_named(0, "column") {
        let Some(parent) = t.parent(column) else {
            continue;
        };
        if t.local(parent) != "datasource" {
            continue;
        }
        let Some(desc) = t.child_named(column, "desc") else {
            continue;
        };
        let text: String = t
            .descendants_named(desc, "run")
            .into_iter()
            .filter_map(|r| t.text(r))
            .collect::<String>();
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            out.insert(
                (
                    t.get_or(parent, "name", "").to_string(),
                    t.get_or(column, "name", "").to_string(),
                ),
                text,
            );
        }
    }
    out
}

/// The 1-based line of the first `name='<internal name>'` in the workbook text.
fn line_of(text: &str, internal: &str) -> Option<u32> {
    for quote in ['\'', '"'] {
        let needle = format!("name={quote}[{}]{quote}", internal.replace('\'', "&apos;"));
        if let Some(at) = text.find(&needle) {
            let line = text[..at].bytes().filter(|&b| b == b'\n').count() + 1;
            return u32::try_from(line).ok();
        }
    }
    None
}

/// A table a field reads, with the alias it has in the temporary `SELECT`.
#[derive(Debug, Clone)]
struct TableUse {
    relation: String,
    alias: String,
    /// The key the table is written as in SQL.
    key: String,
}

/// Reads field references of one data source into SQL.
struct Translator<'a> {
    ds: &'a DatasourceView,
    fields: &'a BTreeMap<String, &'a FieldView>,
    known: &'a Known,
    asset: &'a str,
    tables: Vec<TableUse>,
    /// `(table key, column)` to its Tableau data type, for tables the pipeline does not describe.
    columns: BTreeMap<(String, String), String>,
    notes: Notes,
    stack: Vec<String>,
    /// Physical `(table key, column)` the fields read, for the sources of a field that failed.
    reads: BTreeSet<(String, String)>,
    pipeline: &'a Pipeline,
    options: &'a MetricDefinitionOptions,
    /// Whether a model column is an aggregate or a ratio, by `(model key, column)`.
    aggregated: &'a RefCell<BTreeMap<(String, String), bool>>,
    /// The aggregate model columns the fields read.
    agg_reads: BTreeSet<(String, String)>,
    /// The table a model's aggregate column is read through, to the model's key.
    rewrites: BTreeMap<String, String>,
}

impl Translator<'_> {
    /// Whether the column of a model is itself an aggregate or a ratio.
    fn is_aggregate_column(&self, model: &str, column: &str) -> bool {
        let key = (model.to_string(), column.to_lowercase());
        if let Some(found) = self.aggregated.borrow().get(&key) {
            return *found;
        }
        let d = metric_definition(self.pipeline, model, column, self.options);
        let found = d.aggregate.is_some() || d.ratio.is_some();
        self.aggregated.borrow_mut().insert(key, found);
        found
    }

    fn relation_of(&self, remote: &str) -> Option<(&RelationView, String)> {
        let mut best: Option<(&RelationView, String)> = None;
        for relation in &self.ds.relations {
            let prefix = format!("{}.", relation.name);
            if let Some(column) = remote.strip_prefix(&prefix) {
                if best
                    .as_ref()
                    .is_none_or(|(b, _)| b.name.len() < relation.name.len())
                {
                    best = Some((relation, column.to_string()));
                }
            }
        }
        best
    }

    /// `alias.column` of a physical field.
    fn physical(&mut self, field: &FieldView) -> Result<String, String> {
        let (relation, column) = match field.remote.as_deref() {
            Some(remote) => match self.relation_of(remote) {
                Some((r, c)) => (r.clone(), c),
                None => {
                    // A column of a data source with one relation, named without it.
                    if self.ds.relations.len() == 1 {
                        (self.ds.relations[0].clone(), remote.to_string())
                    } else {
                        return Err(format!("field_without_relation: {}", field.name));
                    }
                }
            },
            None => {
                if self.ds.relations.len() == 1 {
                    self.notes.unresolved.insert((
                        "column".into(),
                        format!(
                            "the data source does not map `{}` to a column; the column of the same name is assumed",
                            field.name
                        ),
                    ));
                    (
                        self.ds.relations[0].clone(),
                        field
                            .name
                            .trim_start_matches('[')
                            .trim_end_matches(']')
                            .to_string(),
                    )
                } else {
                    return Err(format!("field_without_data_source_column: {}", field.name));
                }
            }
        };
        if column.contains('`') {
            return Err("unsupported_column_name".into());
        }
        let key = if relation.kind == "table" {
            let Some(table) = relation.table.as_deref() else {
                return Err(format!("relation_without_table: {}", relation.name));
            };
            if table.split('.').count() != 3 || table.split('.').any(str::is_empty) {
                return Err(format!("table_not_fully_named: {table}"));
            }
            let spelled = self
                .known
                .tables
                .get(&table.to_lowercase())
                .map(|(s, _)| s.clone())
                .unwrap_or_else(|| table.to_string());
            spelled
        } else {
            self.notes.unresolved.insert((
                "column".into(),
                format!(
                    "`{column}` is a column of the custom SQL relation `{}`, which is not resolved to a warehouse column",
                    relation.name
                ),
            ));
            format!(
                "bi_custom_sql.{}.{}",
                slug(&format!("{}_{}", self.asset, self.ds.caption)),
                slug(&relation.name)
            )
        };
        // A model's aggregate column is read as a column of its own table: the field aggregates it
        // again, which is not composed with the model's definition.
        let model_aggregate = relation.kind == "table"
            && matches!(self.known.tables.get(&key.to_lowercase()), Some((_, true)))
            && self.is_aggregate_column(&key, &column);
        let sql_key = if model_aggregate {
            let mut hash = <sha2::Sha256 as sha2::Digest>::new();
            sha2::Digest::update(&mut hash, key.to_lowercase().as_bytes());
            let digest = hex::encode(sha2::Digest::finalize(hash));
            let pseudo = format!("bi_model_column.m{}.{}", &digest[..12], slug(&key));
            self.rewrites.insert(pseudo.clone(), key.clone());
            self.agg_reads.insert((key.clone(), column.clone()));
            pseudo
        } else {
            key.clone()
        };
        let alias = match self
            .tables
            .iter()
            .find(|t| t.relation == relation.name && t.key == sql_key)
        {
            Some(t) => t.alias.clone(),
            None => {
                let alias = format!("r{}", self.tables.len());
                self.tables.push(TableUse {
                    relation: relation.name.clone(),
                    alias: alias.clone(),
                    key: sql_key.clone(),
                });
                alias
            }
        };
        self.columns
            .entry((sql_key, column.clone()))
            .or_insert_with(|| column_type(field.datatype.as_deref()).to_string());
        self.reads.insert((key, column.clone()));
        Ok(format!("{alias}.`{column}`"))
    }
}

impl FieldSql for Translator<'_> {
    fn field(&mut self, parts: &[String]) -> Result<String, String> {
        if parts.len() == 2 && parts[0] != self.ds.name && parts[0] != self.ds.caption {
            return Err("cross_data_source_reference".into());
        }
        let name = parts.last().map(String::as_str).unwrap_or("");
        let bracket = crate::bi_workbook::refs::bracket(name);
        let field = match self.fields.get(&bracket) {
            Some(f) => *f,
            None => {
                let by_caption: Vec<&&FieldView> =
                    self.fields.values().filter(|f| f.caption == name).collect();
                match by_caption.as_slice() {
                    [one] => **one,
                    _ => return Err(format!("reference_to_unknown_field: [{name}]")),
                }
            }
        };
        match field.kind.as_str() {
            "calculated" => {
                if self.stack.contains(&field.name) {
                    return Err("calculated_field_cycle".into());
                }
                let Some(raw) = field.formula_raw.as_deref() else {
                    return Err(format!("calculated_field_without_formula: {}", field.name));
                };
                let ex = parse(raw)?;
                self.stack.push(field.name.clone());
                let mut inner_notes = Notes::default();
                let inner = render(&ex, self, &mut inner_notes, false);
                self.notes.unresolved.extend(inner_notes.unresolved);
                self.stack.pop();
                Ok(format!("({})", inner?))
            }
            "column" => self.physical(field),
            "parameter" => Err("parameter_reference".into()),
            other => Err(format!("unsupported_field_kind: {other}")),
        }
    }
}

/// A field to be derived: the SQL of its temporary model, or why it has none.
enum Prepared {
    Sql {
        key: String,
        sql: String,
        notes: Notes,
        tables: Vec<TableUse>,
        filter_notes: Vec<(String, String)>,
        agg_reads: BTreeSet<(String, String)>,
        rewrites: BTreeMap<String, String>,
    },
    Failed {
        reason: String,
        reads: BTreeSet<(String, String)>,
    },
}

struct Work {
    id: MetricId,
    model: String,
    caption: String,
    description: Option<String>,
    data_source: String,
    field_name: String,
    formula_as_captions: String,
    formula_raw: String,
    line: Option<u32>,
    sheets: Vec<String>,
    dashboards: Vec<String>,
    asset: String,
    prepared: Prepared,
}

fn asset_consumers(asset: &str, sheets: &[String], dashboards: &[String]) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for s in sheets {
        out.insert(format!("{asset}#sheet:{s}"));
    }
    for d in dashboards {
        out.insert(format!("{asset}#dashboard:{d}"));
    }
    if !sheets.is_empty() {
        out.insert(asset.to_string());
    }
    out.into_iter().collect()
}

/// Read every workbook and derive the definition of each calculated field.
///
/// The pipeline is borrowed mutably only to hold the temporary models the definitions are derived
/// from (and the column lists of tables it does not describe); both are removed before the
/// function returns and the pipeline's analysis is reset.
pub fn bi_metrics(
    pipeline: &mut Pipeline,
    assets: &[BiAssetInput],
    options: &MetricDefinitionOptions,
) -> BiMetrics {
    let known = Known::new(pipeline);
    let mut summaries = Vec::new();
    let mut work: Vec<Work> = Vec::new();
    let mut needs: BTreeMap<String, IndexMap<String, String>> = BTreeMap::new();
    let mut readers: BTreeSet<ColumnReader> = BTreeSet::new();
    let mut counter = 0usize;
    let aggregated: RefCell<BTreeMap<(String, String), bool>> = RefCell::new(BTreeMap::new());

    for asset in assets {
        let wb = match read_workbook(&asset.bytes, &asset.path) {
            Ok(wb) => wb,
            Err(e) => {
                summaries.push(BiAssetSummary {
                    path: asset.path.clone(),
                    data_sources: 0,
                    calculated_fields: 0,
                    not_metrics: 0,
                    problem: Some(e.0),
                });
                continue;
            }
        };
        let view = wb.view();
        let text = decode_xml(&wb.xml, &asset.path).unwrap_or_default();
        let mut summary = BiAssetSummary {
            path: asset.path.clone(),
            data_sources: view.datasources.len(),
            calculated_fields: 0,
            not_metrics: 0,
            problem: None,
        };
        let descriptions = field_descriptions(&wb);
        let (sheets_of, dashboards_of) = usage(&view);
        let mut captions: BTreeMap<&str, usize> = BTreeMap::new();
        for ds in &view.datasources {
            *captions.entry(ds.caption.as_str()).or_default() += 1;
        }
        for ds in &view.datasources {
            let fields: BTreeMap<String, &FieldView> =
                ds.fields.iter().map(|f| (f.name.clone(), f)).collect();
            let filters = datasource_filters(&wb, &ds.name);
            let container = if captions.get(ds.caption.as_str()).copied().unwrap_or(0) > 1 {
                format!("{} ({})", ds.caption, ds.name)
            } else {
                ds.caption.clone()
            };
            // Which warehouse columns the data source reads.
            for f in ds.fields.iter().filter(|f| f.kind == "column") {
                let Some(remote) = f.remote.as_deref() else {
                    continue;
                };
                for relation in ds.relations.iter().filter(|r| r.kind == "table") {
                    let Some(column) = remote.strip_prefix(&format!("{}.", relation.name)) else {
                        continue;
                    };
                    let Some(table) = relation.table.as_deref() else {
                        continue;
                    };
                    if let Some((spelled, true)) = known.tables.get(&table.to_lowercase()) {
                        readers.insert(ColumnReader {
                            model: spelled.clone(),
                            column: column.to_lowercase(),
                            asset: asset.path.clone(),
                        });
                    }
                }
            }
            for field in ds.fields.iter().filter(|f| f.kind == "calculated") {
                summary.calculated_fields += 1;
                let Some(raw) = field.formula_raw.clone() else {
                    continue;
                };
                let internal = field
                    .name
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .to_string();
                let sheets = sheets_of
                    .get(&(ds.caption.clone(), field.name.clone()))
                    .cloned()
                    .unwrap_or_default();
                let mut dashboards: BTreeSet<String> = BTreeSet::new();
                for s in &sheets {
                    if let Some(d) = dashboards_of.get(s) {
                        dashboards.extend(d.iter().cloned());
                    }
                }
                let dashboards: Vec<String> = dashboards.into_iter().collect();
                counter += 1;
                let key = format!("kumosql_bi.fields.f{counter}");
                let mut translator = Translator {
                    ds,
                    fields: &fields,
                    known: &known,
                    asset: &asset.path,
                    tables: Vec::new(),
                    columns: BTreeMap::new(),
                    notes: Notes::default(),
                    stack: vec![field.name.clone()],
                    reads: BTreeSet::new(),
                    pipeline: &*pipeline,
                    options,
                    aggregated: &aggregated,
                    agg_reads: BTreeSet::new(),
                    rewrites: BTreeMap::new(),
                };
                let outcome = parse(&raw).and_then(|ex| {
                    let mut notes = Notes::default();
                    let expr = render(&ex, &mut translator, &mut notes, true)?;
                    Ok((expr, notes))
                });
                let formula_captions = field.formula.clone().unwrap_or_else(|| raw.clone());
                let prepared = match outcome {
                    Err(reason) => {
                        if !looks_aggregated(&raw) && field.role.as_deref() != Some("measure") {
                            summary.not_metrics += 1;
                            continue;
                        }
                        Prepared::Failed {
                            reason,
                            reads: translator.reads.clone(),
                        }
                    }
                    Ok((expr, mut notes)) => {
                        notes.unresolved.extend(translator.notes.unresolved.clone());
                        let mut wheres = Vec::new();
                        let mut filter_notes = Vec::new();
                        for filter in &filters {
                            let rendered = match &filter.members {
                                Err(reason) => Err(reason.clone()),
                                Ok(members) => {
                                    let target = fields
                                        .get(&crate::bi_workbook::refs::bracket(&filter.field))
                                        .copied();
                                    match target {
                                        Some(f) if f.kind == "column" => translator
                                            .physical(f)
                                            .map(|c| match members.as_slice() {
                                                [one] => format!("{c} = {one}"),
                                                many => format!("{c} IN ({})", many.join(", ")),
                                            }),
                                        _ => Err("filter_on_a_field_that_is_not_a_column".into()),
                                    }
                                }
                            };
                            match rendered {
                                Ok(w) => wheres.push(w),
                                Err(reason) => filter_notes.push((
                                    "row_scope".to_string(),
                                    format!(
                                        "the data source filter on [{}] was not read ({reason})",
                                        filter.field
                                    ),
                                )),
                            }
                        }
                        let from = translator
                            .tables
                            .iter()
                            .map(|t| format!("`{}` AS {}", t.key, t.alias))
                            .collect::<Vec<_>>()
                            .join(" CROSS JOIN ");
                        let mut sql = format!("SELECT {expr} AS metric");
                        if !from.is_empty() {
                            sql.push_str(&format!(" FROM {from}"));
                        }
                        if !wheres.is_empty() {
                            sql.push_str(&format!(" WHERE {}", wheres.join(" AND ")));
                        }
                        for ((table, column), ty) in &translator.columns {
                            needs
                                .entry(table.clone())
                                .or_default()
                                .entry(column.clone())
                                .or_insert_with(|| ty.clone());
                        }
                        // The text is only ever read, never run; it must still be one
                        // read-only query.
                        if kumosql_sql::validate_readonly_query(&sql).is_err() {
                            Prepared::Failed {
                                reason: "generated_sql_is_not_a_read_only_query".into(),
                                reads: translator.reads.clone(),
                            }
                        } else {
                            Prepared::Sql {
                                key,
                                sql,
                                notes,
                                tables: translator.tables.clone(),
                                filter_notes,
                                agg_reads: translator.agg_reads.clone(),
                                rewrites: translator.rewrites.clone(),
                            }
                        }
                    }
                };
                let id = MetricId::External {
                    asset: asset.path.clone(),
                    container: container.clone(),
                    field: internal.clone(),
                };
                let caption = field.caption.clone();
                let description = descriptions
                    .get(&(ds.name.clone(), internal.clone()))
                    .cloned()
                    .or_else(|| {
                        descriptions
                            .get(&(ds.name.clone(), field.name.clone()))
                            .cloned()
                    });
                work.push(Work {
                    model: format!("{}/{}", asset.path, container),
                    id,
                    caption,
                    description,
                    data_source: ds.caption.clone(),
                    field_name: internal.clone(),
                    formula_as_captions: formula_captions,
                    formula_raw: raw,
                    line: line_of(&text, &internal),
                    sheets,
                    dashboards,
                    asset: asset.path.clone(),
                    prepared,
                });
            }
        }
        summaries.push(summary);
    }

    // The temporary models, and the column lists of the tables the pipeline does not describe.
    let mut added_models = Vec::new();
    let mut added_sources = Vec::new();
    let mut added_schema = Vec::new();
    for (table, columns) in &needs {
        let lower = table.to_lowercase();
        if matches!(known.tables.get(&lower), Some((_, true))) || known.schema.contains(&lower) {
            continue;
        }
        let parts: Vec<&str> = table.split('.').collect();
        if parts.len() == 3 && !pipeline.sources.contains_key(table) {
            pipeline
                .sources
                .insert(table.clone(), Target::new(parts[0], parts[1], parts[2]));
            added_sources.push(table.clone());
        }
        pipeline
            .source_schema
            .insert(table.clone(), columns.clone());
        added_schema.push(table.clone());
    }
    for w in &work {
        if let Prepared::Sql { key, sql, .. } = &w.prepared {
            let parts: Vec<&str> = key.split('.').collect();
            pipeline.models.insert(
                key.clone(),
                Model::new(
                    Target::new(parts[0], parts[1], parts[2]),
                    ModelKind::View,
                    sql.clone(),
                ),
            );
            added_models.push(key.clone());
        }
    }
    pipeline.invalidate();
    let derived: Vec<Option<MetricDefinition>> = work
        .iter()
        .map(|w| match &w.prepared {
            Prepared::Sql { key, .. } => Some(metric_definition(pipeline, key, "metric", options)),
            Prepared::Failed { .. } => None,
        })
        .collect();
    for key in added_models {
        pipeline.models.remove(&key);
    }
    for key in added_sources {
        pipeline.sources.remove(&key);
    }
    for key in added_schema {
        pipeline.source_schema.remove(&key);
    }
    pipeline.invalidate();

    let mut fields = Vec::new();
    let mut unparsed = Vec::new();
    for (w, def) in work.into_iter().zip(derived) {
        let location = Some(SourceLocation {
            file: w.asset.clone(),
            line: w.line.unwrap_or(1),
        });
        let mut parsed = true;
        let definition = match (&w.prepared, def) {
            (
                Prepared::Sql {
                    key,
                    notes,
                    tables,
                    filter_notes,
                    agg_reads,
                    rewrites,
                    ..
                },
                Some(mut def),
            ) => {
                finish(
                    &mut def,
                    key,
                    rewrites,
                    &w.model,
                    &w.caption,
                    location.clone(),
                );
                if notes.median {
                    if let Some(a) = def.aggregate.as_mut() {
                        a.function = AggregateFunction::Other("MEDIAN".into());
                    }
                }
                for (part, reason) in notes.unresolved.iter().chain(filter_notes.iter()) {
                    def.unresolved.push(Unresolved {
                        part: part.clone(),
                        reason: reason.clone(),
                    });
                }
                for (table, column) in agg_reads {
                    def.unresolved.push(Unresolved {
                        part: "column".into(),
                        reason: format!(
                            "`{column}` is an aggregate column of the model `{table}`; the field aggregates it again and the re-aggregation was not composed with the model's definition"
                        ),
                    });
                }
                let relations: BTreeSet<&str> =
                    tables.iter().map(|t| t.relation.as_str()).collect();
                if relations.len() > 1 {
                    def.unresolved.push(Unresolved {
                        part: "fanout".into(),
                        reason: format!(
                            "the field reads {} relations of the data source ({}); row repetition by their join is not evaluated",
                            relations.len(),
                            relations.iter().copied().collect::<Vec<_>>().join(", ")
                        ),
                    });
                }
                def.unresolved.sort();
                def.unresolved.dedup();
                def
            }
            (prepared, _) => {
                let reason = match prepared {
                    Prepared::Failed { reason, .. } => reason.clone(),
                    _ => "no_definition".to_string(),
                };
                parsed = false;
                let mut def = MetricDefinition::new(&w.model, &w.caption);
                def.location = location.clone();
                def.grain = MetricGrain::Unknown(VIZ_GRAIN.into());
                let mut sources: Vec<String> = match prepared {
                    Prepared::Failed { reads, .. } => {
                        reads.iter().map(|(t, c)| format!("col:{t}.{c}")).collect()
                    }
                    _ => Vec::new(),
                };
                sources.sort();
                sources.dedup();
                def.measure = Some(Measure {
                    expression: format!("opaque:{}", w.formula_raw.trim()),
                    sources,
                    location: None,
                });
                def.unresolved.push(Unresolved {
                    part: "formula".into(),
                    reason: reason.clone(),
                });
                unparsed.push(UnparsedField {
                    asset: w.asset.clone(),
                    data_source: w.data_source.clone(),
                    field: w.field_name.clone(),
                    name: w.caption.clone(),
                    formula: w.formula_as_captions.clone(),
                    reason,
                    line: w.line,
                });
                def
            }
        };
        let consumers = asset_consumers(&w.asset, &w.sheets, &w.dashboards);
        fields.push(BiField {
            id: w.id,
            name: w.caption,
            description: w.description,
            data_source: w.data_source,
            formula: w.formula_as_captions,
            line: w.line,
            sheets: w.sheets,
            dashboards: w.dashboards,
            parsed,
            consumers,
            definition,
        });
    }
    fields.sort_by_key(|f| f.id.key());
    unparsed.sort_by(|a, b| {
        (&a.asset, &a.data_source, &a.field).cmp(&(&b.asset, &b.data_source, &b.field))
    });
    summaries.sort_by(|a, b| a.path.cmp(&b.path));
    BiMetrics {
        assets: summaries,
        fields,
        unparsed,
        column_readers: readers.into_iter().collect(),
    }
}

/// `(data source caption, field name)` to the sheets using it, and sheet to its dashboards.
#[allow(clippy::type_complexity)]
fn usage(
    view: &WorkbookView,
) -> (
    BTreeMap<(String, String), Vec<String>>,
    BTreeMap<String, Vec<String>>,
) {
    let mut sheets: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for sheet in &view.worksheets {
        for r in sheet.fields.iter().chain(sheet.through_calculations.iter()) {
            sheets
                .entry((r.datasource.clone(), r.name.clone()))
                .or_default()
                .insert(sheet.name.clone());
        }
    }
    let mut dashboards: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for d in &view.dashboards {
        for s in &d.sheets {
            dashboards
                .entry(s.clone())
                .or_default()
                .insert(d.name.clone());
        }
    }
    (
        sheets
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
        dashboards
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
    )
}

/// Rewrite a definition derived from a temporary model as the definition of a workbook field:
/// its names and locations, the data-source filter origin, and what a field does not state (its
/// grain, the joins of the temporary `SELECT`).
fn finish(
    def: &mut MetricDefinition,
    temporary: &str,
    rewrites: &BTreeMap<String, String>,
    model: &str,
    caption: &str,
    location: Option<SourceLocation>,
) {
    // Columns read through a pseudo table are columns of the model they stand for.
    let back = |text: &mut String| {
        for (pseudo, real) in rewrites {
            *text = text.replace(&format!("col:{pseudo}."), &format!("col:{real}."));
        }
    };
    let rest = def.column.strip_prefix("metric").unwrap_or("").to_string();
    def.model = model.to_string();
    def.column = format!("{caption}{rest}");
    def.location = location.clone();
    if let Some(m) = def.measure.as_mut() {
        m.location = None;
        back(&mut m.expression);
        for source in &mut m.sources {
            back(source);
        }
        m.sources.sort();
        m.sources.dedup();
    }
    if let Some(c) = def.conditional.as_mut() {
        c.location = None;
        c.origin_model = model.to_string();
        back(&mut c.predicate);
    }
    for p in def.row_scope.iter_mut().chain(def.time_window.iter_mut()) {
        p.location = None;
        back(&mut p.predicate);
        if p.origin_model == temporary {
            p.origin_model = model.to_string();
            if p.origin == PredicateOrigin::Where {
                p.origin = PredicateOrigin::DataSourceFilter;
            }
        }
    }
    def.fanout_risk.clear();
    def.passthrough_of = None;
    def.grain = MetricGrain::Unknown(VIZ_GRAIN.into());
    def.null_handling.empty_input_result = None;
    if let Some(ratio) = def.ratio.as_mut() {
        for side in [&mut ratio.numerator, &mut ratio.denominator] {
            finish(side, temporary, rewrites, model, caption, location.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("a/Orders (sales).twb"), "a_orders_sales_twb");
    }

    #[test]
    fn filter_members() {
        assert_eq!(member_literal("\"East\"").unwrap(), "'East'");
        assert_eq!(member_literal("12").unwrap(), "12");
        assert!(member_literal("%null%").is_err());
    }
}
