//! Exercise both SQL entry points on synthetic Unicode and binary inputs.
#[path = "lean_behavior/dual.rs"]
mod dual;
use dual::{db, int, run};
use kumosql_eval::{Database, EvalFailure, EvalType, Value};

fn text(bytes: bool, s: &str) -> Value {
    if bytes {
        // Include raw octets that cannot appear in a UTF-8 string.
        Value::Bytes(
            s.as_bytes()
                .iter()
                .map(|&b| if b == b'!' { 255 } else { b })
                .collect(),
        )
    } else {
        Value::String(s.to_owned())
    }
}

fn units(v: &Value, bytes: bool) -> Vec<u32> {
    match v {
        Value::String(s) if !bytes => s.chars().map(u32::from).collect(),
        Value::Bytes(s) if bytes => s.iter().copied().map(u32::from).collect(),
        _ => panic!("incorrect text type"),
    }
}

fn results(data: &Database, exprs: &[&str], bytes: Option<bool>) -> String {
    let out = exprs
        .iter()
        .map(|expr| match run(data, expr) {
            Ok(Value::Null) => ".null".to_owned(),
            Ok(Value::Int64(i)) if bytes.is_none() => format!("(.val {i})"),
            Ok(v) => format!("(.val {:?})", units(&v, bytes.unwrap())),
            Err(EvalFailure::RuntimeError(_)) => "(.fail .runtime)".into(),
            Err(EvalFailure::Unsupported(_)) => "(.fail .unsupported)".into(),
            Err(e) => panic!("{expr}: {e:?}"),
        })
        .collect::<Vec<_>>();
    format!("[{}]", out.join(","))
}

fn slices(bytes: bool, ty: EvalType, tag: &str) {
    for s in [
        None,
        Some(""),
        Some("a"),
        Some("!雪😀"),
        Some("a\0e\u{301}z"),
    ] {
        let value = s.map_or(Value::Null, |x| text(bytes, x));
        let term = s.map_or_else(
            || "none".to_owned(),
            |_| format!("(some {:?})", units(&value, bytes)),
        );
        for p in [
            None,
            Some(i64::MIN),
            Some(-3),
            Some(-1),
            Some(0),
            Some(1),
            Some(2),
            Some(5),
            Some(i64::MAX),
        ] {
            for k in [
                None,
                Some(-1),
                Some(0),
                Some(1),
                Some(3),
                Some(1 << 32),
                Some(i64::MAX),
            ] {
                let data = db([
                    ("x", ty.clone(), value.clone()),
                    ("p", EvalType::Int64, p.map_or(Value::Null, Value::Int64)),
                    ("k", EvalType::Int64, k.map_or(Value::Null, Value::Int64)),
                ]);
                let out = results(
                    &data,
                    &[
                        "SUBSTR(x,p,k)",
                        "SUBSTRING(x,p,k)",
                        "SAFE.SUBSTR(x,p,k)",
                        "SUBSTR(x,p)",
                        "LEFT(x,k)",
                        "RIGHT(x,k)",
                    ],
                    Some(bytes),
                );
                println!("{tag}SLICE example : TextSlice.observe {term} {} {} = {out} := by decide +kernel", int(p),int(k));
            }
        }
    }
}

fn patterns(bytes: bool, ty: EvalType, tag: &str) {
    for (s, d) in [
        ("", ""),
        ("", "a"),
        ("!", ""),
        ("aaaa", "aa"),
        ("banana", "ana"),
        ("a::b::::", "::"),
        ("ab", "abc"),
        ("雪!雪", "雪"),
        ("e\u{301}", "\u{301}"),
        ("a\0b\0", "\0"),
        ("!a!!", "!"),
        ("😀𝄞😀", "😀"),
    ] {
        let col = |name: &'static str, s: &str| (name, ty.clone(), text(bytes, s));
        let x = || col("x", s);
        let y = || col("d", d);
        let a = units(&x().2, bytes);
        let b = units(&y().2, bytes);
        let data = db([x(), y()]);
        let mut lengths = vec!["LENGTH(x)", "BYTE_LENGTH(x)", "OCTET_LENGTH(x)"];
        if !bytes {
            lengths.extend(["CHAR_LENGTH(x)", "CHARACTER_LENGTH(x)"]);
        }
        let lengths = lengths
            .into_iter()
            .map(|e| run(&data, e).unwrap().as_i64().unwrap())
            .collect::<Vec<_>>();
        let joined = ["REVERSE(x)", "CONCAT(x,d)", "x || d", "CONCAT(x,d,x)"]
            .map(|e| units(&run(&data, e).unwrap(), bytes));
        println!("{tag}BASIC example : TextSize.basics {bytes} {a:?} {b:?} = ({lengths:?},{joined:?}) := by decide +kernel");
        for r in ["", "!雪"] {
            let data = db([x(), y(), col("r", r)]);
            let c = units(&text(bytes, r), bytes);
            let Value::Array(parts) = run(&data, "SPLIT(x,d)").unwrap() else {
                panic!()
            };
            let fields = parts.iter().map(|v| units(v, bytes)).collect::<Vec<_>>();
            let replaced = units(&run(&data, "REPLACE(x,d,r)").unwrap(), bytes);
            let boolean = |expr| match run(&data, expr).unwrap() {
                Value::Bool(v) => v,
                _ => panic!(),
            };
            let start = boolean("STARTS_WITH(x,d)");
            let end = boolean("ENDS_WITH(x,d)");
            println!("{tag}SPLIT example : TextSplit.observe {a:?} {b:?} {c:?} = ({fields:?},{replaced:?},{start},{end}) := by decide +kernel");
        }
        for k in [-1, 0, 1, 3, 8, 1 << 32, i64::MAX] {
            let data = db([x(), y(), ("k", EvalType::Int64, Value::Int64(k))]);
            let out = results(
                &data,
                &[
                    "LPAD(x,k,d)",
                    "RPAD(x,k,d)",
                    "LPAD(x,k)",
                    "RPAD(x,k)",
                    "REPEAT(x,k)",
                ],
                Some(bytes),
            );
            println!("{tag}PAD example : TextSize.observe {bytes} {a:?} {b:?} ({k}) = {out} := by decide +kernel");
        }
        for p in [i64::MIN, -5, -2, -1, 0, 1, 2, 5, (1 << 32) + 1] {
            for k in [0, 1, 2, 3, i64::MAX] {
                let data = db([
                    x(),
                    y(),
                    ("p", EvalType::Int64, Value::Int64(p)),
                    ("k", EvalType::Int64, Value::Int64(k)),
                ]);
                let out = results(
                    &data,
                    &[
                        "INSTR(x,d,p,k)",
                        "SAFE.INSTR(x,d,p,k)",
                        "INSTR(x,d,p)",
                        "INSTR(x,d)",
                        "STRPOS(x,d)",
                    ],
                    None,
                );
                println!("{tag}SEARCH example : TextSearch.observe {a:?} {b:?} ({p}) ({k}) = {out} := by decide +kernel");
            }
        }
    }
}

fn limits(bytes: bool, ty: EvalType, tag: &str) {
    let inputs = if bytes {
        &["!"][..]
    } else {
        &["a", "ø", "雪", "😀"][..]
    };
    for s in inputs {
        let value = text(bytes, s);
        let unit = units(&value, bytes)[0];
        let threshold = if bytes {
            1_000_000
        } else {
            1_000_000 / s.len() as i64
        };
        for k in [threshold, threshold + 1, 1_048_576, 1_048_577] {
            let data = db([
                ("x", ty.clone(), value.clone()),
                ("k", EvalType::Int64, Value::Int64(k)),
            ]);
            let out = results(
                &data,
                &[
                    "BYTE_LENGTH(REPEAT(x,k))",
                    "BYTE_LENGTH(LPAD(x,k,x))",
                    "BYTE_LENGTH(RPAD(x,k,x))",
                ],
                None,
            );
            println!("{tag}LIMIT example : TextSize.limits {bytes} {unit} {k} = {out} := by decide +kernel");
        }
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_text() {
    for (bytes, ty, tag) in [
        (false, EvalType::String, "STR"),
        (true, EvalType::Bytes, "BYTE"),
    ] {
        slices(bytes, ty.clone(), tag);
        limits(bytes, ty.clone(), tag);
        patterns(bytes, ty, tag);
    }
}
