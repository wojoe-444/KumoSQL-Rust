//! Run the same edge-case queries through `kumosql-eval` (the general evaluator) and
//! `kumosql_prover::eval` (the prover's bounded evaluator) and classify each outcome.
//!
//! Offline: in-memory tables only, no files read or written except `--json PATH` when given.
//!
//! ```sh
//! cargo run --locked --offline --manifest-path experiments/maintenance-cost/evaluator-probe/Cargo.toml -- [--json PATH]
//! ```
//!
//! `bq` is the documented BigQuery result where the documentation states it plainly. It was not
//! run against BigQuery. `None` means no expectation is recorded.

use kumosql_eval as ge;
use kumosql_prover::eval as pe;
use kumosql_prover::Value as PV;
use rust_decimal::Decimal;
use std::str::FromStr;

struct Probe {
    id: &'static str,
    area: &'static str,
    sql: &'static str,
    bq: Option<&'static str>,
}

const fn p(
    id: &'static str,
    area: &'static str,
    sql: &'static str,
    bq: Option<&'static str>,
) -> Probe {
    Probe { id, area, sql, bq }
}

const PROBES: &[Probe] = &[
    // NULLs and three-valued logic
    p(
        "null-eq",
        "nulls",
        "SELECT a FROM ints WHERE a = NULL",
        Some("rows:"),
    ),
    p(
        "null-in",
        "nulls",
        "SELECT a FROM ints WHERE a IN (1, NULL)",
        Some("rows:INT64:1|INT64:1"),
    ),
    p(
        "null-not-in",
        "nulls",
        "SELECT a FROM ints WHERE a NOT IN (2, NULL)",
        Some("rows:"),
    ),
    p(
        "null-count",
        "nulls",
        "SELECT COUNT(*) AS n, COUNT(a) AS c FROM ints",
        Some("rows:INT64:6,INT64:5"),
    ),
    p(
        "null-distinct-from",
        "nulls",
        "SELECT a FROM ints WHERE a IS DISTINCT FROM 1",
        None,
    ),
    p(
        "null-coalesce",
        "nulls",
        "SELECT COALESCE(a, -1) AS a FROM ints WHERE a IS NULL",
        Some("rows:INT64:-1"),
    ),
    p(
        "null-group",
        "nulls",
        "SELECT DISTINCT a FROM ints WHERE a IS NULL OR a = 1",
        Some("rows:INT64:1|NULL"),
    ),
    p(
        "null-sum-empty",
        "nulls",
        "SELECT SUM(a) AS s FROM ints WHERE a > 1e19",
        Some("rows:NULL"),
    ),
    // Comparisons
    p(
        "cmp-int-float-2p53",
        "comparisons",
        "SELECT a FROM mixed WHERE a = f",
        None,
    ),
    p(
        "cmp-nan-self",
        "comparisons",
        "SELECT f FROM specials WHERE f = f",
        Some("rows:FLOAT64:-inf|FLOAT64:1.0|FLOAT64:inf"),
    ),
    p(
        "cmp-nan-eq-literal",
        "comparisons",
        "SELECT f FROM specials WHERE NOT (f = 1)",
        Some("rows:FLOAT64:-inf|FLOAT64:NaN|FLOAT64:inf"),
    ),
    p(
        "cmp-neg-zero",
        "comparisons",
        "SELECT f FROM floats WHERE f = 0",
        Some("rows:FLOAT64:-0.0|FLOAT64:0.0"),
    ),
    p(
        "cmp-close-floats",
        "comparisons",
        "SELECT f FROM floats WHERE f > 1 AND f < 1.00000000001",
        Some("rows:FLOAT64:1.0000000000001|FLOAT64:1.0000000000002"),
    ),
    p(
        "cmp-string-case",
        "comparisons",
        "SELECT s FROM strs WHERE s < 'b'",
        Some("rows:STRING:\"\"|STRING:\"A\"|STRING:\"a\""),
    ),
    p(
        "cmp-numeric-int",
        "comparisons",
        "SELECT n FROM nums WHERE n > 1",
        None,
    ),
    // Coercion
    p(
        "coerce-int-plus-float",
        "coercion",
        "SELECT a + f AS x FROM mixed WHERE a = 1",
        Some("rows:FLOAT64:2.0"),
    ),
    p(
        "coerce-int-div",
        "coercion",
        "SELECT a / 2 AS x FROM ints WHERE a = 2",
        Some("rows:FLOAT64:1.0"),
    ),
    p(
        "coerce-union-int-float",
        "coercion",
        "SELECT 1 AS x UNION ALL SELECT 1.5",
        Some("rows:FLOAT64:1.0|FLOAT64:1.5"),
    ),
    p(
        "coerce-numeric-plus-int",
        "coercion",
        "SELECT n + 1 AS x FROM nums WHERE n = 1.5",
        None,
    ),
    p(
        "coerce-cast-half-away",
        "coercion",
        "SELECT CAST(2.5 AS INT64) AS x UNION ALL SELECT CAST(-2.5 AS INT64)",
        Some("rows:INT64:-3|INT64:3"),
    ),
    p(
        "coerce-cast-bad-int",
        "coercion",
        "SELECT CAST('1.5' AS INT64) AS x",
        Some("error"),
    ),
    p(
        "coerce-cast-float-string",
        "coercion",
        "SELECT CAST(f AS STRING) AS x FROM floats WHERE f = 1",
        None,
    ),
    p(
        "coerce-numeric-to-float",
        "coercion",
        "SELECT CAST(n AS FLOAT64) AS x FROM nums WHERE n < 1",
        None,
    ),
    p(
        "coerce-bool-cast",
        "coercion",
        "SELECT CAST('TRUE' AS BOOL) AS x",
        Some("rows:BOOL:true"),
    ),
    // Overflow
    p(
        "ovf-int-add",
        "overflow",
        "SELECT a + 1 AS x FROM ints WHERE a = 9223372036854775807",
        Some("error"),
    ),
    p(
        "ovf-int-sum",
        "overflow",
        "SELECT SUM(a) AS s FROM ints",
        Some("error"),
    ),
    p(
        "ovf-float-mul",
        "overflow",
        "SELECT 1e308 * 10 AS x",
        Some("error"),
    ),
    p(
        "ovf-float-inf-input",
        "overflow",
        "SELECT f + 1 AS x FROM specials WHERE f IS NOT NULL",
        None,
    ),
    p(
        "ovf-numeric-mul",
        "overflow",
        "SELECT n * n AS x FROM nums WHERE n > 1e20",
        Some("error"),
    ),
    p(
        "ovf-cast-near-max",
        "overflow",
        "SELECT CAST(9.21e18 AS INT64) AS x",
        Some("rows:INT64:9210000000000000000"),
    ),
    p(
        "ovf-cast-too-big",
        "overflow",
        "SELECT CAST(9.3e18 AS INT64) AS x",
        Some("error"),
    ),
    p(
        "ovf-numeric-literal-scale",
        "overflow",
        "SELECT NUMERIC '0.0000000001' AS x",
        None,
    ),
    // Errors
    p(
        "err-div-zero",
        "errors",
        "SELECT a / 0 AS x FROM ints WHERE a = 1",
        Some("error"),
    ),
    p(
        "err-safe-divide",
        "errors",
        "SELECT SAFE_DIVIDE(a, 0) AS x FROM ints WHERE a = 1",
        Some("rows:NULL|NULL"),
    ),
    p(
        "err-mod-zero",
        "errors",
        "SELECT MOD(a, 0) AS x FROM ints WHERE a = 1",
        Some("error"),
    ),
    p(
        "err-scalar-subquery",
        "errors",
        "SELECT (SELECT a FROM ints) AS x",
        Some("error"),
    ),
    p(
        "err-unknown-column",
        "errors",
        "SELECT nope FROM ints",
        Some("error"),
    ),
    p(
        "err-type-mismatch",
        "errors",
        "SELECT a FROM ints WHERE a = 'x'",
        Some("error"),
    ),
    // Aggregates
    p(
        "agg-sum-int",
        "aggregates",
        "SELECT SUM(a) AS s FROM ints WHERE a < 3",
        Some("rows:INT64:4"),
    ),
    p(
        "agg-avg-int",
        "aggregates",
        "SELECT AVG(a) AS m FROM ints WHERE a < 3",
        None,
    ),
    p(
        "agg-avg-numeric-scale",
        "aggregates",
        "SELECT AVG(n) AS m FROM nums WHERE n < 1",
        None,
    ),
    p(
        "agg-count-distinct-close",
        "aggregates",
        "SELECT COUNT(DISTINCT f) AS c FROM floats WHERE f > 1 AND f < 2",
        Some("rows:INT64:2"),
    ),
    p(
        "agg-count-distinct-zeros",
        "aggregates",
        "SELECT COUNT(DISTINCT f) AS c FROM floats WHERE f = 0",
        None,
    ),
    p(
        "agg-max-nan",
        "aggregates",
        "SELECT MAX(f) AS m FROM specials",
        None,
    ),
    p(
        "agg-min-max-string",
        "aggregates",
        "SELECT MIN(s) AS lo, MAX(s) AS hi FROM strs",
        Some("rows:STRING:\"\",STRING:\"b\""),
    ),
    p(
        "agg-logical-and",
        "aggregates",
        "SELECT LOGICAL_AND(a > 0) AS x FROM ints",
        Some("rows:BOOL:true"),
    ),
    p(
        "agg-group-close-floats",
        "aggregates",
        "SELECT f, COUNT(*) AS c FROM floats WHERE f > 1 AND f < 2 GROUP BY f",
        Some("rows:FLOAT64:1.0000000000001,INT64:1|FLOAT64:1.0000000000002,INT64:1"),
    ),
    p(
        "agg-group-specials",
        "aggregates",
        "SELECT COUNT(*) AS c FROM specials GROUP BY f",
        None,
    ),
    p(
        "agg-sum-specials",
        "aggregates",
        "SELECT SUM(f) AS s FROM specials",
        None,
    ),
    // Ordering and set operations
    p(
        "ord-order-by",
        "ordering",
        "SELECT a FROM ints WHERE a < 3 ORDER BY a",
        None,
    ),
    p(
        "ord-limit",
        "ordering",
        "SELECT a FROM ints ORDER BY a LIMIT 2",
        None,
    ),
    p(
        "ord-nulls-first",
        "ordering",
        "SELECT a FROM ints WHERE a IS NULL OR a = 2 ORDER BY a DESC",
        None,
    ),
    p(
        "set-intersect-close",
        "ordering",
        "SELECT f FROM floats INTERSECT DISTINCT SELECT 1.0000000000002",
        Some("rows:FLOAT64:1.0000000000002"),
    ),
    p(
        "set-except-distinct",
        "ordering",
        "SELECT a FROM ints EXCEPT DISTINCT SELECT 1",
        None,
    ),
    p(
        "set-distinct-floats",
        "ordering",
        "SELECT DISTINCT f FROM floats WHERE f > 1 AND f < 2",
        Some("rows:FLOAT64:1.0000000000001|FLOAT64:1.0000000000002"),
    ),
];

// --- data -------------------------------------------------------------------------------------

const MAX: i64 = i64::MAX;
const TWO53P1: i64 = 9_007_199_254_740_993;

fn ints() -> Vec<Option<i64>> {
    vec![Some(1), Some(1), None, Some(2), Some(TWO53P1), Some(MAX)]
}
fn floats() -> Vec<Option<f64>> {
    vec![
        Some(1.0),
        Some(-0.0),
        Some(0.0),
        None,
        Some(9_007_199_254_740_992.0),
        Some(1.0000000000001),
        Some(1.0000000000002),
    ]
}
fn specials() -> Vec<Option<f64>> {
    vec![
        Some(f64::NAN),
        Some(f64::INFINITY),
        Some(f64::NEG_INFINITY),
        Some(1.0),
        None,
    ]
}
fn strs() -> Vec<Option<&'static str>> {
    vec![Some("a"), Some("A"), Some("b"), None, Some("")]
}
fn nums() -> Vec<Option<&'static str>> {
    // NUMERIC allows 29 integer and 9 fractional digits; the prover's rust_decimal holds 28
    // significant digits in all, so the probe uses a large value both can store.
    vec![
        Some("1.5"),
        Some("0.000000001"),
        Some("0"),
        Some("0"),
        None,
        Some("12345678901234567890123.5"),
    ]
}
fn mixed() -> Vec<(Option<i64>, Option<f64>)> {
    vec![
        (Some(TWO53P1), Some(9_007_199_254_740_992.0)),
        (Some(1), Some(1.0)),
        (None, Some(1.0)),
    ]
}

fn general_db() -> ge::Database {
    use ge::Value as V;
    let i = |v: Option<i64>| v.map_or(V::Null, V::Int64);
    let f = |v: Option<f64>| v.map_or(V::Null, V::Float64);
    let mut db = ge::Database::new();
    let t = |cols: &[(&str, &str)], rows: Vec<Vec<V>>| {
        ge::Table::with_types(cols, rows).expect("table")
    };
    db.add(
        "ints",
        t(
            &[("a", "INT64")],
            ints().into_iter().map(|x| vec![i(x)]).collect(),
        ),
    );
    db.add(
        "floats",
        t(
            &[("f", "FLOAT64")],
            floats().into_iter().map(|x| vec![f(x)]).collect(),
        ),
    );
    db.add(
        "specials",
        t(
            &[("f", "FLOAT64")],
            specials().into_iter().map(|x| vec![f(x)]).collect(),
        ),
    );
    db.add(
        "strs",
        t(
            &[("s", "STRING")],
            strs()
                .into_iter()
                .map(|x| vec![x.map_or(V::Null, V::str)])
                .collect(),
        ),
    );
    db.add(
        "nums",
        t(
            &[("n", "NUMERIC")],
            nums()
                .into_iter()
                .map(|x| vec![x.map_or(V::Null, V::numeric)])
                .collect(),
        ),
    );
    db.add(
        "mixed",
        t(
            &[("a", "INT64"), ("f", "FLOAT64")],
            mixed().into_iter().map(|(a, b)| vec![i(a), f(b)]).collect(),
        ),
    );
    db
}

fn prover_db() -> pe::Database {
    let i = |v: Option<i64>| v.map_or(PV::Null, PV::Int);
    let f = |v: Option<f64>| v.map_or(PV::Null, PV::Float);
    let t = |cols: &[&str], rows: Vec<Vec<PV>>| pe::Table {
        columns: cols.iter().map(|c| c.to_string()).collect(),
        rows,
    };
    let mut db = pe::Database::new();
    db.insert(
        "ints",
        t(&["a"], ints().into_iter().map(|x| vec![i(x)]).collect()),
    );
    db.insert(
        "floats",
        t(&["f"], floats().into_iter().map(|x| vec![f(x)]).collect()),
    );
    db.insert(
        "specials",
        t(&["f"], specials().into_iter().map(|x| vec![f(x)]).collect()),
    );
    db.insert(
        "strs",
        t(
            &["s"],
            strs()
                .into_iter()
                .map(|x| vec![x.map_or(PV::Null, |s| PV::Str(s.into()))])
                .collect(),
        ),
    );
    db.insert(
        "nums",
        t(
            &["n"],
            nums()
                .into_iter()
                .map(|x| vec![x.map_or(PV::Null, |s| PV::Numeric(Decimal::from_str(s).unwrap()))])
                .collect(),
        ),
    );
    db.insert(
        "mixed",
        t(
            &["a", "f"],
            mixed().into_iter().map(|(a, b)| vec![i(a), f(b)]).collect(),
        ),
    );
    db
}

// --- rendering --------------------------------------------------------------------------------

fn float(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        }
    } else {
        format!("{f:?}")
    }
}

fn decimal_text(s: &str) -> String {
    if !s.contains('.') {
        return s.to_string();
    }
    let t = s.trim_end_matches('0').trim_end_matches('.');
    if t.is_empty() || t == "-" {
        "0".into()
    } else {
        t.to_string()
    }
}

fn prover_value(v: &PV) -> String {
    match v {
        PV::Null => "NULL".into(),
        PV::Bool(b) => format!("BOOL:{b}"),
        PV::Int(i) => format!("INT64:{i}"),
        PV::Float(f) => format!("FLOAT64:{}", float(*f)),
        PV::Numeric(d) => format!("NUMERIC:{}", decimal_text(&d.to_string())),
        PV::Str(s) => format!("STRING:{s:?}"),
        other => format!("{other:?}"),
    }
}

fn general_value(v: &ge::Value) -> String {
    use ge::Value as V;
    match v {
        V::Null => "NULL".into(),
        V::Bool(b) => format!("BOOL:{b}"),
        V::Int64(i) => format!("INT64:{i}"),
        V::Float64(f) => format!("FLOAT64:{}", float(*f)),
        V::Numeric(d) => format!("NUMERIC:{}", decimal_text(&d.to_string())),
        V::String(s) => format!("STRING:{s:?}"),
        other => format!("{other:?}"),
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Outcome {
    Rows { rows: Vec<String>, ordered: bool },
    Error(String),
    Unsupported(String),
}

impl Outcome {
    fn short(&self) -> String {
        match self {
            Outcome::Rows { rows, ordered } => format!(
                "rows{}:{}",
                if *ordered { "(ordered)" } else { "" },
                rows.join("|")
            ),
            Outcome::Error(m) => format!("error: {m}"),
            Outcome::Unsupported(m) => format!("unsupported: {m}"),
        }
    }
    fn matches(&self, bq: &str) -> bool {
        match self {
            Outcome::Rows { rows, .. } => bq.strip_prefix("rows:").is_some_and(|r| {
                let mut want: Vec<&str> = if r.is_empty() {
                    vec![]
                } else {
                    r.split('|').collect()
                };
                let mut got: Vec<&str> = rows.iter().map(String::as_str).collect();
                want.sort();
                got.sort();
                want == got
            }),
            Outcome::Error(_) => bq == "error",
            Outcome::Unsupported(_) => false,
        }
    }
}

fn rows_of<T>(rows: &[Vec<T>], f: impl Fn(&T) -> String, ordered: bool) -> Outcome {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| r.iter().map(&f).collect::<Vec<_>>().join(","))
        .collect();
    if !ordered {
        out.sort();
    }
    Outcome::Rows { rows: out, ordered }
}

fn run_general(sql: &str, db: &ge::Database) -> Outcome {
    match ge::evaluate(sql, db, &ge::EvalOptions::default()) {
        Ok(r) => rows_of(&r.rows, general_value, r.ordered),
        Err(ge::EvalFailure::Unsupported(m)) => Outcome::Unsupported(m),
        Err(e) => Outcome::Error(e.to_string()),
    }
}

fn run_prover(sql: &str, db: &pe::Database) -> Outcome {
    match pe::evaluate_sql(sql, db) {
        Ok(r) => rows_of(&r.rows, prover_value, false),
        Err(pe::EvalError::Unsupported(m)) => Outcome::Unsupported(m),
        Err(pe::EvalError::Runtime(m)) => Outcome::Error(m),
    }
}

fn classify(g: &Outcome, p: &Outcome) -> &'static str {
    use Outcome::*;
    match (g, p) {
        (Rows { rows: a, ordered }, Rows { rows: b, .. }) => {
            let mut a = a.clone();
            a.sort();
            if &a == b {
                if *ordered {
                    "agree (bag; prover ignores order)"
                } else {
                    "agree"
                }
            } else {
                "DISAGREE: rows"
            }
        }
        (Error(_), Error(_)) => "agree: both error",
        (Rows { .. }, Error(_)) | (Error(_), Rows { .. }) => "DISAGREE: error vs rows",
        (Unsupported(_), Unsupported(_)) => "both refuse",
        (_, Unsupported(_)) => "prover refuses",
        (Unsupported(_), _) => "general refuses",
    }
}

fn verdict(o: &Outcome, bq: Option<&str>) -> &'static str {
    match (o, bq) {
        (_, None) => "-",
        (Outcome::Unsupported(_), _) => "refuses",
        (o, Some(b)) if o.matches(b) => "matches",
        _ => "DIFFERS",
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let json_path = args
        .iter()
        .position(|a| a == "--json")
        .and_then(|i| args.get(i + 1));
    let (gdb, pdb) = (general_db(), prover_db());
    let mut records = Vec::new();
    println!("| id | area | kumosql-eval | prover eval | classification | eval vs docs | prover vs docs |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    for probe in PROBES {
        let g = run_general(probe.sql, &gdb);
        let p = run_prover(probe.sql, &pdb);
        let class = classify(&g, &p);
        let (gv, pv) = (verdict(&g, probe.bq), verdict(&p, probe.bq));
        let cell = |s: String| s.replace('|', "\\|").chars().take(90).collect::<String>();
        println!(
            "| {} | {} | {} | {} | {} | {} | {} |",
            probe.id,
            probe.area,
            cell(g.short()),
            cell(p.short()),
            class,
            gv,
            pv
        );
        records.push(serde_json::json!({
            "id": probe.id, "area": probe.area, "sql": probe.sql, "documented_bigquery": probe.bq,
            "general": g.short(), "prover": p.short(), "classification": class,
            "general_vs_docs": gv, "prover_vs_docs": pv,
        }));
    }
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for r in &records {
        *counts
            .entry(r["classification"].as_str().unwrap_or("").to_string())
            .or_default() += 1;
    }
    println!("\n{} probes: {:?}", records.len(), counts);
    if let Some(path) = json_path {
        let out = serde_json::json!({ "probes": records, "counts": counts });
        std::fs::write(path, serde_json::to_string_pretty(&out).unwrap() + "\n")
            .expect("write --json");
    }
}
