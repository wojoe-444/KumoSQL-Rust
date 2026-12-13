//! SQLLogicTest files (the SQLite corpus): reader, setup replay into fixture tables, and the
//! sqllogictest driver's result rendering, sorting and hashing.
//!
//! The format: records separated by blank lines; `#` comments; `skipif <db>` / `onlyif <db>` lines
//! before a record; `statement ok|error` followed by SQL; `query <types> <sort> [label]` followed by
//! SQL, `----` and either one value per line or `N values hashing to <md5>`; `hash-threshold N`;
//! `halt`. Types are `I` (integer), `R` (real, printed `%.3f`) and `T` (text). NULL prints `NULL`, an
//! empty string `(empty)`, and control or non-ASCII characters in text print as `@`.

use std::collections::BTreeMap;

use kumosql_eval::{Database, EvalResult, EvalType, Table, Value};

/// How the expected values were sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    NoSort,
    RowSort,
    ValueSort,
}

/// The expected result of a query record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expected {
    Values(Vec<String>),
    Hash { count: usize, md5: String },
}

/// One record.
#[derive(Debug, Clone, PartialEq)]
pub enum Record {
    Statement {
        line: usize,
        sql: String,
        expect_error: bool,
        conditions: Vec<Condition>,
    },
    Query {
        line: usize,
        types: String,
        sort: SortMode,
        sql: String,
        expected: Expected,
        conditions: Vec<Condition>,
    },
    HashThreshold(usize),
    Halt,
}

/// `skipif db` (`only == false`) or `onlyif db` (`only == true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub only: bool,
    pub db: String,
}

/// Should a record with these conditions run when the expectations are SQLite's?
pub fn applies_to_sqlite(conditions: &[Condition]) -> bool {
    conditions.iter().all(|c| {
        let sqlite = c.db.eq_ignore_ascii_case("sqlite");
        if c.only {
            sqlite
        } else {
            !sqlite
        }
    })
}

/// Read a file's records. Unknown record kinds are an error, so a format change is noticed.
pub fn parse(text: &str) -> Result<Vec<Record>, String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut records = Vec::new();
    let mut i = 0;
    let mut conditions = Vec::new();
    while i < lines.len() {
        let line = lines[i].trim_end();
        if line.trim().is_empty() || line.starts_with('#') {
            i += 1;
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let start = i + 1;
        match words[0] {
            "skipif" | "onlyif" => {
                conditions.push(Condition {
                    only: words[0] == "onlyif",
                    db: words.get(1).unwrap_or(&"").to_string(),
                });
                i += 1;
            }
            "hash-threshold" => {
                let n = words
                    .get(1)
                    .and_then(|n| n.parse().ok())
                    .ok_or_else(|| format!("line {start}: bad hash-threshold"))?;
                records.push(Record::HashThreshold(n));
                i += 1;
            }
            "halt" => {
                records.push(Record::Halt);
                i += 1;
            }
            "statement" => {
                let expect_error = match words.get(1) {
                    Some(&"ok") => false,
                    Some(&"error") => true,
                    _ => return Err(format!("line {start}: bad statement record")),
                };
                i += 1;
                let mut sql = Vec::new();
                while i < lines.len() && !lines[i].trim().is_empty() {
                    sql.push(lines[i]);
                    i += 1;
                }
                records.push(Record::Statement {
                    line: start,
                    sql: sql.join("\n"),
                    expect_error,
                    conditions: std::mem::take(&mut conditions),
                });
            }
            "query" => {
                let types = words
                    .get(1)
                    .ok_or_else(|| format!("line {start}: query without types"))?
                    .to_string();
                let sort = match words.get(2).copied().unwrap_or("nosort") {
                    "nosort" => SortMode::NoSort,
                    "rowsort" => SortMode::RowSort,
                    "valuesort" => SortMode::ValueSort,
                    other => return Err(format!("line {start}: sort mode {other}")),
                };
                i += 1;
                let mut sql = Vec::new();
                while i < lines.len() && lines[i].trim_end() != "----" {
                    if lines[i].trim().is_empty() {
                        return Err(format!("line {start}: query without ----"));
                    }
                    sql.push(lines[i]);
                    i += 1;
                }
                i += 1;
                let mut values = Vec::new();
                while i < lines.len() && !lines[i].trim().is_empty() {
                    values.push(lines[i].trim_end().to_string());
                    i += 1;
                }
                let expected = match values.as_slice() {
                    [one] if one.contains(" values hashing to ") => {
                        let (count, md5) = one.split_once(" values hashing to ").unwrap();
                        Expected::Hash {
                            count: count
                                .trim()
                                .parse()
                                .map_err(|_| format!("line {start}: bad hash count"))?,
                            md5: md5.trim().to_string(),
                        }
                    }
                    _ => Expected::Values(values),
                };
                records.push(Record::Query {
                    line: start,
                    types,
                    sort,
                    sql: sql.join("\n"),
                    expected,
                    conditions: std::mem::take(&mut conditions),
                });
            }
            other => return Err(format!("line {start}: unknown record {other}")),
        }
    }
    Ok(records)
}

/// Tables built from `CREATE TABLE` and `INSERT ... VALUES` statements of literals, read by this module,
/// never by the engine under test. Other statements are refused.
#[derive(Debug, Default, Clone)]
pub struct Setup {
    tables: BTreeMap<String, Table>,
}

impl Setup {
    pub fn apply(&mut self, sql: &str) -> Result<(), String> {
        let text = sql.trim().trim_end_matches(';').trim();
        let upper = text.to_ascii_uppercase();
        if let Some(rest) = upper.strip_prefix("CREATE TABLE ") {
            let open = rest.find('(').ok_or("CREATE TABLE without columns")?;
            let name = rest[..open].trim().to_ascii_lowercase();
            let body = &text["CREATE TABLE ".len() + open + 1..text.rfind(')').ok_or("no )")?];
            let mut columns = Vec::new();
            for col in body.split(',') {
                let mut parts = col.split_whitespace();
                let cname = parts.next().ok_or("empty column")?.to_ascii_lowercase();
                let ty = parts.next().unwrap_or("").to_ascii_uppercase();
                let t = if ty.contains("INT") {
                    EvalType::Int64
                } else if ty.contains("CHAR") || ty.contains("TEXT") || ty.contains("CLOB") {
                    EvalType::String
                } else if ty.contains("REAL") || ty.contains("FLOA") || ty.contains("DOUB") {
                    EvalType::Float64
                } else {
                    return Err(format!("column type {ty} has no fixed GoogleSQL type"));
                };
                columns.push((cname, t));
            }
            self.tables.insert(name, Table::new(columns, Vec::new()));
            return Ok(());
        }
        if let Some(rest) = upper.strip_prefix("INSERT INTO ") {
            let values_at = rest.find("VALUES").ok_or("INSERT without VALUES")?;
            let head = &text["INSERT INTO ".len().."INSERT INTO ".len() + values_at];
            let (name, cols) = match head.find('(') {
                Some(p) => (
                    head[..p].trim().to_ascii_lowercase(),
                    Some(
                        head[p + 1..head.rfind(')').ok_or("no )")?]
                            .split(',')
                            .map(|c| c.trim().to_ascii_lowercase())
                            .collect::<Vec<_>>(),
                    ),
                ),
                None => (head.trim().to_ascii_lowercase(), None),
            };
            let tuple = text["INSERT INTO ".len() + values_at + "VALUES".len()..].trim();
            let inner = tuple
                .strip_prefix('(')
                .and_then(|t| t.strip_suffix(')'))
                .ok_or("one VALUES tuple expected")?;
            let literals = split_literals(inner)?;
            let table = self
                .tables
                .get_mut(&name)
                .ok_or_else(|| format!("INSERT into unknown table {name}"))?;
            let order: Vec<String> =
                cols.unwrap_or_else(|| table.columns.iter().map(|(n, _)| n.clone()).collect());
            if order.len() != literals.len() {
                return Err("column and value counts differ".into());
            }
            let mut row = vec![Value::Null; table.columns.len()];
            for (col, lit) in order.iter().zip(literals) {
                let position = table
                    .columns
                    .iter()
                    .position(|(n, _)| n == col)
                    .ok_or_else(|| format!("unknown column {col}"))?;
                row[position] = literal(&lit, &table.columns[position].1)?;
            }
            table.rows.push(row);
            return Ok(());
        }
        Err(format!(
            "statement not replayed: {}",
            text.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        ))
    }

    pub fn database(&self) -> Database {
        let mut db = Database::new();
        for (name, table) in &self.tables {
            db.add(name, table.clone());
        }
        db
    }
}

fn split_literals(text: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    for c in text.chars() {
        match c {
            '\'' => {
                in_string = !in_string;
                current.push(c);
            }
            ',' if !in_string => out.push(std::mem::take(&mut current).trim().to_string()),
            _ => current.push(c),
        }
    }
    if in_string {
        return Err("unterminated string".into());
    }
    out.push(current.trim().to_string());
    Ok(out)
}

fn literal(text: &str, ty: &EvalType) -> Result<Value, String> {
    if text.eq_ignore_ascii_case("null") {
        return Ok(Value::Null);
    }
    if let Some(s) = text.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) {
        return match ty {
            EvalType::String => Ok(Value::String(s.replace("''", "'"))),
            _ => Err(format!("text {text} in a {ty} column")),
        };
    }
    match ty {
        EvalType::Int64 => text
            .parse::<i64>()
            .map(Value::Int64)
            .map_err(|_| format!("{text} is not an integer")),
        EvalType::Float64 => text
            .parse::<f64>()
            .map(Value::Float64)
            .map_err(|_| format!("{text} is not a number")),
        _ => Err(format!("{text} in a {ty} column")),
    }
}

/// One value as the sqllogictest driver prints it for a column of `kind`.
pub fn render(value: &Value, kind: char) -> Result<String, String> {
    if value.is_null() {
        return Ok("NULL".into());
    }
    match kind {
        'I' => Ok(match value {
            Value::Int64(i) => i.to_string(),
            Value::Bool(b) => (*b as i64).to_string(),
            Value::String(s) => leading_integer(s).to_string(),
            other => match crate::values::number(other) {
                // sqlite3_column_int64 truncates toward zero.
                Some(f) if f.is_finite() => (f.trunc() as i64).to_string(),
                _ => return Err("value cannot print as an integer".into()),
            },
        }),
        'R' => match value {
            Value::String(_) => Err("text value in a real column".into()),
            other => crate::values::number(other)
                .map(|f| format!("{f:.3}"))
                .ok_or_else(|| "value cannot print as a real".into()),
        },
        'T' => Ok(match value {
            Value::String(s) if s.is_empty() => "(empty)".into(),
            Value::String(s) => s
                .chars()
                .map(|c| if (' '..='~').contains(&c) { c } else { '@' })
                .collect(),
            Value::Int64(i) => i.to_string(),
            other => return Err(format!("{other:?} as text is engine-specific")),
        }),
        other => Err(format!("unknown column kind {other}")),
    }
}

fn leading_integer(s: &str) -> i64 {
    let t = s.trim_start();
    let end = t
        .char_indices()
        .take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+')))
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    t[..end].parse().unwrap_or(0)
}

/// The printed values of `result` in the record's order, as the driver compares them.
pub fn printed(result: &EvalResult, types: &str, sort: SortMode) -> Result<Vec<String>, String> {
    let kinds: Vec<char> = types.chars().collect();
    if result.columns.len() != kinds.len() {
        return Err(format!(
            "{} columns, the record declares {}",
            result.columns.len(),
            kinds.len()
        ));
    }
    let mut rows: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .zip(&kinds)
                .map(|(v, k)| render(v, *k))
                .collect::<Result<Vec<_>, _>>()
        })
        .collect::<Result<_, _>>()?;
    match sort {
        SortMode::NoSort => Ok(rows.concat()),
        SortMode::RowSort => {
            rows.sort();
            Ok(rows.concat())
        }
        SortMode::ValueSort => {
            let mut values = rows.concat();
            values.sort();
            Ok(values)
        }
    }
}

/// Do the printed values match the record's expectation?
pub fn matches(values: &[String], expected: &Expected) -> bool {
    match expected {
        Expected::Values(v) => v.as_slice() == values,
        Expected::Hash { count, md5 } => {
            let mut text = String::new();
            for v in values {
                text.push_str(v);
                text.push('\n');
            }
            values.len() == *count && crate::md5::hex(text.as_bytes()) == *md5
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "statement ok\nCREATE TABLE t1(a INTEGER, b VARCHAR(10))\n\nstatement ok\nINSERT INTO t1(b,a) VALUES('x',1)\n\nstatement ok\nINSERT INTO t1 VALUES(2,NULL)\n\n# comment\nskipif mysql\nquery IT rowsort\nSELECT a, b FROM t1\n----\n1\nx\n2\nNULL\n\nquery I nosort\nSELECT a FROM t1 ORDER BY 1\n----\n2 values hashing to 6ddb4095eb719e2a9f0a3f95677d24e0\n";

    #[test]
    fn reads_records_and_replays_setup() {
        let records = parse(SAMPLE).unwrap();
        assert_eq!(records.len(), 5);
        let mut setup = Setup::default();
        for r in &records {
            if let Record::Statement { sql, .. } = r {
                setup.apply(sql).unwrap();
            }
        }
        let db = setup.database();
        let t = db.table("t1").unwrap();
        assert_eq!(t.rows[0], vec![Value::Int64(1), Value::String("x".into())]);
        assert_eq!(t.rows[1], vec![Value::Int64(2), Value::Null]);
        let Record::Query { conditions, .. } = &records[3] else {
            panic!()
        };
        assert!(applies_to_sqlite(conditions));
        let Record::Query { expected, .. } = &records[4] else {
            panic!()
        };
        // md5("1\n2\n")
        assert!(matches(&["1".into(), "2".into()], expected));
    }

    #[test]
    fn rendering_follows_the_driver() {
        assert_eq!(render(&Value::Float64(7.9), 'I').unwrap(), "7");
        assert_eq!(render(&Value::Float64(-7.9), 'I').unwrap(), "-7");
        assert_eq!(render(&Value::Int64(2), 'R').unwrap(), "2.000");
        assert_eq!(
            render(&Value::String(String::new()), 'T').unwrap(),
            "(empty)"
        );
        assert_eq!(render(&Value::Null, 'T').unwrap(), "NULL");
    }
}
