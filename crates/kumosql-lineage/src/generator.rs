//! Random valid BigQuery scripts and source data, for checking lineage against the execution
//! oracle (`kumosql_eval::oracle`) and across surfaces.
//!
//! Scripts mix table creation and replacement, inserts, updates, deletes, merges, truncates,
//! cleanup drops, renames, conditionals and loops with DML, procedure calls, dynamic SQL,
//! exception handlers and transactions, over two source tables:
//! `p.ds.a(k INT64, x INT64, s STRING)` and `p.ds.b(k INT64, y INT64, t STRING)`, with default
//! project `p` and dataset `ds`.

use kumosql_eval::oracle::{SourceTable, V};

use crate::catalog::{Catalog, ColumnSchema};

/// A small deterministic random generator (xorshift).
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03 | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.next_u64() % 100 < percent
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Int,
    Str,
}

#[derive(Debug, Clone)]
struct GTable {
    /// The name as the script writes it.
    name: String,
    cols: Vec<(String, Ty)>,
    temp: bool,
}

/// The catalog of the generated scripts: the two source tables.
pub fn catalog() -> Catalog {
    Catalog::with_defaults(Some("p"), Some("ds"))
        .table_schema(
            "p.ds.a",
            vec![
                ColumnSchema::typed("k", "INT64"),
                ColumnSchema::typed("x", "INT64"),
                ColumnSchema::typed("s", "STRING"),
            ],
        )
        .table_schema(
            "p.ds.b",
            vec![
                ColumnSchema::typed("k", "INT64"),
                ColumnSchema::typed("y", "INT64"),
                ColumnSchema::typed("t", "STRING"),
            ],
        )
}

/// Random source data for the two tables.
pub fn dataset(seed: u64) -> Vec<SourceTable> {
    let mut r = Rng::new(seed ^ 0xA5A5_5A5A);
    // a third of the datasets draw from few values, so that joins and equalities often hold
    let dense = r.chance(33);
    let table = |key: &str, cols: [&str; 3], r: &mut Rng| {
        let n = if dense { r.below(7) } else { r.below(5) };
        let rows = (0..n)
            .map(|_| {
                let k = if r.chance(15) {
                    V::Null
                } else if dense {
                    V::Int(r.below(3) as i64)
                } else {
                    V::Int(r.below(10) as i64 - 3)
                };
                let x = if r.chance(15) {
                    V::Null
                } else if r.chance(4) {
                    V::Int(i64::MAX - 1)
                } else if dense {
                    V::Int(r.below(4) as i64)
                } else {
                    V::Int(r.below(13) as i64 - 4)
                };
                let s = if r.chance(15) {
                    V::Null
                } else {
                    V::Str(r.pick(&["1", "2", "a", "7", "-3"]).to_string())
                };
                vec![k, x, s]
            })
            .collect();
        SourceTable {
            key: key.to_string(),
            cols: cols.iter().map(|c| c.to_string()).collect(),
            rows,
        }
    };
    vec![
        table("p.ds.a", ["k", "x", "s"], &mut r),
        table("p.ds.b", ["k", "y", "t"], &mut r),
    ]
}

struct Gen {
    r: Rng,
    tables: Vec<GTable>,
    counter: usize,
    procs: Vec<(String, String)>,
    loops: usize,
    vars: Vec<String>,
}

/// A random valid script.
pub fn script(seed: u64) -> String {
    let mut g = Gen {
        r: Rng::new(seed),
        tables: Vec::new(),
        counter: 0,
        procs: Vec::new(),
        loops: 0,
        vars: Vec::new(),
    };
    let mut out: Vec<String> = Vec::new();
    // DECLAREs first, as BigQuery requires
    let nvars = g.r.below(3);
    for k in 0..nvars {
        let name = format!("v{k}");
        let init = match g.r.below(3) {
            0 => format!("{}", g.r.below(3)),
            1 => "(SELECT COUNT(*) FROM p.ds.a)".to_string(),
            _ => "(SELECT MAX(y) FROM p.ds.b)".to_string(),
        };
        out.push(format!("DECLARE {name} INT64 DEFAULT {init};"));
        g.vars.push(name);
    }
    out.push("DECLARE i INT64 DEFAULT 0;".to_string());
    if g.r.chance(40) {
        out.push("CREATE TEMP FUNCTION inc(n INT64) AS (n + 1);".to_string());
    }
    // a first table
    let first = g.create(true);
    out.push(first);
    let n = 3 + g.r.below(7);
    for _ in 0..n {
        let s = g.statement(0);
        out.push(s);
    }
    // cleanup drops of staging tables, sometimes
    if g.r.chance(50) && !g.tables.is_empty() {
        let k = g.r.below(g.tables.len());
        let t = g.tables.remove(k);
        out.push(format!("DROP TABLE {};", t.name));
    }
    out.join("\n")
}

impl Gen {
    fn fresh(&mut self, temp: bool) -> String {
        self.counter += 1;
        if temp {
            format!("tmp{}", self.counter)
        } else if self.r.chance(50) {
            format!("ds.t{}", self.counter)
        } else {
            format!("t{}", self.counter)
        }
    }

    fn int_lit(&mut self) -> String {
        format!("{}", self.r.below(4))
    }

    /// An INT64 expression over the columns `cols` (qualified as written).
    fn int_expr(&mut self, cols: &[(String, Ty)], depth: usize) -> String {
        let ints: Vec<String> = cols
            .iter()
            .filter(|c| c.1 == Ty::Int)
            .map(|c| c.0.clone())
            .collect();
        let leaf = |g: &mut Gen| -> String {
            if !ints.is_empty() && g.r.chance(70) {
                g.r.pick(&ints).clone()
            } else if !g.vars.is_empty() && g.r.chance(30) {
                g.r.pick(&g.vars.clone()).clone()
            } else {
                g.int_lit()
            }
        };
        if depth >= 2 {
            return leaf(self);
        }
        match self.r.below(9) {
            0..=2 => leaf(self),
            3 => format!("{} + {}", leaf(self), self.int_lit()),
            4 => format!(
                "CASE WHEN {} THEN {} ELSE {} END",
                self.bool_expr(cols, depth + 1),
                self.int_expr(cols, depth + 1),
                self.int_expr(cols, depth + 1)
            ),
            5 => format!(
                "IF({}, {}, {})",
                self.bool_expr(cols, depth + 1),
                self.int_expr(cols, depth + 1),
                self.int_expr(cols, depth + 1)
            ),
            6 => format!("COALESCE({}, {})", leaf(self), self.int_lit()),
            7 => "(SELECT MAX(x) FROM p.ds.a)".to_string(),
            _ => format!("{} * 2", leaf(self)),
        }
    }

    fn str_expr(&mut self, cols: &[(String, Ty)], depth: usize) -> String {
        let strs: Vec<String> = cols
            .iter()
            .filter(|c| c.1 == Ty::Str)
            .map(|c| c.0.clone())
            .collect();
        match self.r.below(4) {
            0 | 1 if !strs.is_empty() => self.r.pick(&strs).clone(),
            2 if depth < 2 => format!("CONCAT({}, 'z')", self.str_expr(cols, depth + 1)),
            3 => format!("CAST({} AS STRING)", self.int_expr(cols, depth + 1)),
            _ => format!("'{}'", self.r.pick(&["u", "v"])),
        }
    }

    fn bool_expr(&mut self, cols: &[(String, Ty)], depth: usize) -> String {
        match self.r.below(5) {
            0 => {
                let ints: Vec<String> = cols
                    .iter()
                    .filter(|c| c.1 == Ty::Int)
                    .map(|c| c.0.clone())
                    .collect();
                if ints.is_empty() {
                    "TRUE".to_string()
                } else {
                    format!("{} IS NULL", self.r.pick(&ints))
                }
            }
            1 if depth < 2 => format!(
                "{} AND {}",
                self.bool_expr(cols, depth + 1),
                self.bool_expr(cols, depth + 1)
            ),
            _ => {
                let op = *self.r.pick(&[">", "<", "=", ">="]);
                format!("{} {op} {}", self.int_expr(cols, depth + 1), self.int_lit())
            }
        }
    }

    fn expr_of(&mut self, ty: Ty, cols: &[(String, Ty)]) -> String {
        match ty {
            Ty::Int => self.int_expr(cols, 0),
            Ty::Str => self.str_expr(cols, 0),
        }
    }

    /// A query producing columns of the given types; returns its SQL.
    fn query(&mut self, types: &[Ty]) -> String {
        let a = vec![
            ("a.k".to_string(), Ty::Int),
            ("a.x".to_string(), Ty::Int),
            ("a.s".to_string(), Ty::Str),
        ];
        let b = vec![
            ("b.k".to_string(), Ty::Int),
            ("b.y".to_string(), Ty::Int),
            ("b.t".to_string(), Ty::Str),
        ];
        match self.r.below(6) {
            // from a source
            0 | 1 => {
                let (from, cols) = if self.r.chance(50) {
                    ("p.ds.a AS a", a)
                } else {
                    ("p.ds.b AS b", b)
                };
                let items: Vec<String> = types.iter().map(|t| self.expr_of(*t, &cols)).collect();
                let w = if self.r.chance(50) {
                    format!(" WHERE {}", self.bool_expr(&cols, 0))
                } else {
                    String::new()
                };
                format!("SELECT {} FROM {from}{w}", alias_items(&items))
            }
            // a join
            2 => {
                let mut cols = a.clone();
                cols.extend(b);
                let items: Vec<String> = types.iter().map(|t| self.expr_of(*t, &cols)).collect();
                let kind = if self.r.chance(50) {
                    "JOIN"
                } else {
                    "LEFT JOIN"
                };
                format!(
                    "SELECT {} FROM p.ds.a AS a {kind} p.ds.b AS b ON a.k = b.k",
                    alias_items(&items)
                )
            }
            // an aggregate
            3 => {
                let items: Vec<String> = types
                    .iter()
                    .enumerate()
                    .map(|(k, t)| match (k, t) {
                        (0, Ty::Int) => "a.k".to_string(),
                        (_, Ty::Int) => self
                            .r
                            .pick(&["SUM(a.x)", "COUNT(*)", "MAX(a.x)", "COUNT(a.s)"])
                            .to_string(),
                        (_, Ty::Str) => "MAX(a.s)".to_string(),
                    })
                    .collect();
                let group = if types.first() == Some(&Ty::Int) {
                    " GROUP BY a.k"
                } else {
                    ""
                };
                format!("SELECT {} FROM p.ds.a AS a{group}", alias_items(&items))
            }
            // from a table the script made
            4 if !self.tables.is_empty() => {
                let t = self.r.pick(&self.tables.clone()).clone();
                let cols: Vec<(String, Ty)> = t
                    .cols
                    .iter()
                    .map(|(n, ty)| (format!("z.{n}"), *ty))
                    .collect();
                let items: Vec<String> = types.iter().map(|ty| self.expr_of(*ty, &cols)).collect();
                let w = if self.r.chance(40) {
                    format!(" WHERE {}", self.bool_expr(&cols, 0))
                } else {
                    String::new()
                };
                format!("SELECT {} FROM {} AS z{w}", alias_items(&items), t.name)
            }
            // constants
            _ => {
                let items: Vec<String> = types.iter().map(|t| self.expr_of(*t, &[])).collect();
                format!("SELECT {}", alias_items(&items))
            }
        }
    }

    fn create(&mut self, top: bool) -> String {
        let temp = self.r.chance(35);
        let name = self.fresh(temp);
        let n = 2 + self.r.below(2);
        let mut types = vec![Ty::Int, Ty::Int];
        for _ in 2..n {
            types.push(if self.r.chance(50) { Ty::Int } else { Ty::Str });
        }
        let cols: Vec<(String, Ty)> = types
            .iter()
            .enumerate()
            .map(|(k, t)| (format!("c{}", k + 1), *t))
            .collect();
        let q = self.query(&types);
        let q = rename_items(&q, &cols);
        let temp_kw = if temp { "TEMP " } else { "" };
        let replace = if !temp && self.r.chance(30) {
            "OR REPLACE "
        } else {
            ""
        };
        let _ = top;
        self.tables.push(GTable {
            name: name.clone(),
            cols,
            temp,
        });
        format!("CREATE {replace}{temp_kw}TABLE {name} AS {q};")
    }

    fn pick_table(&mut self) -> Option<GTable> {
        if self.tables.is_empty() {
            None
        } else {
            Some(self.r.pick(&self.tables.clone()).clone())
        }
    }

    /// A DML statement on an existing table (schema unchanged).
    fn dml(&mut self) -> String {
        let Some(t) = self.pick_table() else {
            return "SELECT 1;".to_string();
        };
        let tcols: Vec<(String, Ty)> = t.cols.clone();
        match self.r.below(8) {
            0 | 1 => {
                // INSERT with a column list (others get NULL) or positional
                if self.r.chance(50) {
                    let types: Vec<Ty> = t.cols.iter().map(|c| c.1).collect();
                    format!("INSERT INTO {} {};", t.name, self.query(&types))
                } else {
                    let k = 1 + self.r.below(t.cols.len() - 1);
                    let names: Vec<String> = t.cols[..k].iter().map(|c| c.0.clone()).collect();
                    let types: Vec<Ty> = t.cols[..k].iter().map(|c| c.1).collect();
                    if self.r.chance(40) {
                        let vals: Vec<String> =
                            types.iter().map(|ty| self.expr_of(*ty, &[])).collect();
                        format!(
                            "INSERT INTO {} ({}) VALUES ({});",
                            t.name,
                            names.join(", "),
                            vals.join(", ")
                        )
                    } else {
                        format!(
                            "INSERT INTO {} ({}) {};",
                            t.name,
                            names.join(", "),
                            self.query(&types)
                        )
                    }
                }
            }
            2 => {
                let c = self.r.pick(&tcols).clone();
                let v = self.expr_of(c.1, &tcols);
                let w = if self.r.chance(70) {
                    format!(" WHERE {}", self.bool_expr(&tcols, 0))
                } else {
                    String::new()
                };
                format!("UPDATE {} SET {} = {v}{w};", t.name, c.0)
            }
            3 => {
                // UPDATE ... FROM
                let c = self.r.pick(&tcols).clone();
                let v = if c.1 == Ty::Int { "s.y" } else { "s.t" };
                format!(
                    "UPDATE {} AS o SET {} = {v} FROM p.ds.b AS s WHERE o.c1 = s.k;",
                    t.name, c.0
                )
            }
            4 => format!(
                "DELETE FROM {} WHERE {};",
                t.name,
                self.bool_expr(&tcols, 0)
            ),
            5 => {
                let c2 = &t.cols[1].0;
                let mut m = format!("MERGE {} AS o USING p.ds.b AS s ON o.c1 = s.k\n", t.name);
                if self.r.chance(50) {
                    m.push_str(&format!(
                        "WHEN MATCHED AND s.y > {} THEN UPDATE SET {c2} = s.y\n",
                        self.int_lit()
                    ));
                }
                m.push_str(&format!("WHEN MATCHED THEN UPDATE SET {c2} = s.y + 1\n"));
                m.push_str("WHEN NOT MATCHED THEN INSERT (c1, c2) VALUES (s.k, s.y)");
                if self.r.chance(40) {
                    m.push_str("\nWHEN NOT MATCHED BY SOURCE THEN DELETE");
                }
                m.push(';');
                m
            }
            6 => format!("TRUNCATE TABLE {};", t.name),
            _ => {
                // dynamic SQL from constants
                let ty = t.cols[0].1;
                let q = self.query(&[ty]);
                format!(
                    "EXECUTE IMMEDIATE FORMAT('INSERT INTO %s (c1) {}', '{}');",
                    q.replace('\'', "\\'"),
                    t.name
                )
            }
        }
    }

    fn statement(&mut self, depth: usize) -> String {
        let choice = self.r.below(if depth == 0 { 16 } else { 8 });
        match choice {
            0..=4 => self.dml(),
            5 => {
                let cond = if self.r.chance(50) {
                    format!(
                        "(SELECT COUNT(*) FROM p.ds.{}) > {}",
                        self.r.pick(&["a", "b"]),
                        self.r.below(3)
                    )
                } else if !self.vars.is_empty() {
                    format!("{} > {}", self.r.pick(&self.vars.clone()), self.r.below(3))
                } else {
                    "TRUE".to_string()
                };
                let a = self.statement(depth + 1);
                if self.r.chance(50) {
                    let b = self.statement(depth + 1);
                    format!("IF {cond} THEN\n  {a}\nELSE\n  {b}\nEND IF;")
                } else {
                    format!("IF {cond} THEN\n  {a}\nEND IF;")
                }
            }
            6 if self.loops == 0 => {
                self.loops += 1;
                let n = 1 + self.r.below(2);
                let body = self.dml();
                self.loops -= 1;
                format!("SET i = 0;\nWHILE i < {n} DO\n  {body}\n  SET i = i + 1;\nEND WHILE;")
            }
            7 => {
                let a = self.dml();
                let b = self.dml();
                if self.r.chance(50) {
                    format!("BEGIN\n  INSERT INTO {} (c1) SELECT CAST(s AS INT64) FROM p.ds.a;\n  {a}\nEXCEPTION WHEN ERROR THEN\n  {b}\nEND;", self.pick_int_table())
                } else {
                    let end = if self.r.chance(50) {
                        "COMMIT"
                    } else {
                        "ROLLBACK"
                    };
                    format!("BEGIN TRANSACTION;\n{a}\n{b}\n{end} TRANSACTION;")
                }
            }
            8 => self.create(false),
            9 => {
                // a procedure over a table that exists from now on
                let Some(t) = self.pick_table() else {
                    return self.dml();
                };
                if t.temp {
                    return self.dml();
                }
                self.counter += 1;
                let name = format!("ds.p{}", self.counter);
                let body = format!("INSERT INTO {} (c1) SELECT x + n FROM p.ds.a", t.name);
                self.procs.push((name.clone(), t.name.clone()));
                format!(
                    "CREATE PROCEDURE {name}(n INT64)\nBEGIN\n  {body};\nEND;\nCALL {name}({});",
                    self.int_lit()
                )
            }
            10 => {
                // replace a table with a new definition
                let Some(t) = self.pick_table() else {
                    return self.create(false);
                };
                let types: Vec<Ty> = t.cols.iter().map(|c| c.1).collect();
                let q = rename_items(&self.query(&types), &t.cols);
                let kw = if t.temp { "TEMP " } else { "" };
                format!("CREATE OR REPLACE {kw}TABLE {} AS {q};", t.name)
            }
            11 => {
                // drop and recreate (from something else)
                let Some(t) = self.pick_table() else {
                    return self.create(false);
                };
                let types: Vec<Ty> = t.cols.iter().map(|c| c.1).collect();
                let saved = self.tables.clone();
                self.tables.retain(|x| x.name != t.name);
                let q = rename_items(&self.query(&types), &t.cols);
                self.tables = saved;
                let kw = if t.temp { "TEMP " } else { "" };
                format!(
                    "DROP TABLE {};\nCREATE {kw}TABLE {} AS {q};",
                    t.name, t.name
                )
            }
            12 => {
                // add a column
                let Some(k) = (!self.tables.is_empty()).then(|| self.r.below(self.tables.len()))
                else {
                    return self.dml();
                };
                let n = self.tables[k].cols.len() + 1;
                let col = format!("c{n}");
                let def = if self.r.chance(50) { " DEFAULT 9" } else { "" };
                self.tables[k].cols.push((col.clone(), Ty::Int));
                format!(
                    "ALTER TABLE {} ADD COLUMN {col} INT64{def};",
                    self.tables[k].name
                )
            }
            13 => {
                // a cleanup drop of a table some other table was built from
                if self.tables.len() < 2 {
                    return self.dml();
                }
                let k = self.r.below(self.tables.len());
                let t = self.tables.remove(k);
                format!("DROP TABLE IF EXISTS {};", t.name)
            }
            14 => {
                let Some(t) = self.pick_table() else {
                    return self.dml();
                };
                if t.cols[0].1 != Ty::Int {
                    return self.dml();
                }
                format!(
                    "FOR r IN (SELECT k, y FROM p.ds.b WHERE y > {}) DO\n  INSERT INTO {} (c1) VALUES (r.y);\nEND FOR;",
                    self.int_lit(),
                    t.name
                )
            }
            _ => {
                if let Some((name, _)) = self.procs.first().cloned() {
                    let still = self
                        .tables
                        .iter()
                        .any(|t| self.procs.iter().any(|(_, tt)| *tt == t.name));
                    if still
                        && self.tables.iter().any(|t| {
                            Some(&t.name) == self.procs.iter().find(|p| p.0 == name).map(|p| &p.1)
                        })
                    {
                        return format!("CALL {name}({});", self.int_lit());
                    }
                }
                self.dml()
            }
        }
    }

    fn pick_int_table(&mut self) -> String {
        self.tables
            .first()
            .map(|t| t.name.clone())
            .unwrap_or_else(|| "p.ds.a".to_string())
    }
}

fn alias_items(items: &[String]) -> String {
    items
        .iter()
        .enumerate()
        .map(|(k, e)| format!("{e} AS c{}", k + 1))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Queries already name their columns `c1, c2, ...` in order.
fn rename_items(q: &str, _cols: &[(String, Ty)]) -> String {
    q.to_string()
}

/// What the oracle found for one script over many datasets.
#[derive(Debug, Default)]
pub struct OracleReport {
    /// Datasets on which the script completed.
    pub completed: usize,
    /// Datasets on which an uncaught error failed the job.
    pub failed: usize,
}

/// Check a lineage document against the execution oracle on `datasets` source datasets:
/// on every completed run every tag that reaches a column must be claimed (direct tags as
/// sources, indirect ones as conditions), and every claim must be reached on some run.
///
/// Every dataset of `seeds` is checked for soundness until `min` have run; after that the
/// check stops as soon as every claim has been reached.
pub fn check_against_oracle(
    sql: &str,
    doc: &crate::LineageDocument,
    seeds: impl IntoIterator<Item = u64>,
    min: usize,
) -> Result<OracleReport, String> {
    check(sql, doc, seeds, min, true)
}

/// Only the soundness half of [`check_against_oracle`], on every dataset of `seeds`: every tag
/// that reaches a column on a completed run is claimed, and every table and column the run
/// leaves is in the lineage.
pub fn check_soundness(
    sql: &str,
    doc: &crate::LineageDocument,
    seeds: impl IntoIterator<Item = u64>,
) -> Result<OracleReport, String> {
    check(sql, doc, seeds, usize::MAX, false)
}

fn check(
    sql: &str,
    doc: &crate::LineageDocument,
    seeds: impl IntoIterator<Item = u64>,
    min: usize,
    reach: bool,
) -> Result<OracleReport, String> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut report = OracleReport::default();
    // claims of every table that exists (or may) at the end
    let mut claims: BTreeMap<(String, String), (BTreeSet<String>, BTreeSet<String>)> =
        BTreeMap::new();
    let mut live_tables: BTreeSet<String> = BTreeSet::new();
    for t in &doc.tables {
        if t.state == "dropped" {
            continue;
        }
        live_tables.insert(t.table.clone());
        for c in &t.columns {
            claims.insert(
                (t.table.clone(), c.column.to_lowercase()),
                (
                    c.sources.iter().map(|s| s.origin.to_string()).collect(),
                    c.conditions.iter().map(|s| s.origin.to_string()).collect(),
                ),
            );
        }
    }
    let mut reached: BTreeMap<(String, String), (BTreeSet<String>, BTreeSet<String>)> =
        BTreeMap::new();
    let mut seen_tables: BTreeSet<String> = BTreeSet::new();
    for (n, seed) in seeds.into_iter().enumerate() {
        if n >= min && n % 16 == 0 && all_reached(&claims, &reached, &seen_tables, doc) {
            break;
        }
        let data = dataset(seed);
        match kumosql_eval::oracle::run(sql, "p", "ds", &data) {
            Err(kumosql_eval::oracle::OracleError::Unsupported(m)) => {
                return Err(format!("the oracle does not run this script: {m}"))
            }
            Ok(kumosql_eval::oracle::Outcome::Failed(_)) => report.failed += 1,
            Ok(kumosql_eval::oracle::Outcome::Completed(tables)) => {
                report.completed += 1;
                for (table, cols) in tables {
                    if !live_tables.contains(&table) {
                        return Err(format!(
                            "dataset {seed}: table {table} exists at the end but the lineage has no live entry for it"
                        ));
                    }
                    seen_tables.insert(table.clone());
                    for (col, r) in cols {
                        let key = (table.clone(), col.clone());
                        let Some((src, cond)) = claims.get(&key) else {
                            return Err(format!(
                                "dataset {seed}: column {table}.{col} is missing from the lineage"
                            ));
                        };
                        let extra_d: Vec<&String> =
                            r.d.iter().filter(|t| !src.contains(*t)).collect();
                        if !extra_d.is_empty() {
                            return Err(format!(
                                "dataset {seed}: {table}.{col} receives values from {extra_d:?}, not among the claimed sources {src:?}"
                            ));
                        }
                        let extra_i: Vec<&String> =
                            r.i.iter().filter(|t| !cond.contains(*t)).collect();
                        if !extra_i.is_empty() {
                            return Err(format!(
                                "dataset {seed}: {table}.{col} is decided by {extra_i:?}, not among the claimed conditions {cond:?}"
                            ));
                        }
                        let e = reached.entry(key).or_default();
                        e.0.extend(r.d);
                        e.1.extend(r.i);
                    }
                }
            }
        }
    }
    if report.completed == 0 {
        return Err("no dataset lets the script complete".to_string());
    }
    if !reach {
        return Ok(report);
    }
    for ((table, col), (src, cond)) in &claims {
        if !seen_tables.contains(table) {
            if table.starts_with("_session.")
                || doc.table(table).is_some_and(|t| t.state == "maybe_dropped")
            {
                continue;
            }
            return Err(format!(
                "table {table} is claimed to exist at the end but no run leaves it"
            ));
        }
        let got = reached
            .get(&(table.clone(), col.clone()))
            .cloned()
            .unwrap_or_default();
        let missing_d: Vec<&String> = src.iter().filter(|t| !got.0.contains(*t)).collect();
        if !missing_d.is_empty() {
            return Err(format!(
                "{table}.{col}: claimed sources {missing_d:?} are reached by no dataset (reached {:?})",
                got.0
            ));
        }
        let missing_i: Vec<&String> = cond.iter().filter(|t| !got.1.contains(*t)).collect();
        if !missing_i.is_empty() {
            return Err(format!(
                "{table}.{col}: claimed conditions {missing_i:?} are reached by no dataset (reached {:?})",
                got.1
            ));
        }
    }
    Ok(report)
}

/// Claimed or reached sources and conditions, by (table, column).
type TagsByColumn = std::collections::BTreeMap<
    (String, String),
    (
        std::collections::BTreeSet<String>,
        std::collections::BTreeSet<String>,
    ),
>;

fn all_reached(
    claims: &TagsByColumn,
    reached: &TagsByColumn,
    seen_tables: &std::collections::BTreeSet<String>,
    doc: &crate::LineageDocument,
) -> bool {
    claims.iter().all(|((table, col), (src, cond))| {
        if !seen_tables.contains(table) {
            return table.starts_with("_session.")
                || doc.table(table).is_some_and(|t| t.state == "maybe_dropped");
        }
        let Some(got) = reached.get(&(table.clone(), col.clone())) else {
            return src.is_empty() && cond.is_empty();
        };
        src.is_subset(&got.0) && cond.is_subset(&got.1)
    })
}
