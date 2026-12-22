//! A schema snapshot: the column names and types of tables, read from a file produced outside
//! KumoSQL, in the shape of BigQuery's `INFORMATION_SCHEMA.COLUMNS` (one row per column):
//!
//! ```text
//! table_catalog,table_schema,table_name,column_name,data_type,is_nullable
//! my-project,sales,orders,order_id,INT64,NO
//! my-project,sales,orders,placed_at,TIMESTAMP,YES
//! ```
//!
//! Someone with warehouse access exports it once (a free metadata query) and refreshes it when
//! tables change; KumoSQL only reads the file and never fetches a schema over the network. CSV (with
//! a header row, comma or tab separated), JSON lines (one object per line) and one JSON array of
//! objects are read. Header names are not case sensitive:
//!
//! | field              | accepted names |
//! |--------------------|----------------|
//! | catalog (optional) | `table_catalog`, `catalog`, `project`, `project_id`, `table_project` |
//! | schema (optional)  | `table_schema`, `schema`, `dataset`, `dataset_id`, `table_dataset` |
//! | table              | `table_name`, `table`, `table_id` |
//! | column             | `column_name`, `column` |
//! | data_type          | `data_type`, `type` |
//! | is_nullable        | `is_nullable`, `nullable` (`YES`/`NO`/`true`/`false`) |
//! | ordinal_position   | `ordinal_position`, `position` |
//! | partitioning       | `is_partitioning_column`, `partitioning_column` |
//! | clustering         | `clustering_ordinal_position`, `clustering_position` |
//! | default (optional) | `column_default` (`NULL` for none) |
//! | require filter     | `require_partition_filter`, `requires_partition_filter` (the table's `TABLE_OPTIONS` option, repeated on each row) |
//! | exported at        | `exported_at`, `snapshot_timestamp`, `snapshot_time`, `export_time` (ISO 8601 or epoch seconds) |
//!
//! A row without a table, column or type is skipped and counted in `skipped`; a second row for the
//! same column of a table is skipped too. The latest export timestamp in the file is the snapshot's
//! time, else the file's modification time. Table lookups take any spelling (`proj.ds.t`, `ds.t`,
//! `t`, backticks allowed) and refuse a bare name two tables share. Nothing is written anywhere, and
//! the loader never guesses a type.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::time::UNIX_EPOCH;

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gtype::GType;
use crate::infer::{CatalogColumn, TypeCatalog};

/// A snapshot file larger than this is refused, not read.
pub const MAX_BYTES: u64 = 200_000_000;

const FIELDS: [(&str, &[&str]); 12] = [
    (
        "catalog",
        &[
            "table_catalog",
            "catalog",
            "project",
            "project_id",
            "table_project",
        ],
    ),
    (
        "schema",
        &[
            "table_schema",
            "schema",
            "dataset",
            "dataset_id",
            "table_dataset",
        ],
    ),
    ("table", &["table_name", "table", "table_id"]),
    ("column", &["column_name", "column"]),
    ("data_type", &["data_type", "type"]),
    ("is_nullable", &["is_nullable", "nullable"]),
    ("column_default", &["column_default"]),
    ("ordinal_position", &["ordinal_position", "position"]),
    (
        "partitioning",
        &["is_partitioning_column", "partitioning_column"],
    ),
    (
        "clustering",
        &["clustering_ordinal_position", "clustering_position"],
    ),
    (
        "require_partition_filter",
        &["require_partition_filter", "requires_partition_filter"],
    ),
    (
        "exported_at",
        &[
            "exported_at",
            "snapshot_timestamp",
            "snapshot_time",
            "export_time",
        ],
    ),
];
const REQUIRED: [&str; 3] = ["table", "column", "data_type"];

/// The snapshot cannot be read as a column list; the message says what is wrong and what is accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SchemaSnapshotError(pub String);

/// The format of snapshot text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotFormat {
    Csv,
    /// JSON lines or one JSON array of objects.
    Json,
}

/// One column of one table.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SnapshotColumn {
    pub catalog: String,
    pub schema: String,
    pub table: String,
    pub column: String,
    pub data_type: String,
    pub is_nullable: Option<bool>,
    /// `is_partitioning_column`, or `None` when the file has no such column or the cell is blank.
    pub is_partitioning: Option<bool>,
    /// `clustering_ordinal_position`, or `None` when it is not a clustering column.
    pub clustering_position: Option<u32>,
    /// The table's `require_partition_filter` option, or `None` when the file has no such column
    /// or the cell is blank.
    #[serde(default)]
    pub require_partition_filter: Option<bool>,
    /// `column_default`: the column's `DEFAULT` expression as SQL, or `None` when it has none or
    /// the file has no such column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_default: Option<String>,
}

impl SnapshotColumn {
    /// `catalog.schema.table` with the parts the snapshot lacks left out.
    pub fn table_name(&self) -> String {
        [&self.catalog, &self.schema, &self.table]
            .iter()
            .filter(|p| !p.is_empty())
            .map(|p| p.as_str())
            .collect::<Vec<_>>()
            .join(".")
    }

    /// The column's type, when this crate reads its type text.
    pub fn gtype(&self) -> Option<GType> {
        GType::parse(&self.data_type)
    }
}

/// Where a snapshot's time came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgeSource {
    /// The file's own export timestamp column.
    Exported,
    /// The file's modification time.
    FileModified,
}

/// How old a snapshot is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotAge {
    pub seconds: f64,
    pub source: AgeSource,
    /// `"3 days old (exported 2026-11-25T10:00:00Z)"`.
    pub description: String,
}

/// The rows of a snapshot, grouped by table.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SchemaSnapshot {
    tables: IndexMap<String, Vec<SnapshotColumn>>,
    /// Rows that were not used: missing table, column or type, or a repeated column.
    pub skipped: usize,
    /// Rows of tables the caller did not want (`keep` said no); counted, never stored.
    pub ignored: usize,
    /// Where it was read from, for messages.
    pub source: String,
    /// Whether the file has an `is_partitioning_column` / `clustering_ordinal_position` column at all.
    pub has_partitioning: bool,
    pub has_clustering: bool,
    /// When the export was made (epoch seconds), from the file's timestamp column.
    pub exported_at: Option<f64>,
    /// The file's modification time (epoch seconds), when read from a file.
    pub modified_at: Option<f64>,
}

/// `keep(catalog, schema, table)`: whether the rows of this table are wanted.
pub type Keep<'a> = &'a dyn Fn(&str, &str, &str) -> bool;

impl SchemaSnapshot {
    /// Build a snapshot from pre-grouped table columns (keys lower-cased).
    pub fn from_tables(source: String, tables: IndexMap<String, Vec<SnapshotColumn>>) -> Self {
        SchemaSnapshot {
            tables,
            source,
            ..SchemaSnapshot::default()
        }
    }

    /// The number of tables.
    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Every table by its lower-case name (`catalog.schema.table`, parts the file lacks left out).
    pub fn tables(&self) -> &IndexMap<String, Vec<SnapshotColumn>> {
        &self.tables
    }

    /// The key a spelling finds: the exact full name, else the one table whose name ends with it;
    /// `None` when there is none or the spelling is ambiguous.
    pub fn resolve(&self, name: &str) -> Option<&str> {
        kumosql_core::names::resolve_table(
            name,
            |key| self.tables.get_key_value(key).map(|(k, _)| k),
            self.tables.keys(),
        )
    }

    /// The columns of the table spelled `name` (see [`SchemaSnapshot::resolve`]).
    pub fn columns_of(&self, name: &str) -> Option<&[SnapshotColumn]> {
        let key = self.resolve(name)?;
        self.tables.get(key).map(Vec::as_slice)
    }

    /// `{column: data_type}` of the table `name` finds, in column order, the type text as written.
    pub fn types_of(&self, name: &str) -> Option<IndexMap<String, String>> {
        self.columns_of(name).map(|cols| {
            cols.iter()
                .map(|c| (c.column.clone(), c.data_type.clone()))
                .collect()
        })
    }

    /// Whether a column can hold NULL, when the snapshot says.
    pub fn column_is_nullable(&self, table: &str, column: &str) -> Option<bool> {
        self.columns_of(table)?
            .iter()
            .find(|c| c.column.eq_ignore_ascii_case(column))
            .and_then(|c| c.is_nullable)
    }

    /// The snapshot's time (epoch seconds) and where it came from.
    pub fn timestamp(&self) -> Option<(f64, AgeSource)> {
        self.exported_at
            .map(|t| (t, AgeSource::Exported))
            .or_else(|| self.modified_at.map(|t| (t, AgeSource::FileModified)))
    }

    /// How old the snapshot is at `now` (epoch seconds); `None` when it has no time.
    pub fn age(&self, now: f64) -> Option<SnapshotAge> {
        let (at, source) = self.timestamp()?;
        let seconds = (now - at).max(0.0);
        let when = DateTime::from_timestamp(at as i64, 0).map_or_else(
            || format!("{at}"),
            |d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        );
        let how = match source {
            AgeSource::Exported => "exported",
            AgeSource::FileModified => "file modified",
        };
        Some(SnapshotAge {
            seconds,
            source,
            description: format!("{} old ({how} {when})", human_age(seconds)),
        })
    }

    /// How old the snapshot is now.
    pub fn age_now(&self) -> Option<SnapshotAge> {
        self.age(now_seconds())
    }

    /// Whether the snapshot is older than `max_age_seconds` at `now`; `None` when it has no time.
    pub fn is_stale(&self, now: f64, max_age_seconds: f64) -> Option<bool> {
        self.age(now).map(|a| a.seconds > max_age_seconds)
    }

    /// Advisory check for analysis. Return the warning alongside the result.
    /// The clock and age limit are supplied by the caller, both in seconds.
    /// A missing or invalid timestamp cannot establish freshness.
    #[must_use]
    pub fn freshness_warning(&self, now: f64, max_age_seconds: f64) -> Option<String> {
        if !now.is_finite() || !max_age_seconds.is_finite() || max_age_seconds < 0.0 {
            return Some(
                "cannot check snapshot freshness with an invalid clock or age limit".into(),
            );
        }
        let Some((at, _)) = self.timestamp() else {
            return Some("schema snapshot freshness is unknown because it has no timestamp".into());
        };
        if !at.is_finite() || at > now {
            return Some("schema snapshot timestamp is invalid or in the future".into());
        }
        self.age(now)
            .filter(|age| age.seconds > max_age_seconds)
            .map(|age| {
                format!(
                    "stale schema snapshot is {} and exceeds the {max_age_seconds}-second limit",
                    age.description
                )
            })
    }

    /// Opt into a hard freshness requirement before using this snapshot.
    /// Reject stale snapshots and those whose freshness cannot be established.
    pub fn require_freshness(
        &self,
        now: f64,
        max_age_seconds: f64,
    ) -> Result<(), SchemaSnapshotError> {
        match self.freshness_warning(now, max_age_seconds) {
            Some(message) => Err(SchemaSnapshotError(message)),
            None => Ok(()),
        }
    }

    /// The snapshot as a type catalog: every table under its full name, types read from the type
    /// text (unknown when this crate does not read it), nullability as the file says.
    pub fn to_type_catalog(&self) -> TypeCatalog {
        let mut catalog = TypeCatalog::new();
        self.add_to_catalog(&mut catalog);
        catalog
    }

    /// Add every table of the snapshot to `catalog`.
    pub fn add_to_catalog(&self, catalog: &mut TypeCatalog) {
        for (name, columns) in &self.tables {
            catalog.add_table_columns(
                name,
                columns
                    .iter()
                    .map(|c| CatalogColumn {
                        name: c.column.clone(),
                        ty: c.gtype(),
                        nullable: c.is_nullable,
                    })
                    .collect(),
            );
        }
    }
}

fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn human_age(seconds: f64) -> String {
    let plural = |n: u64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    let s = seconds as u64;
    if s < 60 {
        plural(s, "second")
    } else if s < 3600 {
        plural(s / 60, "minute")
    } else if s < 86_400 {
        plural(s / 3600, "hour")
    } else {
        plural(s / 86_400, "day")
    }
}

fn accepted() -> &'static str {
    "expected INFORMATION_SCHEMA.COLUMNS columns: table_catalog, table_schema, table_name, column_name, data_type[, is_nullable] (catalog/schema/table/column/data_type also work)"
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || kumosql_core::fs_paths::display_path(path).to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

fn format_for(path: &Path) -> Option<SnapshotFormat> {
    match path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .as_deref()
    {
        Some("jsonl" | "ndjson" | "json") => Some(SnapshotFormat::Json),
        Some("csv" | "tsv") => Some(SnapshotFormat::Csv),
        _ => None,
    }
}

/// Read a snapshot file (CSV, JSON lines or one JSON array), streaming it. `keep` drops the rows of
/// unwanted tables as they are read.
pub fn load_schema_snapshot(
    path: impl AsRef<Path>,
    keep: Option<Keep<'_>>,
) -> Result<SchemaSnapshot, SchemaSnapshotError> {
    let path = path.as_ref();
    let name = file_name(path);
    let meta = kumosql_core::fs_paths::metadata(path).map_err(|e| {
        SchemaSnapshotError(format!("schema snapshot {name}: cannot read it ({e})"))
    })?;
    if meta.len() > MAX_BYTES {
        return Err(SchemaSnapshotError(format!(
            "schema snapshot {name} is {} bytes, over the {MAX_BYTES}-byte limit",
            meta.len()
        )));
    }
    let file = kumosql_core::fs_paths::open_file(path).map_err(|e| {
        SchemaSnapshotError(format!("schema snapshot {name}: cannot read it ({e})"))
    })?;
    let mut snapshot = read(BufReader::new(file), format_for(path), &name, keep, None)?;
    snapshot.modified_at = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64());
    Ok(snapshot)
}

/// Fail fast on a file that is not a snapshot: read its header and the first `rows` rows, keep nothing.
pub fn check_schema_snapshot(
    path: impl AsRef<Path>,
    rows: usize,
) -> Result<(), SchemaSnapshotError> {
    let path = path.as_ref();
    let name = file_name(path);
    let file = kumosql_core::fs_paths::open_file(path).map_err(|e| {
        SchemaSnapshotError(format!("schema snapshot {name}: cannot read it ({e})"))
    })?;
    let none = |_: &str, _: &str, _: &str| false;
    read(
        BufReader::new(file),
        format_for(path),
        &name,
        Some(&none),
        Some(rows),
    )
    .map(|_| ())
}

/// Parse snapshot text; `format` is decided from the first character when `None`.
pub fn parse_schema_snapshot(
    text: &str,
    format: Option<SnapshotFormat>,
    source: &str,
    keep: Option<Keep<'_>>,
) -> Result<SchemaSnapshot, SchemaSnapshotError> {
    read(text.as_bytes(), format, source, keep, None)
}

fn utf8_error(source: &str) -> SchemaSnapshotError {
    SchemaSnapshotError(format!("{source}: cannot read it as UTF-8 text"))
}

fn read<R: BufRead>(
    mut reader: R,
    format: Option<SnapshotFormat>,
    source: &str,
    keep: Option<Keep<'_>>,
    limit: Option<usize>,
) -> Result<SchemaSnapshot, SchemaSnapshotError> {
    let mut first = String::new();
    loop {
        first.clear();
        let n = reader
            .read_line(&mut first)
            .map_err(|_| utf8_error(source))?;
        if n == 0 {
            return Err(SchemaSnapshotError(format!(
                "{source}: the file is empty; {}",
                accepted()
            )));
        }
        if let Some(stripped) = first.strip_prefix('\u{feff}') {
            first = stripped.to_string();
        }
        if !first.trim().is_empty() {
            break;
        }
    }
    let lead = first.trim_start().chars().next().unwrap_or(' ');
    let json_lead = lead == '{' || lead == '[';
    let format = match format {
        Some(f) if (f == SnapshotFormat::Json) == json_lead => f,
        _ if json_lead => SnapshotFormat::Json,
        _ => SnapshotFormat::Csv,
    };
    let mut collector = Collector::new(source, keep, limit);
    match format {
        SnapshotFormat::Csv => {
            let delimiter = if first.matches('\t').count() > first.matches(',').count() {
                b'\t'
            } else {
                b','
            };
            let chained = first.as_bytes().chain(reader);
            let mut csv_reader = csv::ReaderBuilder::new()
                .delimiter(delimiter)
                .has_headers(false)
                .flexible(true)
                .from_reader(chained);
            let mut index: Option<HashMap<String, usize>> = None;
            for record in csv_reader.records() {
                let record = record
                    .map_err(|e| SchemaSnapshotError(format!("{source}: not valid CSV ({e})")))?;
                match &index {
                    None => {
                        let names: Vec<String> =
                            record.iter().map(|h| h.trim().to_lowercase()).collect();
                        index = Some(collector.header(&names)?);
                    }
                    Some(index) => {
                        let cell = |field: &str| {
                            index
                                .get(field)
                                .and_then(|i| record.get(*i))
                                .map(str::to_string)
                        };
                        if !collector.row(&cell)? {
                            break;
                        }
                    }
                }
            }
            if index.is_none() {
                return Err(SchemaSnapshotError(format!(
                    "{source}: the file is empty; {}",
                    accepted()
                )));
            }
        }
        SnapshotFormat::Json => {
            if lead == '[' {
                let mut text = first.clone();
                reader
                    .read_to_string(&mut text)
                    .map_err(|_| utf8_error(source))?;
                let items: Value = serde_json::from_str(&text)
                    .map_err(|e| SchemaSnapshotError(format!("{source}: not valid JSON ({e})")))?;
                let Value::Array(items) = items else {
                    return Err(SchemaSnapshotError(format!(
                        "{source}: expected a JSON array of objects; {}",
                        accepted()
                    )));
                };
                for item in items {
                    if !collector.object(item)? {
                        break;
                    }
                }
            } else {
                let mut number = 0;
                let mut line = first.clone();
                loop {
                    number += 1;
                    if !line.trim().is_empty() {
                        let item: Value = serde_json::from_str(line.trim()).map_err(|e| {
                            SchemaSnapshotError(format!(
                                "{source}: line {number} is not valid JSON ({e})"
                            ))
                        })?;
                        if !collector.object(item)? {
                            break;
                        }
                    }
                    line.clear();
                    if reader
                        .read_line(&mut line)
                        .map_err(|_| utf8_error(source))?
                        == 0
                    {
                        break;
                    }
                }
            }
        }
    }
    collector.finish()
}

struct Collector<'k> {
    source: String,
    keep: Option<Keep<'k>>,
    limit: Option<usize>,
    mapping: HashMap<&'static str, String>,
    seen: HashSet<(String, String, String, String)>,
    wanted: HashMap<(String, String, String), bool>,
    kept: Vec<(usize, usize, SnapshotColumn)>,
    skipped: usize,
    ignored: usize,
    count: usize,
    exported: Option<f64>,
    moments: HashMap<String, Option<f64>>,
}

impl<'k> Collector<'k> {
    fn new(source: &str, keep: Option<Keep<'k>>, limit: Option<usize>) -> Self {
        Collector {
            source: source.to_string(),
            keep,
            limit,
            mapping: HashMap::new(),
            seen: HashSet::new(),
            wanted: HashMap::new(),
            kept: Vec::new(),
            skipped: 0,
            ignored: 0,
            count: 0,
            exported: None,
            moments: HashMap::new(),
        }
    }

    /// `{field: the file's name for it}` from the names the file has.
    fn positions(&mut self, names: &[String]) -> Result<(), SchemaSnapshotError> {
        for (field, aliases) in FIELDS {
            if let Some(alias) = aliases.iter().find(|a| names.iter().any(|n| n == *a)) {
                self.mapping.insert(field, (*alias).to_string());
            }
        }
        let missing: Vec<&str> = REQUIRED
            .iter()
            .copied()
            .filter(|f| !self.mapping.contains_key(f))
            .collect();
        if !missing.is_empty() {
            return Err(SchemaSnapshotError(format!(
                "{}: no column for {}; {}",
                self.source,
                missing.join(", "),
                accepted()
            )));
        }
        Ok(())
    }

    /// Read a CSV header: the column index of each field.
    fn header(&mut self, names: &[String]) -> Result<HashMap<String, usize>, SchemaSnapshotError> {
        self.positions(names)?;
        Ok(self
            .mapping
            .iter()
            .filter_map(|(field, alias)| {
                names
                    .iter()
                    .position(|n| n == alias)
                    .map(|i| ((*field).to_string(), i))
            })
            .collect())
    }

    fn object(&mut self, item: Value) -> Result<bool, SchemaSnapshotError> {
        let Value::Object(map) = item else {
            return Err(SchemaSnapshotError(format!(
                "{}: every JSON line must be an object with the column fields; {}",
                self.source,
                accepted()
            )));
        };
        let item: HashMap<String, Value> = map
            .into_iter()
            .map(|(k, v)| (k.trim().to_lowercase(), v))
            .collect();
        if self.mapping.is_empty() {
            let names: Vec<String> = item.keys().cloned().collect();
            self.positions(&names)?;
        }
        let mapping = self.mapping.clone();
        self.row(&|field| {
            let key = mapping.get(field)?;
            match item.get(key)? {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                Value::Bool(b) => Some(b.to_string()),
                other => Some(other.to_string()),
            }
        })
    }

    /// One row; false when the row limit is reached.
    fn row(&mut self, get: &dyn Fn(&str) -> Option<String>) -> Result<bool, SchemaSnapshotError> {
        self.count += 1;
        if let Some(limit) = self.limit {
            if self.count > limit {
                return Ok(false);
            }
        }
        let text = |field: &str| clean(get(field).as_deref());
        if self.mapping.contains_key("exported_at") {
            let stamp = text("exported_at");
            let moment = *self
                .moments
                .entry(stamp.clone())
                .or_insert_with(|| moment(&stamp));
            if let Some(m) = moment {
                if self.exported.is_none_or(|e| m > e) {
                    self.exported = Some(m);
                }
            }
        }
        let (catalog, schema, table) = (text("catalog"), text("schema"), text("table"));
        let name = (catalog.clone(), schema.clone(), table.clone());
        let keep = self.keep;
        let wanted = *self.wanted.entry(name).or_insert_with(|| {
            !table.is_empty() && keep.is_none_or(|k| k(&catalog, &schema, &table))
        });
        if !wanted {
            if table.is_empty() {
                self.skipped += 1;
            } else {
                self.ignored += 1;
            }
            return Ok(true);
        }
        let (column, data_type) = (text("column"), text("data_type"));
        let key = (
            catalog.to_lowercase(),
            schema.to_lowercase(),
            table.to_lowercase(),
            column.to_lowercase(),
        );
        if column.is_empty() || data_type.is_empty() || self.seen.contains(&key) {
            self.skipped += 1;
            return Ok(true);
        }
        self.seen.insert(key);
        let position = text("ordinal_position");
        let cluster = text("clustering");
        let order = position
            .parse::<usize>()
            .ok()
            .filter(|_| position.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(self.kept.len());
        let read_order = self.kept.len();
        self.kept.push((
            order,
            read_order,
            SnapshotColumn {
                catalog,
                schema,
                table,
                column,
                data_type,
                is_nullable: nullable(&text("is_nullable")),
                is_partitioning: nullable(&text("partitioning")),
                clustering_position: cluster
                    .parse::<u32>()
                    .ok()
                    .filter(|_| cluster.chars().all(|c| c.is_ascii_digit())),
                require_partition_filter: nullable(&text("require_partition_filter")),
                column_default: Some(text("column_default"))
                    .filter(|sql| !sql.is_empty() && !sql.eq_ignore_ascii_case("null")),
            },
        ));
        Ok(true)
    }

    fn finish(mut self) -> Result<SchemaSnapshot, SchemaSnapshotError> {
        if self.mapping.is_empty() {
            return Err(SchemaSnapshotError(format!(
                "{}: it has a header but no rows; {}",
                self.source,
                accepted()
            )));
        }
        if self.kept.is_empty() && self.keep.is_none() && self.limit.is_none() {
            return Err(SchemaSnapshotError(format!(
                "{}: no row has a table, a column and a data type; {}",
                self.source,
                accepted()
            )));
        }
        self.kept.sort_by(|a, b| {
            a.2.table_name()
                .to_lowercase()
                .cmp(&b.2.table_name().to_lowercase())
                .then(a.0.cmp(&b.0))
                .then(a.1.cmp(&b.1))
        });
        let mut tables: IndexMap<String, Vec<SnapshotColumn>> = IndexMap::new();
        for (_, _, column) in self.kept {
            tables
                .entry(column.table_name().to_lowercase())
                .or_default()
                .push(column);
        }
        Ok(SchemaSnapshot {
            tables,
            skipped: self.skipped,
            ignored: self.ignored,
            source: self.source,
            has_partitioning: self.mapping.contains_key("partitioning"),
            has_clustering: self.mapping.contains_key("clustering"),
            exported_at: self.exported,
            modified_at: None,
        })
    }
}

fn clean(value: Option<&str>) -> String {
    value.unwrap_or("").trim().trim_matches('`').to_string()
}

fn nullable(value: &str) -> Option<bool> {
    match value.to_lowercase().as_str() {
        "yes" | "true" | "1" | "nullable" => Some(true),
        "no" | "false" | "0" | "required" => Some(false),
        _ => None,
    }
}

/// Epoch seconds of an ISO 8601 text or a number of seconds (milliseconds when it is that large).
fn moment(text: &str) -> Option<f64> {
    if text.is_empty() {
        return None;
    }
    if let Ok(number) = text.parse::<f64>() {
        return Some(if number > 1e11 {
            number / 1000.0
        } else {
            number
        });
    }
    let normalised = text.replace(" UTC", "+00:00").replace('Z', "+00:00");
    if let Ok(d) = DateTime::parse_from_rfc3339(&normalised) {
        return Some(d.timestamp() as f64 + f64::from(d.timestamp_subsec_micros()) / 1e6);
    }
    for format in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
    ] {
        if let Ok(d) = DateTime::parse_from_str(&normalised, format) {
            return Some(d.timestamp() as f64 + f64::from(d.timestamp_subsec_micros()) / 1e6);
        }
    }
    for format in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(d) = NaiveDateTime::parse_from_str(text, format) {
            let utc = d.and_utc();
            return Some(utc.timestamp() as f64 + f64::from(utc.timestamp_subsec_micros()) / 1e6);
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return d
            .and_hms_opt(0, 0, 0)
            .map(|d| d.and_utc().timestamp() as f64);
    }
    None
}
