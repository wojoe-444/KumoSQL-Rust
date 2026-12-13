//! Reads the input of `to_sqlx`: SQL text, or SQL wrapped in JSON, as an ordered list of units.
//!
//! Accepted inputs, in the order they are told apart:
//!
//! * **Plain SQL** (anything that does not start like JSON, including `{{ ... }}`, `{% ... %}`
//!   and `{# ... #}` templates): one unit, the text unchanged.
//! * **JSON** (one document) or **JSON lines** (one document per non-blank line). Inside it:
//!   * a string is SQL; an array is read element by element;
//!   * a BigQuery job resource (`jobs.get`, or an element of `jobs.list` / `bq ls -j`), read
//!     from `configuration.query`; `{"jobs": [...]}` is read job by job. Load, copy and extract
//!     jobs carry no SQL and are passed over;
//!   * an `INFORMATION_SCHEMA.JOBS` row (`query`, `destination_table`, `statement_type`,
//!     `job_type`, `parent_job_id`, ...), also as `{"rows": [...]}` and as `getQueryResults`
//!     rows (`{"schema": {...}, "rows": [{"f": [{"v": ...}]}]}`). Non-query jobs are passed over;
//!   * a workbook: `{"cells" | "statements" | "queries": [...]}`, Jupyter notebooks included.
//!     An item is a string or an object with `sql`, `query`, `statement`, `source`, `text`,
//!     `code` or `content` (a string or a list of lines), and optionally `destination` /
//!     `destination_table` / `destinationTable` and `write_disposition` / `writeDisposition`.
//!     Markdown, text, raw and chart cells are passed over. In a notebook whose kernel is not
//!     SQL (Python, say), only `%%bigquery` / `%%bq` / `%%sql` cells are SQL; the magic line is
//!     blanked so line numbers hold.
//!
//! Units keep input order. A child job (a statement of a script) is left out when its parent
//! job is in the input too, since the parent's text already holds the statement.
//!
//! A destination table is kept only where converting it to a table that is replaced on each run
//! keeps the meaning: a single query with an explicit `WRITE_TRUNCATE`. Anonymous result tables
//! (`_<hash>.anon...`) are ignored. Everything else that names a table is rejected rather than
//! guessed at: `WRITE_APPEND` (it matches columns by name and may widen the schema, which a plain
//! `INSERT` does not do, so no `INSERT` is emitted), `WRITE_EMPTY` or no disposition, a partition
//! decorator (`table$20240101` replaces one partition, not the table), partitioning, clustering,
//! encryption or schema-update options a unit cannot carry, and job-history rows, which do not
//! record the disposition. Jobs that use legacy SQL, query parameters or a default dataset are
//! rejected as well, because the SQL alone would not mean what the job ran.
//!
//! Errors name a position (`input.jobs[3]`, `line 7`) and never quote SQL, table names, job ids
//! or other values from the input.

use std::collections::HashSet;

use serde_json::{Map, Value};

/// One piece of SQL, in input order, with the table a query's result replaces, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unit {
    pub sql: String,
    /// `[project, dataset, table]` or `[dataset, table]`; only for a query with an explicit
    /// `WRITE_TRUNCATE` destination. The caller should still check the SQL is one query.
    pub destination: Option<Vec<String>>,
}

pub(super) fn decode(input: &str) -> Result<Vec<Unit>, String> {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    let head = text.trim_start();
    if head.is_empty() {
        return Err("input is empty".to_string());
    }
    if head.starts_with('"') {
        if let Ok(Value::String(sql)) = serde_json::from_str::<Value>(text) {
            return finish(vec![plain(&sql)]);
        }
        return Ok(vec![unit(text.to_string(), None)]);
    }
    if !looks_like_json(head) {
        return Ok(vec![unit(text.to_string(), None)]);
    }
    let mut pending = Vec::new();
    match serde_json::from_str::<Value>(text) {
        Ok(value) => collect(&value, "input", Ctx::default(), &mut pending)?,
        Err(whole) => {
            let lines = json_lines(text).ok_or_else(|| json_error(&whole))?;
            for (number, value) in lines {
                collect(
                    &value,
                    &format!("line {number}"),
                    Ctx::default(),
                    &mut pending,
                )?;
            }
        }
    }
    finish(pending)
}

fn unit(sql: String, destination: Option<Vec<String>>) -> Unit {
    Unit { sql, destination }
}

fn looks_like_json(head: &str) -> bool {
    let mut chars = head.chars();
    match chars.next() {
        Some('[') => true,
        Some('{') => !matches!(chars.next(), Some('{' | '%' | '#')),
        _ => false,
    }
}

/// Every non-blank line parses on its own, and there are at least two of them.
fn json_lines(text: &str) -> Option<Vec<(usize, Value)>> {
    let mut out = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        out.push((index + 1, serde_json::from_str::<Value>(line).ok()?));
    }
    (out.len() > 1).then_some(out)
}

fn json_error(error: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let what = match error.classify() {
        Category::Eof => "ends early",
        Category::Syntax => "has a syntax error",
        Category::Data | Category::Io => "cannot be read",
    };
    format!(
        "input looks like JSON but {what} at line {} column {} (JSON lines need one document per line)",
        error.line(),
        error.column()
    )
}

/// What a record became, kept apart until child jobs whose parent is present are dropped.
struct Pending {
    job_id: Option<String>,
    parent_job_id: Option<String>,
    outcome: Result<Option<Unit>, String>,
}

fn plain(sql: &str) -> Pending {
    Pending {
        job_id: None,
        parent_job_id: None,
        outcome: Ok((!sql.trim().is_empty()).then(|| unit(sql.to_string(), None))),
    }
}

fn finish(pending: Vec<Pending>) -> Result<Vec<Unit>, String> {
    let ids: HashSet<&str> = pending.iter().filter_map(|p| p.job_id.as_deref()).collect();
    let mut units = Vec::new();
    for p in &pending {
        if p.parent_job_id
            .as_deref()
            .is_some_and(|parent| ids.contains(parent))
        {
            continue;
        }
        if let Some(u) = p.outcome.clone()? {
            units.push(u);
        }
    }
    if units.is_empty() {
        return Err("input holds no SQL".to_string());
    }
    Ok(units)
}

#[derive(Clone, Copy, Default)]
struct Ctx {
    /// Code cells are SQL only behind a SQL cell magic (a notebook whose kernel is not SQL).
    magic_only: bool,
}

const WORKBOOK_KEYS: [&str; 3] = ["cells", "statements", "queries"];
const SQL_KEYS: [&str; 7] = [
    "sql",
    "query",
    "statement",
    "source",
    "text",
    "code",
    "content",
];
const HISTORY_KEYS: [&str; 7] = [
    "job_id",
    "job_type",
    "statement_type",
    "destination_table",
    "parent_job_id",
    "creation_time",
    "state",
];

fn collect(value: &Value, path: &str, ctx: Ctx, out: &mut Vec<Pending>) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::String(sql) => {
            out.push(plain(sql));
            Ok(())
        }
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                collect(item, &format!("{path}[{i}]"), ctx, out)?;
            }
            Ok(())
        }
        Value::Object(o) => collect_object(o, path, ctx, out),
        Value::Bool(_) | Value::Number(_) => Err(format!("{path}: expected SQL text or an object")),
    }
}

fn collect_object(
    o: &Map<String, Value>,
    path: &str,
    ctx: Ctx,
    out: &mut Vec<Pending>,
) -> Result<(), String> {
    if o.contains_key("configuration") || o.contains_key("jobReference") {
        out.push(rest_job(o, path));
        return Ok(());
    }
    if let Some(jobs) = o.get("jobs") {
        let Value::Array(jobs) = jobs else {
            return Err(format!("{path}.jobs: expected a list of jobs"));
        };
        for (i, job) in jobs.iter().enumerate() {
            let at = format!("{path}.jobs[{i}]");
            match job {
                Value::Object(job) => out.push(rest_job(job, &at)),
                _ => return Err(format!("{at}: expected a job object")),
            }
        }
        return Ok(());
    }
    if let Some(rows) = o.get("rows") {
        let Value::Array(rows) = rows else {
            return Err(format!("{path}.rows: expected a list of rows"));
        };
        let fields = o.get("schema").and_then(|s| s.get("fields"));
        for (i, row) in rows.iter().enumerate() {
            let at = format!("{path}.rows[{i}]");
            let row = match (row.get("f"), fields) {
                (Some(_), Some(fields)) => fv_row(row, fields, &at)?,
                (Some(_), None) => return Err(format!("{at}: rows in f/v form need the schema")),
                (None, _) => row.clone(),
            };
            match &row {
                Value::Object(r) if is_history(r) => out.push(history_row(r, &at)),
                _ => collect(&row, &at, ctx, out)?,
            }
        }
        return Ok(());
    }
    if let Some((key, items)) = WORKBOOK_KEYS
        .iter()
        .find_map(|k| o.get(*k).map(|v| (*k, v)))
    {
        let Value::Array(items) = items else {
            return Err(format!("{path}.{key}: expected a list"));
        };
        let ctx = Ctx {
            magic_only: ctx.magic_only || non_sql_kernel(o),
        };
        let start = out.len();
        for (i, item) in items.iter().enumerate() {
            let at = format!("{path}.{key}[{i}]");
            match item {
                Value::Object(item) => out.push(workbook_item(item, &at, ctx)),
                Value::String(_) | Value::Array(_) | Value::Null => collect(item, &at, ctx, out)?,
                _ => return Err(format!("{at}: expected SQL text or an object")),
            }
        }
        let cells: Vec<_> = out[start..]
            .iter()
            .filter_map(|record| record.outcome.as_ref().ok()?.as_ref())
            .collect();
        if cells.len() > 1 && cells.iter().any(|cell| needs_script_scope(&cell.sql)) {
            if cells.iter().any(|cell| cell.destination.is_some()) {
                return Err(format!(
                    "{path}: cannot combine shared script state with job destinations"
                ));
            }
            let mut script = String::new();
            for record in out.drain(start..) {
                if let Some(cell) = record.outcome? {
                    script.push_str(&cell.sql);
                    if !kumosql_sql::tokenize(&cell.sql)
                        .ok()
                        .and_then(|tokens| tokens.last().map(|token| token.text == ";"))
                        .unwrap_or(false)
                    {
                        script.push_str("\n;");
                    }
                    script.push('\n');
                }
            }
            out.push(plain(&script));
        }
        return Ok(());
    }
    if is_history(o) {
        out.push(history_row(o, path));
        return Ok(());
    }
    if SQL_KEYS.iter().any(|k| o.contains_key(*k)) {
        out.push(workbook_item(o, path, ctx));
        return Ok(());
    }
    Err(format!(
        "{path}: object holds no SQL; expected a BigQuery job, an INFORMATION_SCHEMA.JOBS row, \
         a workbook (cells, statements or queries) or an object with a sql or query field"
    ))
}

fn needs_script_scope(sql: &str) -> bool {
    kumosql_sql::tokenize(sql).is_ok_and(|tokens| {
        tokens.split(|token| token.text == ";").any(|statement| {
            statement.first().is_some_and(|head| {
                matches!(
                    head.upper().as_str(),
                    "DECLARE" | "BEGIN" | "SET" | "IF" | "FOR" | "LOOP" | "WHILE" | "REPEAT"
                ) || (head.is_keyword("CREATE")
                    && statement
                        .iter()
                        .take(4)
                        .any(|token| token.is_keyword("TEMP") || token.is_keyword("TEMPORARY")))
            })
        })
    })
}

fn is_history(o: &Map<String, Value>) -> bool {
    HISTORY_KEYS.iter().any(|k| o.contains_key(*k))
}

fn text<'a>(o: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    o.get(key).and_then(Value::as_str)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn present(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(_) => true,
    }
}

/// A BigQuery job resource (REST `Job`).
fn rest_job(o: &Map<String, Value>, path: &str) -> Pending {
    let job_id = o
        .get("jobReference")
        .and_then(|r| r.get("jobId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let stats = o.get("statistics");
    let parent_job_id = stats
        .and_then(|s| s.get("parentJobId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let statement_type = stats
        .and_then(|s| s.get("query"))
        .and_then(|q| q.get("statementType"))
        .and_then(Value::as_str);
    Pending {
        outcome: rest_outcome(o, path, statement_type),
        job_id,
        parent_job_id,
    }
}

fn rest_outcome(
    o: &Map<String, Value>,
    path: &str,
    statement_type: Option<&str>,
) -> Result<Option<Unit>, String> {
    let Some(Value::Object(cfg)) = o.get("configuration") else {
        return Err(format!(
            "{path}: job has no configuration; list jobs with the full projection"
        ));
    };
    let Some(query) = cfg.get("query") else {
        let other = ["load", "copy", "extract"]
            .iter()
            .any(|k| cfg.contains_key(*k))
            || text(cfg, "jobType").is_some_and(|t| !t.eq_ignore_ascii_case("QUERY"));
        return if other {
            Ok(None)
        } else {
            Err(format!("{path}: query job has no query configuration"))
        };
    };
    let Value::Object(q) = query else {
        return Err(format!("{path}: configuration.query is not an object"));
    };
    let sql = match q.get("query") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        _ => return Err(format!("{path}: query job has no query text")),
    };
    if truthy(q.get("useLegacySql")) {
        return Err(format!(
            "{path}: job uses legacy SQL, which cannot be converted"
        ));
    }
    if present(q.get("queryParameters")) {
        return Err(format!(
            "{path}: job uses query parameters, which a converted file cannot supply"
        ));
    }
    if present(q.get("defaultDataset")) {
        return Err(format!(
            "{path}: job sets a default dataset, so its unqualified table names would change \
             meaning; qualify them in the SQL first"
        ));
    }
    let destination = match q.get("destinationTable") {
        Some(v) => table_parts(v, path)?,
        None => None,
    };
    let options = [
        "timePartitioning",
        "rangePartitioning",
        "clustering",
        "destinationEncryptionConfiguration",
        "schemaUpdateOptions",
    ]
    .iter()
    .any(|k| present(q.get(*k)));
    let disposition = q.get("writeDisposition").and_then(Value::as_str);
    resolve(
        path,
        sql,
        statement_type,
        destination,
        Disposition::Given(disposition),
        options,
    )
    .map(Some)
}

/// An `INFORMATION_SCHEMA.JOBS` row.
fn history_row(o: &Map<String, Value>, path: &str) -> Pending {
    let job_id = text(o, "job_id").map(str::to_string);
    let parent_job_id = text(o, "parent_job_id").map(str::to_string);
    let outcome = (|| {
        if text(o, "job_type").is_some_and(|t| !t.eq_ignore_ascii_case("QUERY")) {
            return Ok(None);
        }
        let sql = match o.get("query") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
            _ => return Err(format!("{path}: job row has no query text")),
        };
        let destination = match o.get("destination_table") {
            Some(v) => table_parts(v, path)?,
            None => None,
        };
        resolve(
            path,
            sql,
            text(o, "statement_type"),
            destination,
            Disposition::Unrecorded,
            false,
        )
        .map(Some)
    })();
    Pending {
        job_id,
        parent_job_id,
        outcome,
    }
}

const SKIPPED_CELLS: [&str; 10] = [
    "markdown",
    "md",
    "text",
    "raw",
    "chart",
    "visualization",
    "image",
    "heading",
    "comment",
    "note",
];
const SQL_LANGUAGES: [&str; 6] = ["sql", "bigquery", "googlesql", "standardsql", "bq", "bqsql"];

fn non_sql_kernel(o: &Map<String, Value>) -> bool {
    let Some(meta) = o.get("metadata") else {
        return false;
    };
    let language = meta
        .get("language_info")
        .and_then(|l| l.get("name"))
        .or_else(|| meta.get("kernelspec").and_then(|k| k.get("language")))
        .or_else(|| meta.get("kernelspec").and_then(|k| k.get("name")))
        .and_then(Value::as_str);
    language.is_some_and(|l| {
        let l = l.to_ascii_lowercase();
        !SQL_LANGUAGES.iter().any(|s| l == *s)
    })
}

/// A workbook cell, statement or query; also a lone `{"sql": ...}` object.
fn workbook_item(o: &Map<String, Value>, path: &str, ctx: Ctx) -> Pending {
    let skip = || Pending {
        job_id: None,
        parent_job_id: None,
        outcome: Ok(None),
    };
    for key in ["cell_type", "type", "kind"] {
        if text(o, key).is_some_and(|t| SKIPPED_CELLS.iter().any(|s| t.eq_ignore_ascii_case(s))) {
            return skip();
        }
    }
    if text(o, "language").is_some_and(|l| {
        let l = l.to_ascii_lowercase();
        !SQL_LANGUAGES.iter().any(|s| l == *s)
    }) {
        return skip();
    }
    let outcome = (|| {
        let Some(raw) = SQL_KEYS.iter().find_map(|k| o.get(*k)) else {
            return Err(format!("{path}: item has no SQL field"));
        };
        let sql = match raw {
            Value::String(s) => s.clone(),
            Value::Array(lines) => {
                let mut joined = String::new();
                for line in lines {
                    let Value::String(line) = line else {
                        return Err(format!("{path}: SQL lines must be strings"));
                    };
                    joined.push_str(line);
                }
                joined
            }
            Value::Null => String::new(),
            _ => return Err(format!("{path}: SQL field must be text")),
        };
        let sql = match strip_magic(&sql, path)? {
            Magic::Sql(sql) => sql,
            Magic::NotSql => return Ok(None),
            Magic::None if ctx.magic_only => return Ok(None),
            Magic::None => sql,
        };
        if sql.trim().is_empty() {
            return Ok(None);
        }
        let destination = match ["destination", "destination_table", "destinationTable"]
            .iter()
            .find_map(|k| o.get(*k))
        {
            Some(v) => table_parts(v, path)?,
            None => None,
        };
        let disposition = ["write_disposition", "writeDisposition"]
            .iter()
            .find_map(|k| text(o, k));
        resolve(
            path,
            sql,
            None,
            destination,
            Disposition::Given(disposition),
            false,
        )
        .map(Some)
    })();
    Pending {
        job_id: None,
        parent_job_id: None,
        outcome,
    }
}

enum Magic {
    None,
    NotSql,
    Sql(String),
}

/// A leading cell magic: `%%bigquery` / `%%bq` / `%%sql` are SQL (the line is blanked), any other
/// magic is not SQL.
fn strip_magic(sql: &str, path: &str) -> Result<Magic, String> {
    let start = sql.len() - sql.trim_start().len();
    let body = &sql[start..];
    if !body.starts_with('%') {
        return Ok(Magic::None);
    }
    let (line, rest) = body.split_once('\n').unwrap_or((body, ""));
    let mut words = line.split_whitespace();
    let name = words.next().unwrap_or("");
    if !["%%bigquery", "%%bq", "%%sql"].contains(&name) {
        return Ok(Magic::NotSql);
    }
    for word in words {
        let flag = word.split('=').next().unwrap_or("");
        if ["--destination_table", "--params", "--use_legacy_sql"].contains(&flag) {
            return Err(format!(
                "{path}: the {name} magic sets {flag}, which a converted file cannot carry"
            ));
        }
    }
    let newlines = sql[..start].matches('\n').count() + 1;
    Ok(Magic::Sql(format!("{}{rest}", "\n".repeat(newlines))))
}

/// How the write disposition is known.
enum Disposition<'a> {
    /// As the job or item states it (`None` when it states none).
    Given(Option<&'a str>),
    /// Job-history rows do not record it.
    Unrecorded,
}

fn resolve(
    path: &str,
    sql: String,
    statement_type: Option<&str>,
    destination: Option<Vec<String>>,
    disposition: Disposition<'_>,
    table_options: bool,
) -> Result<Unit, String> {
    let Some(destination) = destination.filter(|d| !anonymous(d)) else {
        return Ok(unit(sql, None));
    };
    let query = match statement_type {
        Some(t) if !t.trim().is_empty() => t.eq_ignore_ascii_case("SELECT"),
        _ => starts_query(&sql),
    };
    let given = match disposition {
        // The row's destination is the table its own DML or DDL names.
        Disposition::Unrecorded if !query => return Ok(unit(sql, None)),
        Disposition::Unrecorded => {
            return Err(format!(
                "{path}: query writes a destination table, but job-history rows do not record \
                 how (replace, append or write-if-empty); export the job with jobs.get or bq show \
                 -j instead"
            ))
        }
        Disposition::Given(given) => given,
    };
    if !query {
        return Err(format!(
            "{path}: names a destination table, but its SQL is not a single query"
        ));
    }
    if destination.last().is_some_and(|t| t.contains('$')) {
        return Err(format!(
            "{path}: destination is a partition decorator, which replaces one partition, not the \
             table"
        ));
    }
    match given.map(str::trim) {
        Some(d) if d.eq_ignore_ascii_case("WRITE_TRUNCATE") => {}
        Some(d) if d.eq_ignore_ascii_case("WRITE_APPEND") => {
            return Err(format!(
                "{path}: query appends to its destination table (WRITE_APPEND); appends match \
                 columns by name and may widen the schema, which an INSERT cannot reproduce \
                 without the table's schema; rewrite it as an INSERT with a column list"
            ))
        }
        Some(d) => {
            let shown = if d.len() <= 40 && d.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                d
            } else {
                "an unknown value"
            };
            return Err(format!(
                "{path}: write disposition {shown} cannot be converted; only WRITE_TRUNCATE \
                 replaces the table"
            ));
        }
        None => {
            return Err(format!(
                "{path}: query writes a destination table without an explicit write disposition \
                 (BigQuery then writes only to an empty table); only WRITE_TRUNCATE can be converted"
            ))
        }
    }
    if table_options {
        return Err(format!(
            "{path}: job sets partitioning, clustering, encryption or schema-update options for \
             its destination, which a converted file does not carry"
        ));
    }
    Ok(unit(sql, Some(destination)))
}

/// A query's anonymous result table: dataset `_<hash>`, table `anon...`.
fn anonymous(destination: &[String]) -> bool {
    let n = destination.len();
    n >= 2 && destination[n - 2].starts_with('_') && destination[n - 1].starts_with("anon")
}

/// Whether the first word, past comments, starts a query (`SELECT`, `WITH`, `FROM`, `(`).
fn starts_query(sql: &str) -> bool {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix("--").or_else(|| rest.strip_prefix('#')) {
            rest = r.split_once('\n').map_or("", |(_, after)| after);
        } else if let Some(r) = rest.strip_prefix("/*") {
            rest = r.split_once("*/").map_or("", |(_, after)| after);
        } else {
            break;
        }
    }
    if rest.starts_with('(') {
        return true;
    }
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    ["SELECT", "WITH", "FROM"]
        .iter()
        .any(|k| word.eq_ignore_ascii_case(k))
}

/// A table reference as an object (`projectId`/`project_id`/`project`, dataset, table), a dotted
/// name (backticks and the legacy `project:dataset.table` form allowed) or a list of parts.
fn table_parts(value: &Value, path: &str) -> Result<Option<Vec<String>>, String> {
    let unreadable = || format!("{path}: destination table name cannot be read");
    let parts: Vec<String> = match value {
        Value::Null => return Ok(None),
        Value::String(s) if s.trim().is_empty() => return Ok(None),
        Value::String(s) => split_name(s.trim()),
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(unreadable)?,
        Value::Object(o) if o.values().all(Value::is_null) => return Ok(None),
        Value::Object(o) => {
            let pick = |keys: [&str; 3]| keys.iter().find_map(|k| text(o, k)).map(str::to_string);
            let project = pick(["projectId", "project_id", "project"]);
            let dataset = pick(["datasetId", "dataset_id", "dataset"]);
            let table = pick(["tableId", "table_id", "table"]);
            match (dataset, table) {
                (Some(d), Some(t)) => project.into_iter().chain([d, t]).collect(),
                _ => return Err(unreadable()),
            }
        }
        _ => return Err(unreadable()),
    };
    let parts: Vec<String> = parts
        .into_iter()
        .map(|p| p.trim().trim_matches('`').trim().to_string())
        .collect();
    let valid = (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && !p.contains(['`', '\n', '\r']));
    if valid {
        Ok(Some(parts))
    } else {
        Err(unreadable())
    }
}

fn split_name(name: &str) -> Vec<String> {
    // Backticks may wrap the whole name or each part; they never hold a dot we must keep here.
    let name: String = name.chars().filter(|c| *c != '`').collect();
    if let Some((project, rest)) = name.rsplit_once(':') {
        if rest.matches('.').count() == 1 {
            let (dataset, table) = rest.split_once('.').unwrap_or((rest, ""));
            return vec![project.to_string(), dataset.to_string(), table.to_string()];
        }
    }
    let mut parts: Vec<String> = name.rsplitn(3, '.').map(str::to_string).collect();
    parts.reverse();
    parts
}

/// A `getQueryResults` row (`{"f": [{"v": ...}]}`) as an object keyed by the schema's field names.
fn fv_row(row: &Value, fields: &Value, path: &str) -> Result<Value, String> {
    let bad = || format!("{path}: row does not match its schema");
    let (Some(Value::Array(cells)), Value::Array(fields)) = (row.get("f"), fields) else {
        return Err(bad());
    };
    if cells.len() != fields.len() {
        return Err(bad());
    }
    let mut out = Map::new();
    for (cell, field) in cells.iter().zip(fields) {
        let name = field.get("name").and_then(Value::as_str).ok_or_else(bad)?;
        let v = cell.get("v").cloned().unwrap_or(Value::Null);
        let repeated = field
            .get("mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("REPEATED"));
        let nested = field.get("fields");
        let convert = |v: Value| -> Result<Value, String> {
            match (nested, &v) {
                (Some(nested), Value::Object(_)) => fv_row(&v, nested, path),
                _ => Ok(v),
            }
        };
        let v = match v {
            Value::Array(items) if repeated => Value::Array(
                items
                    .into_iter()
                    .map(|item| convert(item.get("v").cloned().unwrap_or(Value::Null)))
                    .collect::<Result<_, _>>()?,
            ),
            v => convert(v)?,
        };
        out.insert(name.to_string(), v);
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(input: &str) -> Vec<Unit> {
        decode(input).unwrap_or_else(|e| panic!("decode failed: {e}"))
    }

    fn err(input: &str) -> String {
        decode(input).expect_err("expected an error")
    }

    fn sql(units: &[Unit]) -> Vec<&str> {
        units.iter().map(|u| u.sql.as_str()).collect()
    }

    fn dest(parts: &[&str]) -> Option<Vec<String>> {
        Some(parts.iter().map(|p| p.to_string()).collect())
    }

    fn job(query: Value, statement_type: &str) -> Value {
        json!({
            "kind": "bigquery#job",
            "jobReference": {"projectId": "p", "jobId": "j1"},
            "configuration": {"query": query, "jobType": "QUERY"},
            "statistics": {"query": {"statementType": statement_type}},
        })
    }

    #[test]
    fn plain_sql_is_one_unit_unchanged() {
        let input = "\n-- note\nSELECT 1;\nSELECT 2\n";
        assert_eq!(ok(input), vec![unit(input.to_string(), None)]);
    }

    #[test]
    fn templates_and_bom_are_plain_sql() {
        assert_eq!(
            sql(&ok("{{ config() }}\nSELECT 1")),
            ["{{ config() }}\nSELECT 1"]
        );
        assert_eq!(sql(&ok("{% if x %}SELECT 1{% endif %}")).len(), 1);
        assert_eq!(sql(&ok("\u{feff}SELECT 1")), ["SELECT 1"]);
    }

    #[test]
    fn empty_input_and_json_without_sql_are_errors() {
        assert_eq!(err("  \n "), "input is empty");
        assert_eq!(err("[]"), "input holds no SQL");
        assert_eq!(
            err(r#"{"cells": [{"cell_type": "markdown", "source": "x"}]}"#),
            "input holds no SQL"
        );
    }

    #[test]
    fn json_string_and_arrays_keep_order() {
        assert_eq!(sql(&ok(r#""SELECT 1""#)), ["SELECT 1"]);
        assert_eq!(
            sql(&ok(
                r#"["SELECT 1", ["SELECT 2", "  "], {"sql": "SELECT 3"}]"#
            )),
            ["SELECT 1", "SELECT 2", "SELECT 3"]
        );
    }

    #[test]
    fn ndjson_reads_each_line_in_order() {
        let input = "{\"sql\": \"SELECT 1\"}\n\n{\"query\": \"SELECT 2\"}\n\"SELECT 3\"\n";
        assert_eq!(sql(&ok(input)), ["SELECT 1", "SELECT 2", "SELECT 3"]);
    }

    #[test]
    fn broken_json_reports_position_without_content() {
        let e = err("{\"sql\": \"SELECT secret_column FROM t\",}");
        assert!(e.contains("line 1 column"), "{e}");
        assert!(!e.contains("secret"), "{e}");
    }

    #[test]
    fn workbook_cells_statements_and_queries() {
        let input = json!({
            "cells": [
                {"cell_type": "markdown", "source": ["# Title\n"]},
                {"cell_type": "code", "source": ["SELECT 1\n", "FROM t"]},
                "SELECT 2",
                {"type": "chart", "sql": "SELECT 3"},
                {"type": "sql", "content": "SELECT 4"},
                {"language": "python", "code": "print(1)"},
                {"cell_type": "code", "source": []},
            ]
        });
        assert_eq!(
            sql(&ok(&input.to_string())),
            ["SELECT 1\nFROM t", "SELECT 2", "SELECT 4"]
        );
        assert_eq!(sql(&ok(r#"{"statements": ["SELECT 1"]}"#)), ["SELECT 1"]);
        assert_eq!(
            sql(&ok(r#"{"queries": [{"name": "a", "query": "SELECT 1"}]}"#)),
            ["SELECT 1"]
        );
    }

    #[test]
    fn python_notebook_reads_only_sql_magic_cells() {
        let input = json!({
            "metadata": {"kernelspec": {"name": "python3", "language": "python"}},
            "cells": [
                {"cell_type": "code", "source": "import pandas"},
                {"cell_type": "code", "source": ["%%bigquery df --project p\n", "SELECT 1"]},
                {"cell_type": "code", "source": "%%capture\nx = 1"},
                {"cell_type": "code", "source": "%%sql\nSELECT 2"},
            ]
        });
        assert_eq!(sql(&ok(&input.to_string())), ["\nSELECT 1", "\nSELECT 2"]);
        let bad = json!({"cells": [{"cell_type": "code", "source": "%%bigquery --destination_table d.t\nSELECT 1"}]});
        let e = err(&bad.to_string());
        assert!(
            e.contains("--destination_table") && e.contains("input.cells[0]"),
            "{e}"
        );
    }

    #[test]
    fn workbook_destination_needs_explicit_truncate() {
        let good = json!({"queries": [{"sql": "SELECT 1", "destination": "`p.d.t`", "write_disposition": "WRITE_TRUNCATE"}]});
        assert_eq!(
            ok(&good.to_string()),
            vec![unit("SELECT 1".into(), dest(&["p", "d", "t"]))]
        );
        let missing = json!({"queries": [{"sql": "SELECT 1", "destination": "d.t"}]});
        assert!(err(&missing.to_string()).contains("without an explicit write disposition"));
        let dml = json!({"queries": [{"sql": "INSERT d.t SELECT 1", "destination": "d.t", "write_disposition": "WRITE_TRUNCATE"}]});
        assert!(err(&dml.to_string()).contains("not a single query"));
        let odd = json!({"queries": [{"sql": "SELECT 1", "destination": "d.t", "writeDisposition": "secret value"}]});
        let e = err(&odd.to_string());
        assert!(
            e.contains("an unknown value") && !e.contains("secret"),
            "{e}"
        );
    }

    #[test]
    fn rest_job_truncate_keeps_destination() {
        let j = job(
            json!({
                "query": "-- c\nWITH a AS (SELECT 1) SELECT * FROM a",
                "destinationTable": {"projectId": "p", "datasetId": "d", "tableId": "t"},
                "writeDisposition": "WRITE_TRUNCATE",
                "createDisposition": "CREATE_IF_NEEDED",
                "useLegacySql": false,
            }),
            "SELECT",
        );
        let units = ok(&j.to_string());
        assert_eq!(units[0].destination, dest(&["p", "d", "t"]));
        assert!(units[0].sql.starts_with("-- c\n"));
    }

    #[test]
    fn rest_job_rejects_unsafe_writes() {
        let base = |extra: Value| {
            let mut q = json!({
                "query": "SELECT 1",
                "destinationTable": {"projectId": "p", "datasetId": "d", "tableId": "t"},
                "writeDisposition": "WRITE_TRUNCATE",
            });
            for (k, v) in extra.as_object().unwrap() {
                q[k] = v.clone();
            }
            job(q, "SELECT").to_string()
        };
        assert!(err(&base(json!({"writeDisposition": "WRITE_APPEND"}))).contains("WRITE_APPEND"));
        assert!(err(&base(json!({"writeDisposition": "WRITE_EMPTY"}))).contains("WRITE_EMPTY"));
        assert!(
            err(&base(json!({"writeDisposition": null}))).contains("explicit write disposition")
        );
        assert!(err(&base(json!({"destinationTable": {"projectId": "p", "datasetId": "d", "tableId": "t$20240101"}})))
            .contains("partition decorator"));
        assert!(err(&base(json!({"timePartitioning": {"type": "DAY"}}))).contains("partitioning"));
        assert!(err(&base(json!({"useLegacySql": true}))).contains("legacy SQL"));
        assert!(
            err(&base(json!({"queryParameters": [{"name": "x"}]}))).contains("query parameters")
        );
        assert!(
            err(&base(json!({"defaultDataset": {"datasetId": "d"}}))).contains("default dataset")
        );
        let e = err(&base(json!({"writeDisposition": "WRITE_APPEND"})));
        assert!(
            !e.contains("SELECT 1") && !e.contains("\"t\"") && !e.contains("j1"),
            "{e}"
        );
    }

    #[test]
    fn anonymous_results_and_non_query_jobs() {
        let list = json!({
            "kind": "bigquery#jobList",
            "jobs": [
                job(json!({
                    "query": "SELECT 1",
                    "destinationTable": {"projectId": "p", "datasetId": "_abc123", "tableId": "anon9f"},
                    "writeDisposition": "WRITE_TRUNCATE",
                }), "SELECT"),
                {"jobReference": {"jobId": "load"}, "configuration": {"load": {}, "jobType": "LOAD"}},
                job(json!({"query": "CREATE TABLE d.t AS SELECT 2"}), "CREATE_TABLE_AS_SELECT"),
            ]
        });
        assert_eq!(
            ok(&list.to_string()),
            vec![
                unit("SELECT 1".into(), None),
                unit("CREATE TABLE d.t AS SELECT 2".into(), None)
            ]
        );
        let minimal = json!({"jobs": [{"jobReference": {"jobId": "x"}}]});
        assert!(err(&minimal.to_string()).contains("input.jobs[0]: job has no configuration"));
    }

    #[test]
    fn history_rows_and_child_jobs() {
        let rows = json!([
            {"job_id": "s1", "job_type": "QUERY", "statement_type": "SCRIPT",
             "query": "INSERT d.t SELECT 1; SELECT 2", "parent_job_id": null, "destination_table": null},
            {"job_id": "c1", "job_type": "QUERY", "statement_type": "INSERT", "query": "INSERT d.t SELECT 1",
             "parent_job_id": "s1", "destination_table": {"project_id": "p", "dataset_id": "d", "table_id": "t"}},
            {"job_id": "c2", "job_type": "QUERY", "statement_type": "SELECT", "query": "SELECT 9",
             "parent_job_id": "missing", "destination_table": {"project_id": "p", "dataset_id": "_x", "table_id": "anon1"}},
            {"job_id": "u1", "job_type": "QUERY", "statement_type": "UPDATE", "query": "UPDATE d.t SET a = 1 WHERE TRUE",
             "destination_table": {"project_id": "p", "dataset_id": "d", "table_id": "t"}},
            {"job_id": "l1", "job_type": "LOAD", "query": null},
        ]);
        assert_eq!(
            ok(&rows.to_string()),
            vec![
                unit("INSERT d.t SELECT 1; SELECT 2".into(), None),
                unit("SELECT 9".into(), None),
                unit("UPDATE d.t SET a = 1 WHERE TRUE".into(), None),
            ]
        );
        let scheduled = json!({"rows": [{"job_id": "q", "statement_type": "SELECT", "query": "SELECT 1",
            "destination_table": {"project_id": "p", "dataset_id": "d", "table_id": "t"}}]});
        let e = err(&scheduled.to_string());
        assert!(
            e.starts_with("input.rows[0]:") && e.contains("do not record"),
            "{e}"
        );
    }

    #[test]
    fn child_job_rejection_is_moot_when_parent_present() {
        let rows = json!([
            {"job_id": "c", "parent_job_id": "s", "statement_type": "SELECT", "query": "SELECT 1",
             "destination_table": {"project_id": "p", "dataset_id": "d", "table_id": "t"}},
            {"job_id": "s", "statement_type": "SCRIPT", "query": "SELECT 1"},
        ]);
        assert_eq!(sql(&ok(&rows.to_string())), ["SELECT 1"]);
    }

    #[test]
    fn query_results_in_fv_form() {
        let input = json!({
            "kind": "bigquery#getQueryResultsResponse",
            "schema": {"fields": [
                {"name": "job_id", "type": "STRING"},
                {"name": "query", "type": "STRING"},
                {"name": "destination_table", "type": "RECORD", "fields": [
                    {"name": "project_id", "type": "STRING"},
                    {"name": "dataset_id", "type": "STRING"},
                    {"name": "table_id", "type": "STRING"},
                ]},
                {"name": "labels", "type": "RECORD", "mode": "REPEATED", "fields": [
                    {"name": "key", "type": "STRING"}, {"name": "value", "type": "STRING"},
                ]},
            ]},
            "rows": [
                {"f": [{"v": "a"}, {"v": "SELECT 1"},
                       {"v": {"f": [{"v": "p"}, {"v": "_h"}, {"v": "anon1"}]}},
                       {"v": [{"v": {"f": [{"v": "k"}, {"v": "v"}]}}]}]},
                {"f": [{"v": "b"}, {"v": "SELECT 2"}, {"v": null}, {"v": []}]},
            ]
        });
        assert_eq!(sql(&ok(&input.to_string())), ["SELECT 1", "SELECT 2"]);
        let no_schema = json!({"rows": [{"f": [{"v": "x"}]}]});
        assert!(err(&no_schema.to_string()).contains("need the schema"));
    }

    #[test]
    fn unknown_objects_are_rejected_without_content() {
        let e = err(r#"{"secret": "value"}"#);
        assert!(e.starts_with("input: object holds no SQL"), "{e}");
        assert!(!e.contains("secret") && !e.contains("value"), "{e}");
        assert!(err("[1]").contains("input[0]"));
    }

    #[test]
    fn table_names_in_every_form() {
        let p = "x";
        assert_eq!(
            table_parts(&json!("p.d.t"), p).unwrap(),
            dest(&["p", "d", "t"])
        );
        assert_eq!(
            table_parts(&json!("`p`.`d`.`t`"), p).unwrap(),
            dest(&["p", "d", "t"])
        );
        assert_eq!(
            table_parts(&json!("p:d.t"), p).unwrap(),
            dest(&["p", "d", "t"])
        );
        assert_eq!(
            table_parts(&json!("example.com:p.d.t"), p).unwrap(),
            dest(&["example.com:p", "d", "t"])
        );
        assert_eq!(
            table_parts(&json!("example.com:p:d.t"), p).unwrap(),
            dest(&["example.com:p", "d", "t"])
        );
        assert_eq!(table_parts(&json!("d.t"), p).unwrap(), dest(&["d", "t"]));
        assert_eq!(
            table_parts(&json!(["d", "t"]), p).unwrap(),
            dest(&["d", "t"])
        );
        assert_eq!(
            table_parts(&json!({"dataset": "d", "table": "t"}), p).unwrap(),
            dest(&["d", "t"])
        );
        assert_eq!(
            table_parts(
                &json!({"project_id": null, "dataset_id": null, "table_id": null}),
                p
            )
            .unwrap(),
            None
        );
        assert!(table_parts(&json!("t"), p).is_err());
        assert!(table_parts(&json!("a.b.c.d"), p).is_ok_and(|d| d == dest(&["a.b", "c", "d"])));
    }

    #[test]
    fn query_sniffing() {
        assert!(starts_query("/* x */ -- y\n# z\n  select 1"));
        assert!(starts_query("(SELECT 1)"));
        assert!(starts_query("FROM t |> SELECT a"));
        assert!(!starts_query("INSERT d.t SELECT 1"));
        assert!(!starts_query("SELECTED"));
        assert!(!starts_query("-- only a comment"));
    }
}
