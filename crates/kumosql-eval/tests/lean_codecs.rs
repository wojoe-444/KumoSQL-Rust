//! Replay public SQL and SQLX conversion results in experiments/check_lean.py.
#[path = "lean_behavior/dual.rs"]
mod dual;

use dual::{db, int, run};
use kumosql_eval::{Database, EvalFailure, EvalType, Value};

fn scalars(s: &str) -> Vec<u32> {
    s.chars().map(u32::from).collect()
}

fn outputs(data: &Database, calls: &[(&str, EvalType)]) -> String {
    let out = calls
        .iter()
        .map(|(expr, ty)| {
            let payload = match run(data, expr) {
                Ok(Value::Null) => return ".null".to_owned(),
                Err(EvalFailure::RuntimeError(_)) => return "(.fail .runtime)".to_owned(),
                Err(EvalFailure::Unsupported(_)) => return "(.fail .unsupported)".to_owned(),
                Ok(Value::String(s)) if *ty == EvalType::String => format!("{:?}", scalars(&s)),
                Ok(Value::Bytes(b)) if *ty == EvalType::Bytes => format!("{b:?}"),
                Ok(Value::Int64(i)) if *ty == EvalType::Int64 => i.to_string(),
                Ok(Value::Array(v)) if *ty == EvalType::array(EvalType::Int64) => {
                    format!(
                        "{:?}",
                        v.iter().map(|n| n.as_i64().unwrap()).collect::<Vec<_>>()
                    )
                }
                other => panic!("{expr}: {other:?}"),
            };
            format!("(.val {payload})")
        })
        .collect::<Vec<_>>();
    format!("[{}]", out.join(","))
}

fn points(data: &Database, bytes: bool, tag: &str, terms: &str) {
    use EvalType::{Bytes, Int64, String};
    let convert = if bytes {
        ("CODE_POINTS_TO_BYTES(TO_CODE_POINTS(x))", Bytes)
    } else {
        ("CODE_POINTS_TO_STRING(TO_CODE_POINTS(x))", String)
    };
    let arrays = outputs(
        data,
        &[("TO_CODE_POINTS(x)", EvalType::array(Int64)), convert],
    );
    let mut firsts = vec![("ASCII(x)", Int64), ("SAFE.ASCII(x)", Int64)];
    if !bytes {
        firsts.push(("UNICODE(x)", Int64));
    }
    let firsts = outputs(data, &firsts);
    println!("{tag}POINTS example : CodecReplay.points {bytes} {terms} = ({arrays},{firsts}) := by decide +kernel");
}

fn encode(xs: &[u8]) {
    use EvalType::{Bytes, String};
    let data = db([("x", Bytes, Value::Bytes(xs.to_vec()))]);
    let out = outputs(
        &data,
        &[
            ("TO_HEX(x)", String),
            ("TO_BASE64(x)", String),
            ("FROM_HEX(TO_HEX(x))", Bytes),
            ("FROM_BASE64(TO_BASE64(x))", Bytes),
        ],
    );
    println!("ENCODE example : CodecReplay.encoders {xs:?} = {out} := by decide +kernel");
}

fn decode(s: &str) {
    use EvalType::Bytes;
    let data = db([("x", EvalType::String, Value::String(s.into()))]);
    let out = outputs(
        &data,
        &[
            ("FROM_HEX(x)", Bytes),
            ("SAFE.FROM_HEX(x)", Bytes),
            ("FROM_BASE64(x)", Bytes),
            ("SAFE.FROM_BASE64(x)", Bytes),
        ],
    );
    println!(
        "DECODE example : CodecReplay.decoders {:?} = {out} := by decide +kernel",
        scalars(s)
    );
}

fn utf8(xs: &[u8]) {
    use EvalType::String;
    let data = db([("x", EvalType::Bytes, Value::Bytes(xs.to_vec()))]);
    let out = outputs(
        &data,
        &[
            ("CAST(x AS STRING)", String),
            ("SAFE_CAST(x AS STRING)", String),
            ("SAFE_CONVERT_BYTES_TO_STRING(x)", String),
        ],
    );
    println!("UTF8 example : CodecReplay.utf8 {xs:?} = {out} := by decide +kernel");
}

fn binary() {
    encode(&[]);
    utf8(&[]);
    for b in 0..=255u8 {
        encode(&[b]);
        encode(&[b, !b]);
        encode(&[b, !b, b.rotate_left(3)]);
        utf8(&[b]);
        let data = db([("x", EvalType::Bytes, Value::Bytes(vec![b]))]);
        points(&data, true, "BYTE", &format!("[{b}]"));
    }
    for n in 0..=12u8 {
        let v = (0..n).map(|b| b.wrapping_mul(17)).collect::<Vec<_>>();
        if n >= 4 {
            encode(&v);
        }
        if n != 1 {
            let data = db([("x", EvalType::Bytes, Value::Bytes(v.clone()))]);
            points(&data, true, "BYTE", &format!("{v:?}"));
        }
    }
    for a in [
        0xc0, 0xc1, 0xc2, 0xdf, 0xe0, 0xe1, 0xed, 0xef, 0xf0, 0xf1, 0xf4, 0xf5,
    ] {
        for b in [0, 127, 128, 143, 144, 159, 160, 191, 192, 255] {
            utf8(&[a, b]);
            utf8(&[0x61, a, b, 0x80, 0x80, 0x62]);
        }
    }
    for s in [
        &[0xe1, 0x80, 0x41][..],
        &[0xf0, 0x90, 0x80],
        &[0xf0, 0x90, 0x80, 0x41],
        &[0x80, 0xff, 0x41],
        &[0xef, 0xbf, 0xbd],
        &[0xf4, 0x8f, 0xbf, 0xbf],
        &[0xc2, 0xa2, 0xe2, 0x82, 0xac, 0xff],
        &[0xc2, 0xa2, 0xe2, 0x82, 0xac, 0xe1, 0x80],
    ] {
        utf8(s);
    }
}

fn strings() {
    for c in 0..=127u8 {
        decode(&char::from(c).to_string());
    }
    for c in "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/".chars() {
        // All possible final sextets for either padding width, including nonzero spare bits.
        decode(&format!("A{c}=="));
        decode(&format!("AA{c}="));
    }
    for s in [
        "", "0AB", "abc", "aBcDeF", "DEF0", "00ff01", "0xFF", "g0", "aa bb", "雪", "====", "=AAA",
        "A=AA", "AA=A", "AA==AAAA", "AA", "AAA", "AAAAA", "Zg==", "Zg", "Zm8=", "Zm9v", "Zm9vYmFy",
        "-_==", "A A=", "AA==\n", "\0A==", "/w==",
    ] {
        decode(s);
    }
    for s in [
        "",
        "\0",
        "a\0",
        "\u{7f}",
        "\u{80}",
        "\u{7ff}",
        "\u{800}",
        "\u{d7ff}",
        "\u{e000}",
        "\u{fffd}",
        "\u{ffff}",
        "\u{10000}",
        "\u{10ffff}",
        "雪",
        "a雪😀",
        "e\u{301}",
    ] {
        let data = db([("x", EvalType::String, Value::String(s.into()))]);
        let xs = format!("{:?}", scalars(s));
        points(&data, false, "STR", &xs);
        let Value::Bytes(out) = run(&data, "CAST(x AS BYTES)").unwrap() else {
            panic!()
        };
        println!("TOUTF8 example : Utf8SQL.encode {xs} = {out:?} := by decide +kernel");
    }
}

fn from_array(ns: Option<&[Option<i64>]>) {
    use EvalType::{Bytes, String};
    let (input, term) = if let Some(ns) = ns {
        let input = Value::Array(
            ns.iter()
                .map(|n| n.map_or(Value::Null, Value::Int64))
                .collect(),
        );
        let args = ns.iter().copied().map(int).collect::<Vec<_>>().join(",");
        (input, format!("(some [{args}])"))
    } else {
        (Value::Null, "none".to_owned())
    };
    let data = db([("x", EvalType::array(EvalType::Int64), input)]);
    let out = outputs(
        &data,
        &[
            ("CODE_POINTS_TO_STRING(x)", String),
            ("SAFE.CODE_POINTS_TO_STRING(x)", String),
            ("CODE_POINTS_TO_BYTES(x)", Bytes),
            ("SAFE.CODE_POINTS_TO_BYTES(x)", Bytes),
        ],
    );
    println!("ARRAY example : CodePoints.observe {term} = {out} := by decide +kernel");
}

fn characters() {
    let nums = [
        i64::MIN,
        -1,
        0,
        1,
        65,
        127,
        128,
        255,
        256,
        0xd7ff,
        0xd800,
        0xdfff,
        0xe000,
        0xffff,
        0x10000,
        0x10ffff,
        0x110000,
        1 << 32,
        i64::MAX,
    ];
    from_array(None);
    from_array(Some(&[]));
    for n in nums {
        let data = db([("x", EvalType::Int64, Value::Int64(n))]);
        let out = outputs(
            &data,
            &[
                ("CHR(x)", EvalType::String),
                ("SAFE.CHR(x)", EvalType::String),
            ],
        );
        println!("CHR example : CodePoints.single ({n}) = {out} := by decide +kernel");
    }
    let nullable = nums.map(Some).into_iter().chain([None]);
    for a in nullable.clone() {
        for b in nullable.clone() {
            from_array(Some(&[a, b]));
        }
    }
}

#[test]
#[ignore = "run with experiments/check_lean.py"]
fn replay_codecs() {
    binary();
    strings();
    characters();
}
