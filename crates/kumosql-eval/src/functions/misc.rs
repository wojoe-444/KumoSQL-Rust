//! Conditionals (IF, IFNULL, NULLIF, COALESCE, ZEROIFNULL), errors (ERROR, IFERROR, ISERROR, NULLIFERROR),
//! nondeterministic functions, JSON (TO_JSON_STRING, JSON_VALUE, JSON_QUERY and the legacy JSON_EXTRACT pair) and
//! digests (MD5, SHA1, SHA256, SHA512, and FARM_FINGERPRINT through an exact port of FarmHash `Fingerprint64`).
//! TYPEOF is declined: this evaluator cannot be sure that BigQuery has the function.

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use sha2::Digest;

use super::{bad_signature, coerce_to, Call};
use crate::aggregates;
use crate::engine::{Compiler, Cx};
use crate::error::{anal, rt, unsup, EvalFailure};
use crate::runtime::{bool_of, lift1, CExpr, ExprFn, Lit, R};
use crate::types::EvalType;
use crate::value::{self as v, Value};

pub(crate) fn call(c: &Compiler, call: &Call, cx: &Cx) -> R<Option<CExpr>> {
    let name = call.name.as_str();
    Ok(Some(match name {
        "IF" => {
            call.arity(3, 3)?;
            let cond = call.arg(c, 0, cx)?;
            let cond = if cond.lit == Lit::Null {
                c.coerce(&cond, &EvalType::Bool, "")?
            } else if cond.ty != EvalType::Bool {
                return Err(anal(format!("IF needs a BOOL condition, got {}", cond.ty)));
            } else {
                cond
            };
            let (t, unified) = c.unify(&[call.arg(c, 1, cx)?, call.arg(c, 2, cx)?], "IF")?;
            let (cf, tf, ef) = (cond.f.clone(), unified[0].f.clone(), unified[1].f.clone());
            CExpr::from_fn(t, move |env| {
                if bool_of(&cf(env)?) == Some(true) {
                    tf(env)
                } else {
                    ef(env)
                }
            })
        }
        "COALESCE" | "IFNULL" => {
            if name == "IFNULL" {
                call.arity(2, 2)?;
            } else {
                call.arity(1, usize::MAX)?;
            }
            let (t, unified) = c.unify(&call.args(c, cx)?, name)?;
            let fns: Vec<ExprFn> = unified.iter().map(|e| e.f.clone()).collect();
            CExpr::from_fn(t, move |env| {
                for f in &fns {
                    let x = f(env)?;
                    if !x.is_null() {
                        return Ok(x);
                    }
                }
                Ok(Value::Null)
            })
        }
        "NULLIF" => {
            call.arity(2, 2)?;
            let (t, unified) = c.unify(&call.args(c, cx)?, "NULLIF")?;
            if !t.equatable() {
                return Err(anal(format!("NULLIF is not defined for {t}")));
            }
            let (fa, fb) = (unified[0].f.clone(), unified[1].f.clone());
            CExpr::from_fn(t, move |env| {
                let x = fa(env)?;
                if x.is_null() {
                    return Ok(Value::Null);
                }
                Ok(if v::sql_equal(&x, &fb(env)?)? == Some(true) {
                    Value::Null
                } else {
                    x
                })
            })
        }
        "ZEROIFNULL" | "NULLIFZERO" => {
            call.arity(1, 1)?;
            let mut a = call.arg(c, 0, cx)?;
            if a.lit == Lit::Null {
                a = c.coerce(&a, &EvalType::Int64, "")?;
            }
            let zero = match a.ty {
                EvalType::Int64 => Value::Int64(0),
                EvalType::Float64 => Value::Float64(0.0),
                EvalType::Numeric => v::num_value(0)?,
                _ => return Err(bad_signature(name, &[a])),
            };
            let f = a.f.clone();
            let to_zero = name == "ZEROIFNULL";
            CExpr::from_fn(a.ty.clone(), move |env| {
                let x = f(env)?;
                if to_zero {
                    return Ok(if x.is_null() { zero.clone() } else { x });
                }
                if !x.is_null() && v::sql_equal(&x, &zero)? == Some(true) {
                    return Ok(Value::Null);
                }
                Ok(x)
            })
        }
        "ERROR" => {
            call.arity(1, 1)?;
            let message = coerce_to(c, "ERROR", &call.arg(c, 0, cx)?, &EvalType::String)?;
            let f = message.f.clone();
            let mut out = CExpr::from_fn(EvalType::Int64, move |env| match f(env)? {
                Value::String(m) => Err(rt(m)),
                _ => Err(unsup("ERROR(NULL)")),
            });
            // ERROR returns a value of any type: it is typed like an untyped NULL
            out.lit = Lit::Null;
            out
        }
        "NULLIFERROR" => {
            call.arity(1, 1)?;
            let a = call.arg(c, 0, cx)?;
            let f = a.f.clone();
            CExpr::from_fn(a.ty.clone(), move |env| match f(env) {
                Err(EvalFailure::RuntimeError(_)) => Ok(Value::Null),
                other => other,
            })
        }
        "ISERROR" => {
            call.arity(1, 1)?;
            let f = call.arg(c, 0, cx)?.f.clone();
            CExpr::from_fn(EvalType::Bool, move |env| match f(env) {
                Err(EvalFailure::RuntimeError(_)) => Ok(Value::Bool(true)),
                Err(other) => Err(other),
                Ok(_) => Ok(Value::Bool(false)),
            })
        }
        "IFERROR" => {
            call.arity(2, 2)?;
            let (t, unified) = c.unify(&call.args(c, cx)?, "IFERROR")?;
            let (af, ff) = (unified[0].f.clone(), unified[1].f.clone());
            CExpr::from_fn(t, move |env| match af(env) {
                Err(EvalFailure::RuntimeError(_)) => ff(env),
                other => other,
            })
        }
        "GENERATE_UUID" => {
            call.arity(0, 0)?;
            CExpr::from_fn(EvalType::String, |env| {
                env.ctx.nondet("GENERATE_UUID");
                let n = env.ctx.now_micros() as u128 ^ 0x5bd1_e995_u128.rotate_left(17);
                Ok(Value::String(format!(
                    "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
                    (n >> 32) as u32,
                    (n >> 16) as u16,
                    (n & 0xfff) as u16,
                    ((n >> 4) & 0xfff) as u16,
                    (n & 0xffff_ffff_ffff) as u64
                )))
            })
        }
        "RAND" => {
            call.arity(0, 0)?;
            CExpr::from_fn(EvalType::Float64, |env| {
                env.ctx.nondet("RAND");
                let n = env.ctx.now_micros() as u64;
                Ok(Value::Float64((n % 1_000_003) as f64 / 1_000_003.0))
            })
        }
        "GROUPING" => aggregates::grouping(c, &call.raw, cx)?,
        "TO_JSON_STRING" => {
            call.arity(1, 2)?;
            let value = call.arg(c, 0, cx)?;
            if call.len() == 2 {
                let pretty = call.arg(c, 1, cx)?;
                if pretty.literal_value() != Some(&Value::Bool(false)) {
                    return Err(unsup("TO_JSON_STRING with a pretty-print argument"));
                }
            }
            if value.lit == Lit::Null {
                return Ok(Some(CExpr::from_fn(EvalType::String, |_| {
                    Ok(Value::String("null".into()))
                })));
            }
            check_json_writable(&value.ty)?;
            let f = value.f.clone();
            CExpr::from_fn(EvalType::String, move |env| {
                Ok(Value::String(write_json(&f(env)?)?))
            })
        }
        "JSON_VALUE" | "JSON_EXTRACT_SCALAR" | "JSON_QUERY" | "JSON_EXTRACT" => {
            json_function(c, call, cx)?
        }
        "MD5" | "SHA1" | "SHA256" | "SHA512" => {
            call.arity(1, 1)?;
            let mut a = call.arg(c, 0, cx)?;
            if a.lit == Lit::Null {
                a = c.coerce(&a, &EvalType::Bytes, "")?;
            }
            if !matches!(a.ty, EvalType::String | EvalType::Bytes) {
                return Err(bad_signature(name, &[a]));
            }
            let algorithm = name.to_string();
            lift1(&a, EvalType::Bytes, move |x, _| {
                let data: Vec<u8> = match x {
                    Value::String(s) => s.into_bytes(),
                    Value::Bytes(b) => b,
                    _ => return Ok(Value::Null),
                };
                Ok(Value::Bytes(match algorithm.as_str() {
                    "MD5" => md5(&data).to_vec(),
                    "SHA1" => sha1(&data).to_vec(),
                    "SHA256" => sha2::Sha256::digest(&data).to_vec(),
                    _ => sha2::Sha512::digest(&data).to_vec(),
                }))
            })
        }
        "FARM_FINGERPRINT" => {
            call.arity(1, 1)?;
            let mut a = call.arg(c, 0, cx)?;
            if a.lit == Lit::Null {
                a = c.coerce(&a, &EvalType::String, "")?;
            }
            if !matches!(a.ty, EvalType::String | EvalType::Bytes) {
                return Err(bad_signature(name, &[a]));
            }
            lift1(&a, EvalType::Int64, |x, _| {
                Ok(match x {
                    Value::String(s) => {
                        Value::Int64(crate::farmhash::farm_fingerprint(s.as_bytes()))
                    }
                    Value::Bytes(b) => Value::Int64(crate::farmhash::farm_fingerprint(&b)),
                    _ => Value::Null,
                })
            })
        }
        "TYPEOF" => {
            return Err(unsup(
                "TYPEOF (not a BigQuery function this evaluator can confirm)",
            ))
        }
        _ => return Ok(None),
    }))
}

// --- JSON --------------------------------------------------------------------------------------------------------

/// A JSON value parsed without accepting duplicate object keys (engines disagree on which one wins).
struct NoDup(serde_json::Value);

impl<'de> Deserialize<'de> for NoDup {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(NoDupVisitor)
    }
}

struct NoDupVisitor;

impl<'de> Visitor<'de> for NoDupVisitor {
    type Value = NoDup;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, b: bool) -> Result<NoDup, E> {
        Ok(NoDup(serde_json::Value::Bool(b)))
    }

    fn visit_i64<E>(self, n: i64) -> Result<NoDup, E> {
        Ok(NoDup(serde_json::Value::from(n)))
    }

    fn visit_u64<E>(self, n: u64) -> Result<NoDup, E> {
        Ok(NoDup(serde_json::Value::from(n)))
    }

    fn visit_f64<E>(self, n: f64) -> Result<NoDup, E> {
        Ok(NoDup(serde_json::Value::from(n)))
    }

    fn visit_str<E>(self, s: &str) -> Result<NoDup, E> {
        Ok(NoDup(serde_json::Value::String(s.to_string())))
    }

    fn visit_string<E>(self, s: String) -> Result<NoDup, E> {
        Ok(NoDup(serde_json::Value::String(s)))
    }

    fn visit_unit<E>(self) -> Result<NoDup, E> {
        Ok(NoDup(serde_json::Value::Null))
    }

    fn visit_none<E>(self) -> Result<NoDup, E> {
        Ok(NoDup(serde_json::Value::Null))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<NoDup, A::Error> {
        let mut out = Vec::new();
        while let Some(NoDup(x)) = seq.next_element()? {
            out.push(x);
        }
        Ok(NoDup(serde_json::Value::Array(out)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<NoDup, A::Error> {
        let mut out = serde_json::Map::new();
        while let Some((k, NoDup(x))) = map.next_entry::<String, NoDup>()? {
            if out.contains_key(&k) {
                return Err(serde::de::Error::custom("duplicate key"));
            }
            out.insert(k, x);
        }
        Ok(NoDup(serde_json::Value::Object(out)))
    }
}

pub(crate) fn parse_json(text: &str) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_str::<NoDup>(text).map(|n| n.0)
}

enum Step {
    Key(String),
    Index(usize),
}

fn parse_path(path: &str, legacy: bool) -> R<Vec<Step>> {
    let bad = || unsup(format!("JSON path {path:?}"));
    let chars: Vec<char> = path.chars().collect();
    if chars.first() != Some(&'$') {
        return Err(rt(format!("Invalid JSONPath: {path}")));
    }
    let mut i = 1;
    let mut steps = Vec::new();
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    while i < chars.len() {
        match chars[i] {
            '.' => {
                i += 1;
                if i < chars.len() && chars[i] == '"' && !legacy {
                    let mut j = i + 1;
                    let mut name = String::new();
                    while j < chars.len() && chars[j] != '"' {
                        if chars[j] == '\\' {
                            return Err(bad());
                        }
                        name.push(chars[j]);
                        j += 1;
                    }
                    if j >= chars.len() {
                        return Err(bad());
                    }
                    steps.push(Step::Key(name));
                    i = j + 1;
                } else {
                    let start = i;
                    while i < chars.len() && ident(chars[i]) {
                        i += 1;
                    }
                    if i == start {
                        return Err(bad());
                    }
                    steps.push(Step::Key(chars[start..i].iter().collect()));
                }
            }
            '[' => {
                let close = chars[i..].iter().position(|c| *c == ']').ok_or_else(bad)? + i;
                let inner: String = chars[i + 1..close].iter().collect();
                if let Ok(n) = inner.trim().parse::<usize>() {
                    steps.push(Step::Index(n));
                } else if legacy
                    && inner.len() >= 2
                    && inner.starts_with('\'')
                    && inner.ends_with('\'')
                {
                    let name = &inner[1..inner.len() - 1];
                    if name.contains(['\'', '\\']) {
                        return Err(bad());
                    }
                    steps.push(Step::Key(name.to_string()));
                } else {
                    return Err(bad());
                }
                i = close + 1;
            }
            _ => return Err(bad()),
        }
    }
    Ok(steps)
}

fn select<'a>(root: &'a serde_json::Value, steps: &[Step]) -> Option<&'a serde_json::Value> {
    let mut cur = root;
    for s in steps {
        cur = match (s, cur) {
            (Step::Key(k), serde_json::Value::Object(m)) => m.get(k)?,
            (Step::Index(i), serde_json::Value::Array(a)) => a.get(*i)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn scalar_text(x: &serde_json::Value) -> R<Option<String>> {
    Ok(match x {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        serde_json::Value::Number(_) => {
            return Err(unsup(
                "JSON_VALUE of a non-integer number (its text form is not certain)",
            ))
        }
        serde_json::Value::Null | serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            None
        }
    })
}

fn compact_json(x: &serde_json::Value) -> R<String> {
    Ok(match x {
        serde_json::Value::Null => return Err(unsup("JSON_QUERY selecting a JSON null")),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        serde_json::Value::Number(_) => return Err(unsup("JSON_QUERY of a non-integer number")),
        serde_json::Value::String(s) => {
            if s.chars().any(|c| !(' '..='~').contains(&c)) {
                return Err(unsup(
                    "JSON_QUERY of a string with control or non-ASCII characters",
                ));
            }
            serde_json::to_string(s).unwrap_or_default()
        }
        serde_json::Value::Array(items) => {
            let parts = items
                .iter()
                .map(|i| {
                    if i.is_null() {
                        Ok("null".to_string())
                    } else {
                        compact_json(i)
                    }
                })
                .collect::<R<Vec<_>>>()?;
            format!("[{}]", parts.join(","))
        }
        serde_json::Value::Object(m) => {
            if m.len() > 1 {
                return Err(unsup(
                    "JSON_QUERY of an object with several keys (key order)",
                ));
            }
            let parts = m
                .iter()
                .map(|(k, i)| {
                    let val = if i.is_null() {
                        "null".to_string()
                    } else {
                        compact_json(i)?
                    };
                    Ok(format!(
                        "{}:{val}",
                        compact_json(&serde_json::Value::String(k.clone()))?
                    ))
                })
                .collect::<R<Vec<_>>>()?;
            format!("{{{}}}", parts.join(","))
        }
    })
}

fn json_function(c: &Compiler, call: &Call, cx: &Cx) -> R<CExpr> {
    call.arity(1, 2)?;
    let name = call.name.clone();
    let legacy = name.starts_with("JSON_EXTRACT");
    let scalar = name == "JSON_VALUE" || name == "JSON_EXTRACT_SCALAR";
    let mut input = call.arg(c, 0, cx)?;
    if input.lit == Lit::Null {
        input = c.coerce(&input, &EvalType::String, "")?;
    }
    if !matches!(input.ty, EvalType::String | EvalType::Json) {
        return Err(bad_signature(&name, &[input]));
    }
    let path = if call.len() == 2 {
        let p = coerce_to(c, &name, &call.arg(c, 1, cx)?, &EvalType::String)?;
        match p.literal_value() {
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(unsup(format!("{name} with a NULL path"))),
            None => return Err(unsup(format!("{name} with a path that is not a literal"))),
        }
    } else {
        "$".to_string()
    };
    let steps = parse_path(&path, legacy)?;
    let json_out = input.ty == EvalType::Json && !scalar;
    let out_type = if json_out {
        EvalType::Json
    } else {
        EvalType::String
    };
    let f = input.f.clone();
    Ok(CExpr::from_fn(out_type, move |env| {
        let root = match f(env)? {
            Value::Null => return Ok(Value::Null),
            Value::String(s) => parse_json(&s)
                .map_err(|_| unsup(format!("{name} of text that is not valid JSON")))?,
            Value::Json(j) => j,
            _ => return Ok(Value::Null),
        };
        let Some(selected) = select(&root, &steps) else {
            return Ok(Value::Null);
        };
        if scalar {
            return Ok(scalar_text(selected)?.map_or(Value::Null, Value::String));
        }
        if json_out {
            return Ok(Value::Json(selected.clone()));
        }
        Ok(Value::String(compact_json(selected)?))
    }))
}

fn json_string(text: &str) -> R<String> {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            '\u{7f}' => return Err(unsup("TO_JSON_STRING of a string with a DEL character")),
            c => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

fn check_json_writable(t: &EvalType) -> R<()> {
    match t {
        EvalType::Bool | EvalType::Int64 | EvalType::String => Ok(()),
        EvalType::Array(e) => check_json_writable(e),
        EvalType::Struct(fields) => {
            if fields.iter().any(|(n, _)| n.as_deref().is_none_or_empty()) {
                return Err(unsup("TO_JSON_STRING of a struct with unnamed fields"));
            }
            fields.iter().try_for_each(|(_, t)| check_json_writable(t))
        }
        other => Err(unsup(format!("TO_JSON_STRING of {other}"))),
    }
}

trait NoneOrEmpty {
    fn is_none_or_empty(&self) -> bool;
}

impl NoneOrEmpty for Option<&str> {
    fn is_none_or_empty(&self) -> bool {
        self.map_or(true, str::is_empty)
    }
}

fn write_json(x: &Value) -> R<String> {
    Ok(match x {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int64(i) => i.to_string(),
        Value::String(s) => json_string(s)?,
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(write_json)
                .collect::<R<Vec<_>>>()?
                .join(",")
        ),
        Value::Struct(fields) => format!(
            "{{{}}}",
            fields
                .iter()
                .map(|(n, val)| Ok(format!(
                    "{}:{}",
                    json_string(n.as_deref().unwrap_or(""))?,
                    write_json(val)?
                )))
                .collect::<R<Vec<_>>>()?
                .join(",")
        ),
        other => return Err(unsup(format!("TO_JSON_STRING of {other:?}"))),
    })
}

// --- digests -----------------------------------------------------------------------------------------------------

fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let k = &K;
    let (mut a0, mut b0, mut c0, mut d0) =
        (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = chunk
            .chunks(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    for (i, w) in [a0, b0, c0, d0].iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    out
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((b & c) | (!b & d), 0x5A827999),
                1 => (b ^ c ^ d, 0x6ED9EBA1),
                2 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, w) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests() {
        assert_eq!(hex::encode(md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(
            hex::encode(md5(b"The quick brown fox jumps over the lazy dog")),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
        assert_eq!(
            hex::encode(sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }

    #[test]
    fn duplicate_json_keys_are_refused() {
        assert!(parse_json(r#"{"a":1,"a":2}"#).is_err());
        assert!(parse_json(r#"{"a":[1,{"b":2}]}"#).is_ok());
    }
}
