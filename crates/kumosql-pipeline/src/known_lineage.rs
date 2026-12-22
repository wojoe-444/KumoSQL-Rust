//! Column lineage the caller states, for tables whose code KumoSQL cannot read.
//!
//! A Spark or Python job, a JavaScript function or an outside tool can build a table between two
//! models. No SQL says where its columns come from, so a trace stops there. [`KnownLineage`] holds
//! what the caller knows about such tables, and [`attach`] adds it to a loaded project: a table
//! the project does not define becomes a model without SQL ([`Model::fetched_from`] is
//! [`STATED_SOURCE`]), and a column of a table the project does define takes the stated sources in
//! place of the ones read from its SQL.
//!
//! What is stated is not checked against anything. What is not stated stays unknown. A column that
//! neither the caller, the table's SQL nor the schema gives is `not_stated`. Without `filters`, the
//! conditions that limit the table's rows are `filters_unknown`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::pipeline::{split_reference, Pipeline};
use crate::types::{
    ColumnFilter, ColumnLineage, ColumnRef, FilterEffect, FilterKind, FilterTouch, LineageStatus,
    Target, Transform,
};
use crate::view_definitions::read_tables;

/// [`Model::fetched_from`](crate::Model::fetched_from) of a table that only stated lineage defines.
pub const STATED_SOURCE: &str = "stated lineage";

/// The columns of the row form of a file ([`KnownLineage::add_rows`]).
pub const ROW_COLUMNS: [&str; 4] = ["table", "column", "source_table", "source_column"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileForm {
    tables: BTreeMap<String, TableForm>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TableForm {
    columns: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    filters: Option<Vec<FilterForm>>,
    #[serde(default)]
    all_columns: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilterForm {
    condition: String,
    columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatedFilter {
    condition: String,
    columns: Vec<ColumnRef>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StatedTable {
    /// As first written.
    name: String,
    /// By lower-cased name: the name as written and its sources.
    columns: BTreeMap<String, (String, BTreeSet<ColumnRef>)>,
    /// `None`: not stated.
    filters: Option<Vec<StatedFilter>>,
    /// The table has no other columns.
    all_columns: bool,
}

/// Column lineage the caller states, by table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnownLineage {
    tables: BTreeMap<String, StatedTable>,
}

/// What [`attach`] did with one stated table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttachedTable {
    pub table: String,
    /// How many columns the caller stated.
    pub columns: usize,
    /// Whether the project (or a loaded job) builds the table: the stated columns then replace what
    /// its SQL says.
    pub in_project: bool,
    /// Whether anything loaded reads the table. When nothing does, the name may be misspelled.
    pub read: bool,
}

/// Whether the text can be part of a name. An error does not repeat text that cannot.
fn is_name(part: &str) -> bool {
    let other = |c: char| c.is_control() || "()[]{}'\"`;,=<>/\\*".contains(c);
    !part.is_empty() && !part.contains(other)
}

/// `project.dataset.table` or `dataset.table`, without backticks.
fn table_name(written: &str) -> Result<String, String> {
    let parts = split_reference(written);
    let named = (2..=3).contains(&parts.len()) && parts.iter().all(|part| is_name(part));
    named
        .then(|| parts.join("."))
        .ok_or_else(|| "a table is not named dataset.table or project.dataset.table".to_string())
}

/// A top-level column name.
fn column_name(written: &str) -> Result<String, String> {
    let name = written.trim().trim_matches('`').trim();
    if !is_name(name) || name.contains('.') {
        return Err("a column is not named by its top-level name".to_string());
    }
    Ok(name.to_string())
}

/// `[project.]dataset.table.column`.
fn column_reference(written: &str) -> Result<ColumnRef, String> {
    let bad = || {
        "a source is not written dataset.table.column or project.dataset.table.column".to_string()
    };
    let mut parts = split_reference(written);
    let column = parts.pop().ok_or_else(bad)?;
    let table = table_name(&parts.join(".")).map_err(|_| bad())?;
    Ok(ColumnRef::new(
        table,
        column_name(&column).map_err(|_| bad())?,
    ))
}

impl KnownLineage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Add the tables of a YAML or JSON text:
    ///
    /// ```yaml
    /// tables:
    ///   acme.ml.scores:
    ///     columns:
    ///       user_id: [acme.raw.users.id]
    ///       score: [acme.raw.events.amount, acme.raw.events.day]
    ///       model_version: []        # reads no column
    ///     all_columns: true          # optional; without it the table may have others
    ///     filters:                   # optional; without it they stay unknown
    ///       - condition: deleted IS FALSE
    ///         columns: [acme.raw.events.deleted]
    /// ```
    pub fn add_text(&mut self, text: &str) -> Result<(), String> {
        let form: FileForm = serde_yaml::from_str(text).map_err(|e| {
            let at = e.location().map(|l| format!(" (line {})", l.line()));
            format!(
                "is not a `tables` mapping of table names to `columns` and `filters`{}",
                at.unwrap_or_default()
            )
        })?;
        for (name, table) in form.tables {
            let name = table_name(&name)?;
            if table.columns.is_empty() {
                return Err(format!("states no column of `{name}`"));
            }
            for (column, sources) in &table.columns {
                let sources = sources
                    .iter()
                    .map(|source| column_reference(source))
                    .collect::<Result<_, _>>()
                    .map_err(|why| format!("`{name}`: {why}"))?;
                self.add_column(&name, column, sources)?;
            }
            let stated = self
                .tables
                .get_mut(&name.to_lowercase())
                .expect("its columns were added");
            stated.all_columns |= table.all_columns;
            let Some(filters) = table.filters else {
                continue;
            };
            let filters = filters
                .iter()
                .map(|filter| {
                    let columns = filter.columns.iter().map(|c| column_reference(c));
                    Ok(StatedFilter {
                        condition: filter.condition.trim().to_string(),
                        columns: columns.collect::<Result<_, String>>()?,
                    })
                })
                .collect::<Result<_, String>>()
                .map_err(|why| format!("the filters of `{name}`: {why}"))?;
            if stated.filters.replace(filters).is_some() {
                return Err(format!("states the filters of `{name}` a second time"));
            }
        }
        Ok(())
    }

    /// Add rows of [`ROW_COLUMNS`] (a CSV file, a JSON array or JSON lines), one per source of a
    /// column. A row without `source_table` and `source_column` says that the column reads none.
    /// Rows state no filters.
    pub fn add_rows(&mut self, rows: &[Map<String, Value>]) -> Result<(), String> {
        let mut found: BTreeMap<(String, String), (String, String, BTreeSet<ColumnRef>)> =
            BTreeMap::new();
        for (index, row) in rows.iter().enumerate() {
            let at = |why: &str| format!("row {}: {why}", index + 1);
            let text = |wanted: &str| {
                row.iter()
                    .find(|(key, _)| key.trim().eq_ignore_ascii_case(wanted))
                    .and_then(|(_, value)| value.as_str())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
            };
            let (Some(table), Some(column)) = (text("table"), text("column")) else {
                return Err(at("it needs a table and a column"));
            };
            let table = table_name(table).map_err(|e| at(&e))?;
            let column = column_name(column).map_err(|e| at(&e))?;
            let source = match (text("source_table"), text("source_column")) {
                (Some(table), Some(column)) => Some(ColumnRef::new(
                    table_name(table).map_err(|e| at(&e))?,
                    column_name(column).map_err(|e| at(&e))?,
                )),
                (None, None) => None,
                _ => return Err(at("source_table and source_column go together")),
            };
            found
                .entry((table.to_lowercase(), column.to_lowercase()))
                .or_insert_with(|| (table, column, BTreeSet::new()))
                .2
                .extend(source);
        }
        for (table, column, sources) in found.into_values() {
            self.add_column(&table, &column, sources)?;
        }
        Ok(())
    }

    fn add_column(
        &mut self,
        table: &str,
        column: &str,
        sources: BTreeSet<ColumnRef>,
    ) -> Result<(), String> {
        let column = column_name(column).map_err(|why| format!("`{table}`: {why}"))?;
        let stated = self
            .tables
            .entry(table.to_lowercase())
            .or_insert_with(|| StatedTable {
                name: table.to_string(),
                ..StatedTable::default()
            });
        let entry = (column.clone(), sources);
        if stated
            .columns
            .insert(column.to_lowercase(), entry)
            .is_some()
        {
            return Err(format!("states `{table}.{column}` a second time"));
        }
        Ok(())
    }
}

/// `name` with the default project in front when it has none and names nothing loaded.
fn in_default_project(pipeline: &Pipeline, name: &str) -> String {
    if let Some(key) = pipeline.resolve_existing_key(name) {
        return key;
    }
    let bare = split_reference(name).len() == 2;
    if bare && !pipeline.default_project.is_empty() {
        return format!("{}.{name}", pipeline.default_project);
    }
    name.to_string()
}

/// Add stated lineage to `pipeline`, and say what became of each table. Add job SQL and views
/// first ([`crate::job_sql::with_jobs`], [`crate::view_definitions::with_saved_views`]), so that the
/// tables they build are known. An error says which column two spellings of one table both state.
pub fn attach(pipeline: &mut Pipeline, known: &KnownLineage) -> Result<Vec<AttachedTable>, String> {
    let mut attached = Vec::new();
    if known.is_empty() {
        return Ok(attached);
    }
    // `ml.scores` and `acme.ml.scores` can be one table
    let mut tables: BTreeMap<String, StatedTable> = BTreeMap::new();
    for stated in known.tables.values() {
        let key = in_default_project(pipeline, &stated.name);
        let Some(merged) = tables.get_mut(&key) else {
            tables.insert(key, stated.clone());
            continue;
        };
        for (lower, column) in &stated.columns {
            let seen = merged.columns.insert(lower.clone(), column.clone());
            if seen.is_some() {
                return Err(format!("states `{key}.{}` a second time", column.0));
            }
        }
        if stated.filters.is_some() && merged.filters.is_some() {
            return Err(format!("states the filters of `{key}` a second time"));
        }
        merged.all_columns |= stated.all_columns;
        merged.filters = merged.filters.take().or_else(|| stated.filters.clone());
    }
    let mut read: BTreeSet<String> =
        read_tables(pipeline, pipeline.models.values(), &BTreeMap::new())
            .into_keys()
            .map(|name| in_default_project(pipeline, &name).to_lowercase())
            .collect();
    for (key, stated) in tables {
        let in_project = pipeline.models.contains_key(&key);
        let place = |column: &ColumnRef| {
            ColumnRef::new(
                in_default_project(pipeline, &column.table),
                column.column.clone(),
            )
        };
        let mut records = Vec::new();
        for (column, sources) in stated.columns.values() {
            let sources: BTreeSet<ColumnRef> = sources.iter().map(place).collect();
            let elsewhere = sources.iter().filter(|source| source.table != key);
            read.extend(elsewhere.map(|source| source.table.to_lowercase()));
            let filters = stated.filters.as_ref().map(|filters| {
                filters
                    .iter()
                    .map(|filter| stated_filter(filter, &sources, &place))
                    .collect()
            });
            // How the value is computed was not said, so nothing stronger than "from these".
            let (status, transform) = if sources.is_empty() {
                (LineageStatus::Constant, Transform::Literal)
            } else {
                (LineageStatus::Traced, Transform::Computed)
            };
            let column = ColumnRef::new(key.clone(), column.clone());
            records.push(ColumnLineage::new(
                column, sources, status, transform, None, filters,
            ));
        }
        let columns = records.len();
        pipeline.add_manual_lineage(key.clone(), records);
        let table = pipeline
            .resolve_existing_key(&key)
            .unwrap_or_else(|| Target::from_key(&key).key());
        if !stated.all_columns {
            pipeline.partial_lineage.insert(table.clone());
        }
        if !in_project {
            if let Some(model) = pipeline.models.get_mut(&table) {
                model.fetched_from = STATED_SOURCE.to_string();
            }
        }
        attached.push(AttachedTable {
            table,
            columns,
            in_project,
            read: false,
        });
    }
    pipeline.invalidate();
    for table in &mut attached {
        table.read = read.contains(&table.table.to_lowercase());
    }
    Ok(attached)
}

fn stated_filter(
    filter: &StatedFilter,
    sources: &BTreeSet<ColumnRef>,
    place: &impl Fn(&ColumnRef) -> ColumnRef,
) -> ColumnFilter {
    let columns: Vec<ColumnRef> = filter.columns.iter().map(place).collect();
    let same_table = |c: &ColumnRef| sources.iter().any(|s| s.table == c.table);
    let touches = if columns.is_empty() {
        FilterTouch::Constant
    } else if columns.iter().any(|c| sources.contains(c)) {
        FilterTouch::TracedColumn
    } else if columns.iter().any(same_table) {
        FilterTouch::OtherColumn
    } else {
        FilterTouch::JoinedColumn
    };
    ColumnFilter {
        kind: FilterKind::Where,
        condition: filter.condition.clone(),
        scope: "main".to_string(),
        columns,
        effect: FilterEffect::LimitsRows,
        columns_complete: true,
        incremental_only: false,
        touches,
    }
}
