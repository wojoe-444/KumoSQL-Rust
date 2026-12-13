//! Typed synthetic tables: column pools (simplest value first), seeded databases, conversion to
//! `kumosql_eval` tables and a strict, exact JSON encoding for fixtures.

use std::str::FromStr;

use chrono::{Datelike, NaiveDate};
use kumosql_eval::{Database, EvalType, Numeric, Table, Value};
use serde_json::{json, Map, Value as Json};

use super::rng::Rng;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Ty {
    Int,
    Float,
    Numeric,
    Str,
    Date,
    Bool,
}

impl Ty {
    pub fn sql(self) -> &'static str {
        match self {
            Ty::Int => "INT64",
            Ty::Float => "FLOAT64",
            Ty::Numeric => "NUMERIC",
            Ty::Str => "STRING",
            Ty::Date => "DATE",
            Ty::Bool => "BOOL",
        }
    }

    pub fn eval(self) -> EvalType {
        match self {
            Ty::Int => EvalType::Int64,
            Ty::Float => EvalType::Float64,
            Ty::Numeric => EvalType::Numeric,
            Ty::Str => EvalType::String,
            Ty::Date => EvalType::Date,
            Ty::Bool => EvalType::Bool,
        }
    }
}

/// `t`: the partitioned table. Two INT64 columns so comparisons between columns and joins exist.
pub const T_COLUMNS: [(&str, Ty); 7] = [
    ("i", Ty::Int),
    ("j", Ty::Int),
    ("f", Ty::Float),
    ("n", Ty::Numeric),
    ("s", Ty::Str),
    ("d", Ty::Date),
    ("b", Ty::Bool),
];

/// `u`: the right side of the `LEFT JOIN` source (`ON t.i = u.k`).
pub const U_COLUMNS: [(&str, Ty); 2] = [("k", Ty::Int), ("v", Ty::Str)];

pub fn columns_of(table: &str) -> &'static [(&'static str, Ty)] {
    match table {
        "t" => &T_COLUMNS,
        "u" => &U_COLUMNS,
        other => panic!("unknown synthetic table {other}"),
    }
}

pub const NUMERIC_MAX: &str = "99999999999999999999999999999.999999999";

pub fn numeric(text: &str) -> Value {
    Value::Numeric(Numeric::from_str(text).expect("numeric literal"))
}

pub fn date(y: i32, m: u32, d: u32) -> Value {
    Value::Date(NaiveDate::from_ymd_opt(y, m, d).expect("valid date"))
}

/// The finite domain of a column type, simplest first. The shrinker only moves a cell towards the front.
/// NULLs, NaN, infinities, signed zeros and type boundaries are all present.
pub fn pool(ty: Ty) -> Vec<Value> {
    match ty {
        Ty::Int => vec![
            Value::Int64(0),
            Value::Int64(1),
            Value::Null,
            Value::Int64(-1),
            Value::Int64(2),
            Value::Int64(i64::MAX),
            Value::Int64(i64::MIN),
            Value::Int64(9_007_199_254_740_993),
        ],
        Ty::Float => vec![
            Value::Float64(0.0),
            Value::Float64(1.5),
            Value::Null,
            Value::Float64(-0.0),
            Value::Float64(f64::NAN),
            Value::Float64(f64::INFINITY),
            Value::Float64(f64::NEG_INFINITY),
            Value::Float64(1e308),
            Value::Float64(9_007_199_254_740_992.0),
        ],
        Ty::Numeric => vec![
            numeric("0"),
            numeric("1.5"),
            Value::Null,
            numeric("-1.5"),
            numeric(NUMERIC_MAX),
            numeric(&format!("-{NUMERIC_MAX}")),
        ],
        Ty::Str => vec![
            Value::str(""),
            Value::str("a"),
            Value::Null,
            Value::str("A"),
            Value::str("a "),
            Value::str("1"),
            Value::str("2024-02-29"),
            Value::str("NaN"),
            Value::str("-0"),
        ],
        Ty::Date => vec![
            date(2000, 1, 1),
            Value::Null,
            date(1970, 1, 1),
            date(2024, 2, 29),
            date(1, 1, 1),
            date(9999, 12, 31),
        ],
        Ty::Bool => vec![Value::Bool(false), Value::Bool(true), Value::Null],
    }
}

/// Position of `v` in its pool (`None` for a value outside it).
pub fn pool_index(ty: Ty, v: &Value) -> Option<usize> {
    let key = kumosql_eval::group_key(v);
    let signed_zero = matches!(v, Value::Float64(x) if *x == 0.0 && x.is_sign_negative());
    pool(ty).iter().position(|p| {
        kumosql_eval::group_key(p) == key
            && signed_zero == matches!(p, Value::Float64(x) if *x == 0.0 && x.is_sign_negative())
    })
}

/// Rows of `t` and `u`. Values are kept exactly as generated; duplicates are deliberate.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Db {
    pub t: Vec<Vec<Value>>,
    pub u: Vec<Vec<Value>>,
}

impl Db {
    pub fn rows(&self, table: &str) -> &Vec<Vec<Value>> {
        match table {
            "t" => &self.t,
            "u" => &self.u,
            other => panic!("unknown synthetic table {other}"),
        }
    }

    pub fn rows_mut(&mut self, table: &str) -> &mut Vec<Vec<Value>> {
        match table {
            "t" => &mut self.t,
            "u" => &mut self.u,
            other => panic!("unknown synthetic table {other}"),
        }
    }

    pub fn total_rows(&self) -> usize {
        self.t.len() + self.u.len()
    }

    /// Seeded rows: up to `max_rows` in `t` (a quarter of them exact copies of an earlier row) and up to
    /// three in `u`. Cells favour the three simplest pool values so comparisons are often TRUE.
    pub fn generate(rng: &mut Rng, max_rows: usize) -> Db {
        let mut db = Db::default();
        for (table, limit) in [("t", max_rows), ("u", 3usize)] {
            let n = rng.below(limit + 1);
            let mut rows: Vec<Vec<Value>> = Vec::new();
            for _ in 0..n {
                if !rows.is_empty() && rng.percent(25) {
                    let copy = rows[rng.below(rows.len())].clone();
                    rows.push(copy);
                    continue;
                }
                let row = columns_of(table)
                    .iter()
                    .map(|(_, ty)| {
                        let p = pool(*ty);
                        let index = if rng.percent(55) {
                            rng.below(3.min(p.len()))
                        } else {
                            rng.below(p.len())
                        };
                        p[index].clone()
                    })
                    .collect();
                rows.push(row);
            }
            *db.rows_mut(table) = rows;
        }
        db
    }

    /// One row per pool position (every special value of every type appears), plus an exact duplicate of
    /// the first row; `u` holds keys 0, 1 and NULL.
    pub fn boundary() -> Db {
        let longest = T_COLUMNS
            .iter()
            .map(|(_, ty)| pool(*ty).len())
            .max()
            .unwrap();
        let mut t: Vec<Vec<Value>> = (0..longest)
            .map(|r| {
                T_COLUMNS
                    .iter()
                    .enumerate()
                    .map(|(c, (_, ty))| {
                        let p = pool(*ty);
                        p[(r + c) % p.len()].clone()
                    })
                    .collect()
            })
            .collect();
        t.push(t[0].clone());
        let u = vec![
            vec![Value::Int64(0), Value::str("a")],
            vec![Value::Int64(1), Value::Null],
            vec![Value::Null, Value::str("")],
        ];
        Db { t, u }
    }

    pub fn database(&self) -> Database {
        let table = |name: &str, rows: &Vec<Vec<Value>>| {
            Table::new(
                columns_of(name)
                    .iter()
                    .map(|(c, ty)| (c.to_string(), ty.eval()))
                    .collect(),
                rows.clone(),
            )
        };
        Database::with_tables([("t", table("t", &self.t)), ("u", table("u", &self.u))])
    }

    /// Any NaN stored in a FLOAT64 cell.
    pub fn has_nan(&self) -> bool {
        self.t
            .iter()
            .chain(&self.u)
            .flatten()
            .any(|v| matches!(v, Value::Float64(x) if x.is_nan()))
    }

    /// `{ "t": [ {column: value} ], "u": [...] }` with typed, exact cell encodings (see [`encode`]).
    pub fn to_json(&self) -> Json {
        let mut tables = Map::new();
        for table in ["t", "u"] {
            let rows: Vec<Json> = self
                .rows(table)
                .iter()
                .map(|row| {
                    let mut obj = Map::new();
                    for ((c, _), v) in columns_of(table).iter().zip(row) {
                        obj.insert(c.to_string(), encode(v));
                    }
                    Json::Object(obj)
                })
                .collect();
            tables.insert(table.to_string(), Json::Array(rows));
        }
        Json::Object(tables)
    }

    /// Strict inverse of [`Db::to_json`]: exactly the tables `t` and `u`, every column present, every cell
    /// of its column's type.
    pub fn from_json(json: &Json) -> Result<Db, String> {
        let obj = json.as_object().ok_or("tables must be an object")?;
        for key in obj.keys() {
            if key != "t" && key != "u" {
                return Err(format!("unknown table {key}"));
            }
        }
        let mut db = Db::default();
        for table in ["t", "u"] {
            let rows = obj
                .get(table)
                .and_then(Json::as_array)
                .ok_or(format!("missing table {table}"))?;
            for (r, row) in rows.iter().enumerate() {
                let cells = row
                    .as_object()
                    .ok_or(format!("{table} row {r} is not an object"))?;
                if cells.len() != columns_of(table).len() {
                    return Err(format!("{table} row {r} has {} columns", cells.len()));
                }
                let mut out = Vec::new();
                for (c, ty) in columns_of(table) {
                    let cell = cells
                        .get(*c)
                        .ok_or(format!("{table} row {r} misses column {c}"))?;
                    out.push(
                        decode(*ty, cell)
                            .map_err(|e| format!("{table} row {r} column {c}: {e}"))?,
                    );
                }
                db.rows_mut(table).push(out);
            }
        }
        Ok(db)
    }
}

/// Floats are strings (`"NaN"`, `"inf"`, `"-inf"`, `"-0.0"`, Rust's round-trip text) so nothing is lost;
/// NUMERIC and DATE are strings; INT64 stays an exact JSON integer.
pub fn encode(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Bool(b) => json!(b),
        Value::Int64(i) => json!(i),
        Value::Float64(f) => json!(float_text(*f)),
        Value::Numeric(n) => json!(n.to_string()),
        Value::String(s) => json!(s),
        Value::Date(d) => json!(d.format("%Y-%m-%d").to_string()),
        other => json!(format!("unsupported:{other:?}")),
    }
}

pub fn float_text(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f == f64::INFINITY {
        "inf".into()
    } else if f == f64::NEG_INFINITY {
        "-inf".into()
    } else {
        format!("{f:?}")
    }
}

pub fn decode(ty: Ty, j: &Json) -> Result<Value, String> {
    if j.is_null() {
        return Ok(Value::Null);
    }
    let text = || {
        j.as_str()
            .ok_or_else(|| format!("expected a string for {}", ty.sql()))
    };
    Ok(match ty {
        Ty::Int => Value::Int64(j.as_i64().ok_or("expected an integer")?),
        Ty::Bool => Value::Bool(j.as_bool().ok_or("expected a boolean")?),
        Ty::Float => Value::Float64(text()?.parse::<f64>().map_err(|e| e.to_string())?),
        Ty::Numeric => Value::Numeric(Numeric::from_str(text()?)?),
        Ty::Str => Value::str(text()?),
        Ty::Date => {
            Value::Date(NaiveDate::parse_from_str(text()?, "%Y-%m-%d").map_err(|e| e.to_string())?)
        }
    })
}

/// The SQL literal of a pool value of type `ty` (typed NULL, special floats through `CAST`).
pub fn literal_sql(ty: Ty, v: &Value) -> String {
    match v {
        Value::Null => format!("CAST(NULL AS {})", ty.sql()),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Int64(i) if *i < 0 => format!("({i})"),
        Value::Int64(i) => i.to_string(),
        Value::Float64(f) if !f.is_finite() || (*f == 0.0 && f.is_sign_negative()) => {
            format!("CAST('{}' AS FLOAT64)", float_text(*f))
        }
        Value::Float64(f) => float_text(*f),
        Value::Numeric(n) => format!("NUMERIC '{n}'"),
        Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
        Value::Date(d) => format!("DATE '{:04}-{:02}-{:02}'", d.year(), d.month(), d.day()),
        other => panic!("no literal for {other:?}"),
    }
}

/// Is `v` a boundary value of its type (INT64 limits, 2^53 + 1, NUMERIC limits, 1e308, the first and last DATE)?
pub fn is_boundary(v: &Value) -> bool {
    match v {
        Value::Int64(i) => *i == i64::MAX || *i == i64::MIN || *i == 9_007_199_254_740_993,
        Value::Float64(f) => *f == 1e308 || *f == 9_007_199_254_740_992.0,
        Value::Numeric(n) => n.to_string().trim_start_matches('-') == NUMERIC_MAX,
        Value::Date(d) => d.year() == 1 || d.year() == 9999,
        _ => false,
    }
}

/// NaN, an infinity or a negative zero.
pub fn is_float_special(v: &Value) -> bool {
    matches!(v, Value::Float64(f) if !f.is_finite() || (*f == 0.0 && f.is_sign_negative()))
}
