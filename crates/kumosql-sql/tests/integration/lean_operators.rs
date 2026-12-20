//! Opt-in comparison between the Rust operator grammar and the Lean stack parser.
use kumosql_sql::{
    expr_to_sql, parse_expr, sqlx::content_sentinel, tokenize, tokenize_with_trivia,
    BinaryOperator as B, Expr, LikePatterns, LikeQuantifier, UnaryOperator as U,
};

const OPS: [B; 18] = [
    B::Or,
    B::And,
    B::Eq,
    B::NotEq,
    B::Lt,
    B::LtEq,
    B::Gt,
    B::GtEq,
    B::BitOr,
    B::BitXor,
    B::BitAnd,
    B::ShiftLeft,
    B::ShiftRight,
    B::Plus,
    B::Minus,
    B::Multiply,
    B::Divide,
    B::Concat,
];

fn binary(op: B) -> &'static str {
    match op {
        B::Or => ".disj",
        B::And => ".conj",
        B::Eq => ".eq",
        B::NotEq => ".ne",
        B::Lt => ".lt",
        B::LtEq => ".le",
        B::Gt => ".gt",
        B::GtEq => ".ge",
        B::BitOr => ".bitOr",
        B::BitXor => ".bitXor",
        B::BitAnd => ".bitAnd",
        B::ShiftLeft => ".shl",
        B::ShiftRight => ".shr",
        B::Plus => ".add",
        B::Minus => ".sub",
        B::Multiply => ".mul",
        B::Divide => ".div",
        B::Concat => ".concat",
    }
}

fn list_payload(list: &[Expr]) {
    assert_eq!(list, [Expr::ident("b"), Expr::ident("c")]);
}

fn tree(e: &Expr) -> String {
    match e {
        Expr::Identifier(id) => {
            let leaf = ["a", "b", "c", "d"]
                .iter()
                .position(|&x| x == id.value)
                .unwrap();
            format!("(.leaf {leaf})")
        }
        Expr::Nested(x) => format!("(.nested {})", tree(x)),
        Expr::UnaryOp { op, expr } => {
            let u = match op {
                U::Minus => ".neg",
                U::Plus => ".pos",
                U::BitNot => ".bitNot",
                U::Not => ".logicalNot",
            };
            format!("(.unary {u} {})", tree(expr))
        }
        Expr::BinaryOp { left, op, right } => {
            format!("(.binary {} {} {})", binary(*op), tree(left), tree(right))
        }
        Expr::Like {
            expr,
            negated,
            pattern,
        } => format!(
            "(.binary (.like {negated}) {} {})",
            tree(expr),
            tree(pattern)
        ),
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => format!(
            "(.binary (.distinct {negated}) {} {})",
            tree(left),
            tree(right)
        ),
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => format!(
            "(.between {negated} {} {} {})",
            tree(expr),
            tree(low),
            tree(high)
        ),
        Expr::IsNull { expr, negated } => format!("(.test (.isNull {negated}) {})", tree(expr)),
        Expr::IsBool {
            expr,
            value,
            negated,
        } => {
            let v = value.map_or("none".into(), |b| format!("(some {b})"));
            format!("(.test (.isBool {negated} {v}) {})", tree(expr))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            list_payload(list);
            format!("(.test (.inList {negated} 0) {})", tree(expr))
        }
        Expr::LikeQuantified {
            expr,
            negated,
            quantifier,
            patterns: LikePatterns::List(list),
        } => {
            list_payload(list);
            let q = match quantifier {
                LikeQuantifier::Any => 0,
                LikeQuantifier::Some => 1,
                LikeQuantifier::All => 2,
            };
            format!("(.test (.quantifiedLike {negated} {q}) {})", tree(expr))
        }
        other => panic!("unexpected expression {other:?}"),
    }
}

// Classify the lexer's output without consulting the parse tree. Only
// the fixed list (b, c) occurs as a delimited payload in this corpus.
fn tokens(sql: &str) -> String {
    let lexed = tokenize(sql).unwrap();
    let mut words = lexed.iter().map(|t| t.text.as_str()).peekable();
    let mut out = Vec::new();
    let mut need = true;
    while let Some(mut w) = words.next() {
        let neg = !need && w == "NOT";
        if neg {
            w = words.next().unwrap();
            assert!(matches!(w, "BETWEEN" | "LIKE" | "IN"));
        }
        let (tok, next) = match w {
            "a" | "b" | "c" | "d" => (format!(".atom {}", w.as_bytes()[0] - b'a'), false),
            "(" => (".left".into(), true),
            ")" => (".right".into(), false),
            "-" if need => (".pre .neg".into(), true),
            "+" if need => (".pre .pos".into(), true),
            "NOT" => (".pre .logicalNot".into(), true),
            "~" => (".pre .bitNot".into(), true),
            "BETWEEN" => (format!(".rangeOp {neg}"), true),
            "IS" => {
                let n = words.next_if_eq(&"NOT").is_some();
                match words.next().unwrap() {
                    "NULL" => (format!(".post (.isNull {n})"), false),
                    "TRUE" => (format!(".post (.isBool {n} (some true))"), false),
                    "FALSE" => (format!(".post (.isBool {n} (some false))"), false),
                    "UNKNOWN" => (format!(".post (.isBool {n} none)"), false),
                    "DISTINCT" => {
                        assert_eq!(words.next(), Some("FROM"));
                        (format!(".inf (.distinct {n})"), true)
                    }
                    _ => panic!("unrecognized IS predicate"),
                }
            }
            "LIKE" if !matches!(words.peek(), Some(&("ANY" | "SOME" | "ALL"))) => {
                (format!(".inf (.like {neg})"), true)
            }
            "IN" | "LIKE" => {
                let test = if w == "IN" {
                    format!(".inList {neg} 0")
                } else {
                    let q = match words.next().unwrap() {
                        "ANY" => 0,
                        "SOME" => 1,
                        "ALL" => 2,
                        _ => unreachable!(),
                    };
                    format!(".quantifiedLike {neg} {q}")
                };
                for item in ["(", "b", ",", "c", ")"] {
                    assert_eq!(words.next(), Some(item));
                }
                (format!(".post ({test})"), false)
            }
            "<>" => (".inf .ne".into(), true),
            _ => {
                let op = OPS.into_iter().find(|op| op.as_str() == w).unwrap();
                (format!(".inf {}", binary(op)), true)
            }
        };
        out.push(tok);
        need = next;
    }
    format!("[{}]", out.join(", "))
}

fn interpolate(sql: &str, sentinel: bool) -> String {
    tokenize_with_trivia(sql)
        .unwrap()
        .into_iter()
        .map(|t| {
            if matches!(t.text.as_str(), "a" | "b" | "c" | "d") {
                let original = format!("${{{}}}", t.text);
                if sentinel {
                    content_sentinel(&original)
                } else {
                    original
                }
            } else {
                t.text
            }
        })
        .collect()
}

fn printed(expr: &Expr) -> (String, Expr) {
    let text = expr_to_sql(expr);
    let reparsed = parse_expr(&text).unwrap();
    assert_eq!(expr_to_sql(&reparsed), text);
    (text, reparsed)
}

fn source(sql: &str) {
    let expr = parse_expr(sql).unwrap();
    let (text, reparsed) = printed(&expr);
    // Each SQLX placeholder must land in exactly the same position as
    // the corresponding content sentinel, including inside list payloads.
    let sqlx = parse_expr(&interpolate(sql, false)).unwrap();
    assert_eq!(sqlx, parse_expr(&interpolate(sql, true)).unwrap());
    assert_eq!(printed(&sqlx).0, interpolate(&text, true));
    let e = tree(&expr);
    println!("OPERATOR example : (parse {}, printTokens {e}, layout {e}) = (some {e}, {}, {}) := by decide +kernel",
        tokens(sql), tokens(&text), tree(&reparsed));
}

fn built(expr: Expr) {
    let (text, reparsed) = printed(&expr);
    let e = tree(&expr);
    println!(
        "OPERATOR example : (printTokens {e}, layout {e}) = ({}, {}) := by decide +kernel",
        tokens(&text),
        tree(&reparsed)
    );
}

#[test]
fn printing_can_add_grouping() {
    let e = parse_expr("a = NOT b").unwrap();
    let (text, reparsed) = printed(&e);
    assert_eq!(text, "a = (NOT b)");
    assert_ne!(e, reparsed);
    assert!(matches!(reparsed, Expr::BinaryOp {right, ..} if matches!(*right, Expr::Nested(_))));
    assert_eq!(printed(&parse_expr("- -a").unwrap()).0, "- -a");
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_operators() {
    let prefixes = ["-", "+", "~", "NOT"];
    for op in OPS {
        println!(
            "OPERATOR example : Binary.power {} = {} := by decide +kernel",
            binary(op),
            op.precedence()
        );
        let p = op.as_str();
        for other in OPS {
            source(&format!("a {p} b {} c", other.as_str()));
            let [a, b, c] = ["a", "b", "c"].map(Expr::ident);
            built(Expr::binary(
                Expr::binary(a.clone(), op, b.clone()),
                other,
                c.clone(),
            ));
            built(Expr::binary(a, op, Expr::binary(b, other, c)));
        }
        for u in prefixes {
            source(&format!("{u} a {p} b"));
            source(&format!("a {p} {u} b"));
        }
    }
    for u in prefixes {
        for v in prefixes {
            source(&format!("{u} {v} a"));
        }
    }
    for n in ["", "NOT "] {
        for test in ["NULL", "TRUE", "FALSE", "UNKNOWN"] {
            source(&format!("NOT a IS {n}{test} AND d"));
        }
        for test in [
            "IN (b, c)",
            "LIKE ANY (b, c)",
            "LIKE SOME (b, c)",
            "LIKE ALL (b, c)",
            "LIKE b + c",
            "BETWEEN b AND c",
            "BETWEEN (b OR c) AND (d = a)",
        ] {
            source(&format!("a {n}{test} AND d"));
        }
        source(&format!("a IS {n}DISTINCT FROM b + c OR d"));
    }
    for sql in [
        "a <> b",
        "((a))",
        "(a + b) * c",
        "a - (b - c)",
        "a BETWEEN b AND c IS NULL",
        "a BETWEEN NOT b AND NOT c",
        "NOT (a AND b) OR c",
        "(a OR b) LIKE c",
    ] {
        source(sql);
    }
    for sql in [
        "a +",
        "(a",
        "a)",
        "a BETWEEN b OR c",
        "a BETWEEN b AND",
        "NOT",
        "a + * b",
        "a b",
        "a AND (b OR)",
        "a LIKE",
    ] {
        assert!(parse_expr(sql).is_err(), "{sql}");
        assert!(parse_expr(&interpolate(sql, false)).is_err(), "{sql}");
        println!(
            "OPERATOR example : parse {} = none := by decide +kernel",
            tokens(sql)
        );
    }
}
