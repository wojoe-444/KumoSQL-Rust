//! Seeded synthetic databases for a challenge run.
//!
//! Everything here is deterministic: the same [`Bounds`] (seed included) and the same table
//! shapes give the same databases in the same order, so a database is identified by its index
//! and can be regenerated from a replay fixture. No data leaves the process and nothing is
//! read from disk.
//!
//! Each column type has a fixed **pool** of values. Earlier values are simpler, and the shrinker
//! prefers them. The pools hold the stress values of #303: NULL, NaN and both infinities, signed
//! zeros, integers around 2^53 and the INT64 bounds, NUMERIC bounds, case and trailing-space
//! string variants and calendar edges. Bags are generated with empty tables, duplicates, ties
//! and repeated key values (broken uniqueness).

use std::collections::BTreeSet;

use kumosql::eval::datetime::{parse_date, parse_datetime};
use kumosql::eval::{Database, EvalType, Table, Value};

/// The generator version recorded in replay fixtures. Bump it whenever a pool or the database
/// order changes, so an old fixture's `found_at` index is not misread.
pub const GENERATOR: &str = "proof-challenge-gen-1";

/// How much a run explores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub seed: u64,
    /// Rows per table in random databases.
    pub max_rows_per_table: usize,
    /// Databases per challenged pair, conforming repairs included.
    pub max_databases: usize,
}

impl Bounds {
    /// The small offline run of the default test suite.
    pub const SMALL: Bounds = Bounds {
        seed: 303,
        max_rows_per_table: 3,
        max_databases: 48,
    };

    /// The opt-in extended run (`--ignored`), overridable through the environment.
    pub fn extended() -> Bounds {
        let env = |name: &str, default: u64| {
            std::env::var(name)
                .ok()
                .map(|v| {
                    v.trim()
                        .parse::<u64>()
                        .unwrap_or_else(|_| panic!("{name} must be an unsigned integer"))
                })
                .unwrap_or(default)
        };
        Bounds {
            seed: env("KUMOSQL_PROOF_CHALLENGE_SEED", 303),
            max_rows_per_table: env("KUMOSQL_PROOF_CHALLENGE_ROWS", 5) as usize,
            max_databases: env("KUMOSQL_PROOF_CHALLENGE_DATABASES", 600) as usize,
        }
    }
}

/// SplitMix64: tiny, seedable and stable across platforms and releases.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

/// The ordered value pool of a column type, or `None` when the challenge has no generator for
/// the type (the pair is then `unsupported`, never silently skipped).
pub fn pool(ty: &EvalType) -> Option<Vec<Value>> {
    let date = |text: &str| Value::Date(parse_date(text).expect("valid DATE"));
    let datetime = |text: &str| Value::Datetime(parse_datetime(text).expect("valid DATETIME"));
    Some(match ty {
        EvalType::Int64 => vec![
            Value::Int64(1),
            Value::Int64(2),
            Value::Null,
            Value::Int64(0),
            Value::Int64(-1),
            Value::Int64(1 << 53),
            Value::Int64((1 << 53) + 1),
            Value::Int64(-(1 << 53) - 1),
            Value::Int64(i64::MAX),
            Value::Int64(i64::MIN),
        ],
        EvalType::Float64 => vec![
            Value::Float64(1.0),
            Value::Float64(2.0),
            Value::Null,
            Value::Float64(0.0),
            Value::Float64(-0.0),
            Value::Float64(f64::NAN),
            Value::Float64(f64::INFINITY),
            Value::Float64(f64::NEG_INFINITY),
            Value::Float64(-1.5),
            Value::Float64(9_007_199_254_740_992.0),
            Value::Float64(0.1),
            Value::Float64(f64::MAX),
        ],
        EvalType::String => vec![
            Value::str("a"),
            Value::str("b"),
            Value::Null,
            Value::str("A"),
            Value::str("a "),
            Value::str(""),
            Value::str("\u{00df}"),
        ],
        EvalType::Bool => vec![Value::Bool(true), Value::Bool(false), Value::Null],
        EvalType::Numeric => vec![
            Value::numeric("1"),
            Value::numeric("2"),
            Value::Null,
            Value::numeric("0"),
            Value::numeric("-1.5"),
            Value::numeric("0.000000001"),
            Value::numeric("99999999999999999999999999999.999999999"),
            Value::numeric("-99999999999999999999999999999.999999999"),
        ],
        EvalType::BigNumeric => vec![
            Value::bignumeric("1"),
            Value::bignumeric("2"),
            Value::Null,
            Value::bignumeric("0"),
            Value::bignumeric("-1.5"),
        ],
        EvalType::Date => vec![
            date("2024-01-01"),
            date("2024-01-02"),
            Value::Null,
            date("2024-02-29"),
            date("2023-12-31"),
            date("0001-01-01"),
            date("9999-12-31"),
        ],
        EvalType::Datetime => vec![
            datetime("2024-01-01 00:00:00"),
            datetime("2024-01-01 12:00:00"),
            Value::Null,
            datetime("2024-01-01 23:59:59.999999"),
            datetime("2024-01-02 00:00:00"),
        ],
        EvalType::Timestamp => vec![
            Value::Timestamp(1_704_067_200_000_000),
            Value::Timestamp(1_704_110_400_000_000),
            Value::Null,
            Value::Timestamp(1_704_153_599_999_999),
            Value::Timestamp(0),
        ],
        EvalType::Bytes => vec![
            Value::Bytes(b"a".to_vec()),
            Value::Bytes(b"b".to_vec()),
            Value::Null,
            Value::Bytes(Vec::new()),
        ],
        // arrays of a scalar pool: empty, one element, NULL, a repeated element, two elements
        // and an array holding NULL (which BigQuery cannot write into a result)
        EvalType::Array(element) if !matches!(**element, EvalType::Array(_)) => {
            let p = pool(element)?;
            let (a, b) = (p[0].clone(), p[1].clone());
            vec![
                Value::Array(vec![a.clone()]),
                Value::Array(Vec::new()),
                Value::Null,
                Value::Array(vec![a.clone(), a.clone()]),
                Value::Array(vec![a.clone(), b]),
                Value::Array(vec![a, Value::Null]),
            ]
        }
        _ => return None,
    })
}

/// A generated table: its name as the schema spells it, typed columns and the pool of each.
#[derive(Debug, Clone)]
pub struct Shape {
    pub name: String,
    pub columns: Vec<(String, EvalType)>,
    pub pools: Vec<Vec<Value>>,
}

impl Shape {
    /// `None` with the reason when a column type has no pool.
    pub fn new(name: &str, columns: &[(String, String)]) -> Result<Shape, String> {
        let mut typed = Vec::new();
        let mut pools = Vec::new();
        for (column, ty) in columns {
            let parsed = EvalType::parse(ty)
                .ok_or_else(|| format!("type {ty} of {name}.{column} is not an evaluator type"))?;
            let p = pool(&parsed)
                .ok_or_else(|| format!("no value generator for type {ty} ({name}.{column})"))?;
            typed.push((column.clone(), parsed));
            pools.push(p);
        }
        Ok(Shape {
            name: name.to_string(),
            columns: typed,
            pools,
        })
    }

    fn cell(&self, column: usize, index: usize) -> Value {
        let pool = &self.pools[column];
        pool[index % pool.len()].clone()
    }

    fn max_pool(&self) -> usize {
        self.pools.iter().map(Vec::len).max().unwrap_or(0)
    }
}

/// Rows per table, in the order of the shapes. Cells are values, never indexes, so a shrunk or
/// repaired database stays a plain value.
#[derive(Debug, Clone, PartialEq)]
pub struct Rows(pub Vec<Vec<Vec<Value>>>);

impl Rows {
    pub fn empty(shapes: &[Shape]) -> Rows {
        Rows(vec![Vec::new(); shapes.len()])
    }

    pub fn row_count(&self) -> usize {
        self.0.iter().map(Vec::len).sum()
    }

    pub fn to_database(&self, shapes: &[Shape]) -> Database {
        let mut db = Database::new();
        for (shape, rows) in shapes.iter().zip(&self.0) {
            db.add(&shape.name, Table::new(shape.columns.clone(), rows.clone()));
        }
        db
    }

    /// A stable text for de-duplication (bit patterns for floats, so NaN and -0.0 stay apart).
    pub fn fingerprint(&self) -> String {
        let mut out = String::new();
        for table in &self.0 {
            let mut rows: Vec<String> = table
                .iter()
                .map(|row| row.iter().map(cell_text).collect::<Vec<_>>().join(","))
                .collect();
            rows.sort();
            out.push('[');
            out.push_str(&rows.join(";"));
            out.push(']');
        }
        out
    }
}

pub fn cell_text(v: &Value) -> String {
    match v {
        Value::Float64(f) => format!("f{:016x}", f.to_bits()),
        other => format!("{other:?}"),
    }
}

/// One generated database and how it was made.
#[derive(Debug, Clone)]
pub struct Generated {
    pub index: usize,
    pub recipe: String,
    pub rows: Rows,
}

/// The databases of a run, in a fixed order: the empty database, one uniform row per pool
/// index, duplicated uniform rows, ties and repeated keys on each column, then seeded random
/// bags. `repair` maps a database to the closest one the premises allow (or `None` when it
/// already does); each repair follows the database it came from. Duplicates are dropped.
pub fn databases(
    shapes: &[Shape],
    bounds: Bounds,
    repair: &dyn Fn(&Rows) -> Option<Rows>,
) -> Vec<Generated> {
    let mut out: Vec<Generated> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |recipe: String, rows: Rows, out: &mut Vec<Generated>| {
        if out.len() >= bounds.max_databases {
            return;
        }
        let mut candidates = vec![(recipe.clone(), rows.clone())];
        if let Some(fixed) = repair(&rows) {
            candidates.push((format!("{recipe}+repaired"), fixed));
        }
        for (recipe, rows) in candidates {
            if out.len() >= bounds.max_databases {
                return;
            }
            if seen.insert(rows.fingerprint()) {
                out.push(Generated {
                    index: out.len(),
                    recipe,
                    rows,
                });
            }
        }
    };

    push("empty".into(), Rows::empty(shapes), &mut out);
    let max_pool = shapes.iter().map(Shape::max_pool).max().unwrap_or(0);
    // one uniform row in every table: joins on equal pool indexes match
    for k in 0..max_pool {
        let rows = Rows(
            shapes
                .iter()
                .map(|s| vec![(0..s.columns.len()).map(|c| s.cell(c, k)).collect()])
                .collect(),
        );
        push(format!("uniform[{k}]"), rows, &mut out);
    }
    // the same row twice (duplicates), for the first few pool values
    for k in 0..max_pool.min(4) {
        let rows = Rows(
            shapes
                .iter()
                .map(|s| {
                    let row: Vec<Value> = (0..s.columns.len()).map(|c| s.cell(c, k)).collect();
                    vec![row.clone(), row]
                })
                .collect(),
        );
        push(format!("duplicate[{k}]"), rows, &mut out);
    }
    // ties and broken uniqueness: in one table two rows share one column and differ elsewhere;
    // every other table holds the uniform row 0
    for (t, shape) in shapes.iter().enumerate() {
        for shared in 0..shape.columns.len() {
            for other in [1usize, 2, 3] {
                let rows = Rows(
                    shapes
                        .iter()
                        .enumerate()
                        .map(|(u, s)| {
                            let base: Vec<Value> =
                                (0..s.columns.len()).map(|c| s.cell(c, 0)).collect();
                            if u != t {
                                return vec![base];
                            }
                            let tied: Vec<Value> = (0..s.columns.len())
                                .map(|c| {
                                    if c == shared {
                                        s.cell(c, 0)
                                    } else {
                                        s.cell(c, other)
                                    }
                                })
                                .collect();
                            vec![base, tied]
                        })
                        .collect(),
                );
                push(
                    format!("tie[{}.{}/{other}]", shape.name, shape.columns[shared].0),
                    rows,
                    &mut out,
                );
            }
        }
    }
    // seeded random bags, biased towards the first pool values so that joins and groups meet
    let mut rng = Rng::new(bounds.seed);
    let mut attempt = 0usize;
    while out.len() < bounds.max_databases && attempt < bounds.max_databases * 8 {
        attempt += 1;
        let rows = Rows(
            shapes
                .iter()
                .map(|s| {
                    let n = rng.below(bounds.max_rows_per_table + 1);
                    (0..n)
                        .map(|_| {
                            (0..s.columns.len())
                                .map(|c| {
                                    let len = s.pools[c].len();
                                    let k = if rng.below(2) == 0 {
                                        rng.below(len.min(3))
                                    } else {
                                        rng.below(len)
                                    };
                                    s.cell(c, k)
                                })
                                .collect()
                        })
                        .collect()
                })
                .collect(),
        );
        push(format!("random[{}#{attempt}]", bounds.seed), rows, &mut out);
    }
    out
}
