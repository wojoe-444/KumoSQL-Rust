//! Answers a generated query from the rows a warehouse already returned for it.
//!
//! `kumosql profile-sql`, `key-check-sql` and `reconcile-sql` write queries for the caller to
//! run. [`SavedResults`] is the executor that reads what those queries returned: the checks of
//! [`crate::data_profile`], [`crate::key_check`] and [`crate::reconcile`] plan the same query
//! again from a [`SchemaFile`] and find its rows among the files. Nothing is run.
//!
//! A file answers a query only when it has the query's columns. A count that is missing, two rows
//! where the query returns one, or a list of common values that was cut off is refused, because a
//! check would read it as "no rows" and call a key unique.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_pipeline::SchemaFile;
use serde_json::{Map, Value as Json};

use crate::data_profile::{Executor, Node, ProfileError};
use crate::reconcile::{Column, ReconcileError, ReconcileExecutor, SchemaExecutor};

/// How every refusal of this module starts.
pub const REFUSED: &str = "--results: ";

/// How the rows of a [`SavedResult`] are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultFormat {
    /// Comma-separated with a header row, as `bq query --format=csv` prints it.
    Csv,
    /// Tab-separated with a header row.
    Tsv,
    /// An array of objects, one object, one object per line, or the `schema` and `rows` of
    /// BigQuery's API.
    Json,
}

type Row = BTreeMap<String, Json>;

/// The rows one query returned.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedResult {
    /// What an error calls it, such as the file's name.
    pub name: String,
    columns: BTreeSet<String>,
    rows: Vec<Row>,
    /// Whether the format leaves out a NULL: some JSON exports do.
    omits_null: bool,
}

/// A `{"schema": {"fields": [...]}, "rows": [{"f": [{"v": ...}]}]}` answer of BigQuery's API, or
/// `{"rows": [{...}]}`.
fn api_rows(object: &Map<String, Json>) -> Option<Vec<Row>> {
    let names: Vec<&str> = object
        .get("schema")
        .and_then(|schema| schema.get("fields")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|field| field.get("name")?.as_str())
        .collect();
    let rows = object.get("rows")?.as_array()?;
    rows.iter()
        .map(|row| {
            let row = row.as_object()?;
            let Some(cells) = row.get("f").and_then(Json::as_array) else {
                return Some(row.clone().into_iter().collect());
            };
            if cells.len() != names.len() {
                return None;
            }
            let values = cells.iter().map(|cell| cell.get("v").cloned());
            let pairs = names.iter().zip(values);
            pairs
                .map(|(name, value)| Some((name.to_string(), value?)))
                .collect()
        })
        .collect()
}

fn json_rows(text: &str) -> Option<Vec<Row>> {
    let object = |value: Json| match value {
        Json::Object(row) => Some(row.into_iter().collect::<Row>()),
        _ => None,
    };
    match serde_json::from_str::<Json>(text) {
        Ok(Json::Array(rows)) => rows.into_iter().map(object).collect(),
        Ok(Json::Object(one)) if one.contains_key("rows") => api_rows(&one),
        Ok(one) => Some(vec![object(one)?]),
        Err(_) => text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| object(serde_json::from_str(line).ok()?))
            .collect(),
    }
}

/// The rows of a delimited file, every value as its text. Reading `007` or `1.50` as a number
/// would change a value of the data.
fn delimited(text: &str, delimiter: u8) -> Option<(BTreeSet<String>, Vec<Row>)> {
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .from_reader(text.as_bytes());
    let headers: Vec<String> = reader.headers().ok()?.iter().map(str::to_string).collect();
    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.ok()?;
        let cell = |(name, value): (&String, &str)| {
            // the query for common values leaves NULL out, so an empty value is an empty text
            let value = match value {
                "" if !name.eq_ignore_ascii_case("kumo_v") => Json::Null,
                text => Json::String(text.to_string()),
            };
            (name.clone(), value)
        };
        rows.push(headers.iter().zip(record.iter()).map(cell).collect());
    }
    Some((headers.into_iter().collect(), rows))
}

impl SavedResult {
    /// Read the text of a file. `None` when it does not hold rows in that format.
    pub fn parse(name: impl Into<String>, text: &str, format: ResultFormat) -> Option<Self> {
        let text = text.trim_start_matches('\u{feff}');
        let (columns, rows) = match format {
            ResultFormat::Csv => delimited(text, b',')?,
            ResultFormat::Tsv => delimited(text, b'\t')?,
            ResultFormat::Json => {
                let rows = json_rows(text)?;
                let columns = rows.iter().flat_map(|row| row.keys().cloned()).collect();
                (columns, rows)
            }
        };
        Some(Self {
            name: name.into(),
            columns,
            rows,
            omits_null: format == ResultFormat::Json,
        })
    }

    /// Whether these can be the rows of a query with these columns, and whether the columns are
    /// exactly its own.
    fn answers(&self, sql: &str, columns: &[String]) -> Option<bool> {
        if columns.iter().any(|name| name == "kumo_col") {
            let known = |row: &Row| {
                let of = row.get("kumo_col").map(plain);
                of.is_some_and(|of| sql.contains(&format!("SELECT '{of}' AS kumo_col")))
            };
            if !self.rows.iter().all(known) {
                return None;
            }
            if self.rows.is_empty() && self.columns.is_empty() {
                return Some(false);
            }
        }
        let missing: Vec<&String> = columns
            .iter()
            .filter(|name| !self.columns.contains(*name))
            .collect();
        let mut extra = self.columns.iter().filter(|name| !columns.contains(name));
        if missing.is_empty() {
            let exact = extra.clone().next().is_none();
            return extra.all(|name| optional(name)).then_some(exact);
        }
        let extra = extra.next().is_some();
        // a JSON export can leave a NULL out, but a count is never NULL
        let nullable = |name: &&String| !never_null(sql, name);
        (self.omits_null && !extra && missing.iter().all(nullable)).then_some(false)
    }
}

/// The columns that `reconcile-sql` adds with `--include-samples` (`x_only_left`, `x0`) and with
/// `--standalone` (`s1`). They change no other figure. Any other column that the query lacks says
/// that the rows were asked for with other options.
fn optional(column: &str) -> bool {
    let numbered = |rest: &str| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    column.starts_with("x_")
        || column.strip_prefix('x').is_some_and(numbered)
        || column.strip_prefix('s').is_some_and(numbered)
}

/// A value as text: `kumo_col` is a number in some exports.
fn plain(value: &Json) -> String {
    match value {
        Json::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Whether a generated query gives this column a value on every row: a literal or a count.
fn never_null(sql: &str, column: &str) -> bool {
    let alias = format!(" AS {column}");
    sql.match_indices(&alias).any(|(at, _)| {
        let after = sql[at + alias.len()..].chars().next();
        if after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
            return false;
        }
        let before = &sql[..at];
        if before.ends_with('\'') {
            return true;
        }
        let mut depth = 0;
        for (open, c) in before.char_indices().rev() {
            match c {
                ')' => depth += 1,
                '(' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return ["COUNT", "COUNTIF", "APPROX_COUNT_DISTINCT"]
                    .iter()
                    .any(|name| {
                        let call = before[..open].strip_suffix(name);
                        call.is_some_and(|rest| rest.ends_with([' ', '(']))
                    });
            }
        }
        false
    })
}

/// A [`ReconcileExecutor`] that plans from a schema file and reads the rows of its queries from
/// saved results.
#[derive(Debug, Clone)]
pub struct SavedResults {
    schema: SchemaFile,
    results: Vec<SavedResult>,
    /// The result of each query so far.
    used: Vec<usize>,
}

impl SavedResults {
    pub fn new(schema: SchemaFile, results: Vec<SavedResult>) -> Self {
        Self {
            schema,
            results,
            used: Vec::new(),
        }
    }

    /// The names of the results that no query so far has read.
    pub fn unused(&self) -> Vec<&str> {
        let read = |i: &usize| !self.used.contains(i);
        let left = (0..self.results.len()).filter(read);
        left.map(|i| self.results[i].name.as_str()).collect()
    }

    fn find(&self, sql: &str, columns: &[String]) -> Option<usize> {
        let mut near = None;
        for (i, result) in self.results.iter().enumerate() {
            if self.used.contains(&i) {
                continue;
            }
            match result.answers(sql, columns) {
                Some(true) => return Some(i),
                Some(false) if near.is_none() => near = Some(i),
                _ => {}
            }
        }
        near
    }
}

/// A refusal stops the check: the same query asked column by column has no rows either.
fn refused(text: String) -> ProfileError {
    ProfileError::Stopped(format!("{REFUSED}{text}"))
}

impl Executor for SavedResults {
    fn table_sql(&self, table: &str) -> Result<String, ProfileError> {
        SchemaExecutor::new(&self.schema).table_sql(table)
    }

    fn fields(&self, table: &str) -> Result<Vec<Node>, ProfileError> {
        SchemaExecutor::new(&self.schema).fields(table)
    }

    fn run(&mut self, sql: &str) -> Result<Vec<Row>, ProfileError> {
        let query = self.used.len() + 1;
        let columns = SchemaExecutor::new(&self.schema).query_columns(sql)?;
        let columns: Vec<String> = columns.into_iter().map(|c| c.name).collect();
        let Some(found) = self.find(sql, &columns) else {
            let shown: Vec<&str> = columns.iter().take(6).map(String::as_str).collect();
            return Err(refused(format!(
                "no file holds the rows of query {query} of these options (columns {}{})",
                shown.join(", "),
                if columns.len() > shown.len() {
                    ", ..."
                } else {
                    ""
                }
            )));
        };
        let result = &self.results[found];
        let several = columns.iter().any(|c| c == "kumo_col")
            || columns.iter().any(|c| c == "kind") && columns.iter().any(|c| c == "v");
        if !several && result.rows.len() != 1 {
            return Err(refused(format!(
                "{} holds {} rows, and query {query} returns one",
                result.name,
                result.rows.len()
            )));
        }
        self.used.push(found);
        Ok(result.rows.clone())
    }

    fn rows_were_saved(&self) -> bool {
        true
    }
}

impl ReconcileExecutor for SavedResults {
    fn columns(&mut self, source: &str) -> Result<Vec<Column>, ReconcileError> {
        SchemaExecutor::new(&self.schema).columns(source)
    }

    fn as_executor(&self) -> &dyn Executor {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(text: &str) -> SavedResult {
        SavedResult::parse("rows", text, ResultFormat::Json).unwrap()
    }

    #[test]
    fn every_json_layout_holds_the_same_rows() {
        let array = json(r#"[{"a": "1", "b": null}, {"a": "2", "b": "x"}]"#);
        let lines = json("{\"a\": \"1\", \"b\": null}\n\n{\"a\": \"2\", \"b\": \"x\"}\n");
        let api = json(
            r#"{"schema": {"fields": [{"name": "a"}, {"name": "b"}]},
                "rows": [{"f": [{"v": "1"}, {"v": null}]}, {"f": [{"v": "2"}, {"v": "x"}]}]}"#,
        );
        let named = json(r#"{"rows": [{"a": "1", "b": null}, {"a": "2", "b": "x"}]}"#);
        for other in [lines, api, named] {
            assert_eq!(other, array);
        }
        assert_eq!(json(r#"{"a": 1}"#).rows.len(), 1);
        for text in ["", "[1]", "{\"rows\": [{\"f\": [{\"v\": 1}]}]}", "no"] {
            let read = SavedResult::parse("rows", text, ResultFormat::Json);
            assert!(!read.is_some_and(|r| !r.rows.is_empty()), "{text}");
        }
    }

    #[test]
    fn a_missing_count_is_not_a_null() {
        let sql = "SELECT 'summary' AS kind, COUNT(*) AS n, COUNT(DISTINCT IF(a, b, c)) AS nd, \
                   MAX(a) AS top, s.r AS r FROM s";
        let null = |column| !never_null(sql, column);
        assert!(!null("kind") && !null("n") && !null("nd"));
        assert!(null("top") && null("r"));
        let columns = ["kind", "n", "nd", "top", "r"].map(str::to_string);
        let whole = json(r#"{"kind": "summary", "n": 0, "nd": 0, "top": null, "r": null}"#);
        assert_eq!(whole.answers(sql, &columns), Some(true));
        let short = json(r#"{"kind": "summary", "n": 0, "nd": 0}"#);
        assert_eq!(short.answers(sql, &columns), Some(false));
        let no_count = json(r#"{"kind": "summary", "n": 0, "top": 1, "r": 1}"#);
        assert_eq!(no_count.answers(sql, &columns), None);
        // a CSV has every column, so a missing one is another query's
        let csv = SavedResult::parse("rows", "kind,n,nd\nsummary,0,0\n", ResultFormat::Csv);
        assert_eq!(csv.unwrap().answers(sql, &columns), None);
    }
}
