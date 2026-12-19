//! Capture the two truth formulas before search, and evaluate the same
//! comparisons on nullable FLOAT64 columns in SQL and SQLX.
use super::*;

const OPS: [(&str, &str); 8] = [
    ("=", "eq"),
    ("<>", "ne"),
    ("<", "lt"),
    ("<=", "le"),
    (">", "gt"),
    (">=", "ge"),
    ("IS DISTINCT FROM", "distinct"),
    ("IS NOT DISTINCT FROM", "same"),
];

fn formulas() {
    for (operator, op) in OPS {
        for neg in [false, true] {
            let prefix = if neg { "NOT " } else { "" };
            let expr = parse_expr(&format!("{prefix}(x {operator} y)")).unwrap();
            // Declared FLOAT64 columns, as in the table below: neither is a STRUCT.
            let mut facts = PredicateFacts::default();
            for column in ["x", "y"] {
                facts.types.insert(column.into(), "FLOAT64".into());
            }
            let mut solver = Solver::new(&facts);
            let (t, f) = solver.pred(&expr);
            assert!(solver.problem.is_none() && solver.axioms.is_empty());
            let term = |i: usize| match solver.terms[i].key.as_str() {
                "x" => 0,
                "y" => 1,
                _ => panic!("unexpected term"),
            };
            let ids: Vec<_> = solver
                .atoms
                .iter()
                .map(|atom| match atom {
                    Atom::Null(i) => term(*i),
                    Atom::Unordered(i) => 2 + term(*i),
                    Atom::PairLe(Lin::Var(i, ..), Lin::Var(j, ..)) => {
                        assert_eq!(*atom, Atom::PairLe(Lin::term(*i), Lin::term(*j)));
                        assert_ne!(term(*i), term(*j));
                        4 + term(*i)
                    }
                    _ => panic!("unexpected atom"),
                })
                .collect();
            println!(
                "FORMULA example : Encodes .{op} {neg} {} {} := checked (by decide +kernel)",
                render(&t, &ids),
                render(&f, &ids)
            );
        }
    }
}

fn bits(x: Option<f64>) -> String {
    x.map_or_else(|| "none".into(), |f| format!("(some {})", f.to_bits()))
}

#[test]
#[ignore = "consumed by experiments/check_lean.py"]
fn replay_ordered() {
    formulas();
    let values = [
        None,
        Some(f64::NEG_INFINITY),
        Some(-f64::MAX),
        Some(-1.0),
        Some(-f64::from_bits(1)),
        Some(-0.0),
        Some(0.0),
        Some(f64::from_bits(1)),
        Some(f64::MIN_POSITIVE),
        Some(1.0),
        Some(f64::from_bits(1.0f64.to_bits() + 1)),
        Some(f64::MAX),
        Some(f64::INFINITY),
        Some(f64::NAN),
        Some(f64::from_bits(0xfff8_0000_0000_0001)),
        Some(f64::from_bits(0x7ff0_0000_0000_0001)),
    ];
    let mut rows = Vec::new();
    let mut pairs = Vec::new();
    for x in values {
        for y in values {
            pairs.push((x, y));
            rows.push(vec![
                Cell::Int64(rows.len() as i64),
                x.map_or(Cell::Null, Cell::Float64),
                y.map_or(Cell::Null, Cell::Float64),
            ]);
        }
    }
    let table =
        Table::with_types(&[("id", "INT64"), ("x", "FLOAT64"), ("y", "FLOAT64")], rows).unwrap();
    let db = Database::with_tables([("t", table)]);
    let fields = OPS
        .map(|(op, _)| format!("(x {op} y), NOT (x {op} y)"))
        .join(", ");
    let query = format!("SELECT id, {fields} FROM t ORDER BY id");
    let run = |sql: &str| {
        let result = evaluate(sql, &db, &EvalOptions::default()).unwrap();
        assert!(result.deterministic);
        assert_eq!(result.rows.len(), pairs.len());
        result.rows
    };
    let answers = run(&query);
    assert_eq!(
        answers,
        run(&query.replace("FROM t", r#"FROM ${ref("t")}"#))
    );
    for (i, ((x, y), row)) in pairs.into_iter().zip(answers).enumerate() {
        assert_eq!(row[0], Cell::Int64(i as i64));
        let actual: Vec<_> = row[1..].iter().map(bit).collect();
        println!(
            "FLOAT example : observed {} {} = {actual:?} := by decide +kernel",
            bits(x),
            bits(y)
        );
    }
}
