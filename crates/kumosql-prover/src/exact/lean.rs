//! Emit arithmetic proof obligations for experiments/check_lean.py.
use super::*;
use crate::{prove_equivalent_smt, SmtOptions, SmtStatus};
use kumosql_sql::parse_expr;

// Intern opaque leaves by AST equality across both sides. In particular, do
// not use the normalizer's SQL printer or its polynomial as the oracle.
fn term(e: &Expr, atoms: &mut Vec<Expr>) -> String {
    match e.unnested() {
        Expr::Literal(Literal::Int(n)) => format!("(.lit {})", n.parse::<i64>().unwrap()),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => term(expr, atoms),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => format!("(.neg {})", term(expr, atoms)),
        Expr::BinaryOp { left, op, right } => {
            let op = match op {
                BinaryOperator::Plus => "add",
                BinaryOperator::Minus => "sub",
                BinaryOperator::Multiply => "mul",
                _ => panic!("unexpected arithmetic operator"),
            };
            format!("(.{op} {} {})", term(left, atoms), term(right, atoms))
        }
        leaf => {
            let id = atoms.iter().position(|a| a == leaf).unwrap_or_else(|| {
                atoms.push(leaf.clone());
                atoms.len() - 1
            });
            format!("(.atom {id})")
        }
    }
}

fn emit(tag: &str, a: &Expr, b: &Expr) {
    let mut atoms = vec![];
    let x = term(a, &mut atoms);
    let y = term(b, &mut atoms);
    println!("{tag} example : Equivalent {x} {y} := sound (by decide +kernel)");
}

fn rewrite(sql: &str) {
    let input = parse_expr(sql).unwrap();
    let result = normalize(&input, &|_| Class::Assumed).unwrap();
    emit("POLY", &input, &result.expr);
}

fn query(left: &str, right: &str, table: &str) -> crate::SmtEquivalenceResult {
    let select = |expr| format!("SELECT {expr} AS value_col FROM {table}");
    let opts = SmtOptions {
        exact_arithmetic: true,
        ..SmtOptions::default()
    };
    prove_equivalent_smt(&select(left), &select(right), &opts)
}

#[test]
#[ignore = "consumed by experiments/check_lean.py"]
fn replay_exact() {
    let inputs = [
        "a", "b", "0", "-3", "+a", "a - a", "a + b", "b * a", "a - 1",
    ];
    for x in inputs {
        for y in inputs {
            for op in ["+", "-", "*"] {
                rewrite(&format!("({x}) {op} ({y})"));
            }
        }
    }
    for expr in [
        "-(b - (a + 3))",
        "z * a - a * z + c",
        "a * b * c * 0 + d * d - d * d",
        "(x + y) * (x - y) - x * x + y * y",
        "a * a * a * a * a * a * a * a",
        "(-9223372036854775807) * a + a",
        "CAST(a AS INT64) - CAST(a AS INT64)",
        "a + NUMERIC '2.3' - NUMERIC '2.3'",
        "BIGNUMERIC '1.1' * (t.x - t.x)",
        "ABS(a) * b - b * ABS(a) + LENGTH(s)",
        "SUM(a) + SUM(b) - SUM(a)",
        "COALESCE(a, 1) * (b - 2)",
    ] {
        rewrite(expr);
    }

    for (left, right) in [
        ("a + b", "b + a"),
        ("a + (b + c)", "(a + b) + c"),
        ("a * (b + c)", "a * b + a * c"),
        ("(a + b) * (a - b)", "a * a - b * b"),
        ("-(a + b)", "-a - b"),
        ("a - (b - c)", "a - b + c"),
        ("a + 5 - 3", "a + 2"),
        ("a + a", "a * 2"),
        ("a - a", "a * 0"),
        ("a * (b - b)", "a * b * 0"),
        ("a + b - b", "a + b * 0"),
        ("a * a - a * a + a", "a"),
    ] {
        for (tag, table) in [("SQLPOLY", "t"), ("XPOLY", r#"${ref("t")}"#)] {
            let result = query(left, right, table);
            assert_eq!(result.status, SmtStatus::Proven, "{result:?}");
            assert!(result
                .assumptions
                .iter()
                .any(|s| s == EXACT_ARITHMETIC_ASSUMPTION));
            emit(tag, &parse_expr(left).unwrap(), &parse_expr(right).unwrap());
        }
    }
    for table in ["t", r#"${ref("t")}"#] {
        for (x, y) in [("a - a", "0"), ("a + b - b", "a"), ("a + b", "a - b")] {
            assert!(!query(x, y, table).proven());
        }
    }
    assert!(!query("a + b", "b + a", "${table()}").proven());

    let accepted = |s: &str| normalize(&parse_expr(s).unwrap(), &|_| Class::Exact).is_some();
    for s in [
        "a * 1.0",
        "a + 1e9",
        "a / b + c",
        "CAST(a AS FLOAT64) + b",
        "a * a * a * a * a * a * a * a * a",
        "9223372036854775807 * a + a",
        "9223372036854775807 * 2",
    ] {
        assert!(!accepted(s));
    }
    let sum = |n| {
        (0..n)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join(" + ")
    };
    assert!(accepted(&sum(64)));
    assert!(!accepted(&sum(65)));
}
