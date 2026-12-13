//! Strings and bytes: CONCAT, lengths, case, TRIM, padding, SUBSTR, SPLIT, searches, code points, hex/base64,
//! regular expressions (RE2 syntax, translated into the `regex` crate for the subset both read the same way) and
//! FORMAT.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use base64::Engine;

use super::{text_args, typed_arg, Call};
use crate::engine::{Compiler, Cx};
use crate::error::{anal, rt, unsup};
use crate::runtime::{lift1, lift_n, CExpr, Lit, R};
use crate::types::EvalType;
use crate::value::{self as v, fmt_e, fmt_g, format_double, Value};

const MAX_OUT_SURE: usize = 1 << 20;
const MAX_OUT_MAYBE: usize = 1_000_000;

/// BigQuery fails an output over 1MB; between the two readings of "1MB" the answer is unknown.
fn check_output(units: usize, result_len: Option<usize>) -> R<()> {
    if units > MAX_OUT_SURE {
        return Err(rt("Output exceeds max allowed output size of 1MB"));
    }
    if result_len.is_some_and(|n| n > MAX_OUT_MAYBE) {
        return Err(unsup("output near the 1MB limit"));
    }
    Ok(())
}

/// A STRING as code points or a BYTES value as bytes, for index-based functions.
#[derive(Clone)]
enum Text {
    S(Vec<char>),
    B(Vec<u8>),
}

impl Text {
    fn of(v: &Value) -> Option<Text> {
        match v {
            Value::String(s) => Some(Text::S(s.chars().collect())),
            Value::Bytes(b) => Some(Text::B(b.clone())),
            _ => None,
        }
    }

    fn len(&self) -> usize {
        match self {
            Text::S(c) => c.len(),
            Text::B(b) => b.len(),
        }
    }

    fn slice(&self, a: usize, b: usize) -> Value {
        match self {
            Text::S(c) => Value::String(c[a..b].iter().collect()),
            Text::B(x) => Value::Bytes(x[a..b].to_vec()),
        }
    }
}

fn as_str(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn utf8_len(s: &str) -> usize {
    s.len()
}

fn simple_case_safe(s: &str, lower: bool) -> R<()> {
    if s.is_ascii() {
        return Ok(());
    }
    for ch in s.chars() {
        if ch.is_ascii() {
            continue;
        }
        if (ch as u32) > 0xFFFF {
            return Err(unsup("case mapping outside the Basic Multilingual Plane"));
        }
        if ch.to_lowercase().count() != 1
            || ch.to_uppercase().count() != 1
            || (lower && ch == '\u{3a3}')
        {
            return Err(unsup(
                "case mapping that is not one code point to one code point",
            ));
        }
    }
    Ok(())
}

pub(crate) fn call(c: &Compiler, call: &Call, cx: &Cx) -> R<Option<CExpr>> {
    let name = call.name.as_str();
    Ok(Some(match name {
        "CONCAT" => {
            if call.is_empty() {
                return Err(anal(
                    "No matching signature for function CONCAT with no arguments",
                ));
            }
            let args = call.args(c, cx)?;
            if args
                .iter()
                .any(|a| a.lit != Lit::Null && !matches!(a.ty, EvalType::String | EvalType::Bytes))
            {
                return Err(unsup(
                    "CONCAT of a value that is not STRING or BYTES (BigQuery casts it; the text form is not verified)",
                ));
            }
            let (t, args) = text_args(c, &args, name)?;
            lift_n(&args, t, |values, _| {
                Ok(match &values[0] {
                    Value::String(_) => Value::String(values.iter().map(as_str).collect()),
                    _ => Value::Bytes(
                        values
                            .iter()
                            .flat_map(|x| match x {
                                Value::Bytes(b) => b.clone(),
                                _ => vec![],
                            })
                            .collect(),
                    ),
                })
            })
        }
        "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "BYTE_LENGTH" | "OCTET_LENGTH" => {
            call.arity(1, 1)?;
            let a = call.arg(c, 0, cx)?;
            let bytes = matches!(name, "BYTE_LENGTH" | "OCTET_LENGTH");
            let a = if matches!(name, "CHAR_LENGTH" | "CHARACTER_LENGTH") {
                typed_arg(c, &a, EvalType::String, name)?
            } else {
                text_args(c, &[a], name)?.1.remove(0)
            };
            lift1(&a, EvalType::Int64, move |x, _| {
                Ok(Value::Int64(match &x {
                    Value::String(s) if bytes => utf8_len(s) as i64,
                    Value::String(s) => s.chars().count() as i64,
                    Value::Bytes(b) => b.len() as i64,
                    _ => 0,
                }))
            })
        }
        "LOWER" | "UPPER" => {
            call.arity(1, 1)?;
            let (t, a) = text_args(c, &call.args(c, cx)?, name)?;
            let lower = name == "LOWER";
            lift1(&a[0], t, move |x, _| {
                Ok(match x {
                    Value::String(s) => {
                        simple_case_safe(&s, lower)?;
                        Value::String(if lower {
                            s.to_lowercase()
                        } else {
                            s.to_uppercase()
                        })
                    }
                    Value::Bytes(b) => Value::Bytes(if lower {
                        b.to_ascii_lowercase()
                    } else {
                        b.to_ascii_uppercase()
                    }),
                    other => other,
                })
            })
        }
        "INITCAP" => {
            call.arity(1, 2)?;
            let args = call.args(c, cx)?;
            let value = typed_arg(c, &args[0], EvalType::String, name)?;
            let delims = match args.get(1) {
                Some(d) => Some(typed_arg(c, d, EvalType::String, name)?),
                None => None,
            };
            let mut all = vec![value];
            all.extend(delims.clone());
            let default = delims.is_none();
            lift_n(&all, EvalType::String, move |values, _| {
                let s = as_str(&values[0]);
                let delimiters: String = if default {
                    if s.chars().any(|ch| ch.is_whitespace() && ch != ' ') {
                        return Err(unsup(
                            "INITCAP default delimiters over white space other than spaces",
                        ));
                    }
                    " [](){}/|\\<>!?@\"^#$&~_,.:;*%+-".to_string()
                } else {
                    as_str(&values[1]).to_string()
                };
                if s.chars().any(|ch| {
                    !ch.is_ascii()
                        && (ch.to_lowercase().ne(std::iter::once(ch))
                            || ch.to_uppercase().ne(std::iter::once(ch)))
                }) {
                    return Err(unsup(
                        "case mapping of a non-ASCII letter (Unicode version dependent)",
                    ));
                }
                let mut out = String::new();
                let mut start = true;
                for ch in s.chars() {
                    if delimiters.contains(ch) {
                        out.push(ch);
                        start = true;
                    } else if start {
                        out.extend(ch.to_uppercase());
                        start = false;
                    } else {
                        out.extend(ch.to_lowercase());
                    }
                }
                Ok(Value::String(out))
            })
        }
        "TRIM" | "LTRIM" | "RTRIM" => {
            call.arity(1, 2)?;
            let (t, args) = text_args(c, &call.args(c, cx)?, name)?;
            let (left, right) = match name {
                "TRIM" => (true, true),
                "LTRIM" => (true, false),
                _ => (false, true),
            };
            if args.len() == 1 {
                if t == EvalType::Bytes {
                    return Err(anal(format!(
                        "No matching signature for function {name} for argument type: BYTES"
                    )));
                }
                lift1(&args[0], t, move |x, _| {
                    let chars: Vec<char> = as_str(&x).chars().collect();
                    let (mut start, mut end) = (0, chars.len());
                    let other_space =
                        |ch: char| ch.is_whitespace() || ch == '\u{85}' || ch == '\u{180e}';
                    if left {
                        while start < end && chars[start] == ' ' {
                            start += 1;
                        }
                        if start < end && other_space(chars[start]) {
                            return Err(unsup("TRIM of white space other than spaces"));
                        }
                    }
                    if right {
                        while end > start && chars[end - 1] == ' ' {
                            end -= 1;
                        }
                        if end > start && other_space(chars[end - 1]) {
                            return Err(unsup("TRIM of white space other than spaces"));
                        }
                    }
                    Ok(Value::String(chars[start..end].iter().collect()))
                })
            } else {
                lift_n(&args, t, move |values, _| {
                    let (Some(text), Some(set)) = (Text::of(&values[0]), Text::of(&values[1]))
                    else {
                        return Ok(Value::Null);
                    };
                    let n = text.len();
                    let in_set = |i: usize| match (&text, &set) {
                        (Text::S(a), Text::S(s)) => s.contains(&a[i]),
                        (Text::B(a), Text::B(s)) => s.contains(&a[i]),
                        _ => false,
                    };
                    let (mut start, mut end) = (0, n);
                    if set.len() > 0 {
                        if left {
                            while start < end && in_set(start) {
                                start += 1;
                            }
                        }
                        if right {
                            while end > start && in_set(end - 1) {
                                end -= 1;
                            }
                        }
                    }
                    Ok(text.slice(start, end))
                })
            }
        }
        "LPAD" | "RPAD" => {
            call.arity(2, 3)?;
            let args = call.args(c, cx)?;
            let mut texts = vec![args[0].clone()];
            texts.extend(args.get(2).cloned());
            let (t, texts) = text_args(c, &texts, name)?;
            let size = typed_arg(c, &args[1], EvalType::Int64, name)?;
            let left = name == "LPAD";
            let mut all = vec![texts[0].clone(), size];
            all.extend(texts.get(1).cloned());
            let is_bytes = t == EvalType::Bytes;
            lift_n(&all, t, move |values, _| {
                let original = Text::of(&values[0]).unwrap();
                let n = values[1].as_i64().unwrap();
                let pattern = match values.get(2) {
                    Some(p) => Text::of(p).unwrap(),
                    None if is_bytes => Text::B(b" ".to_vec()),
                    None => Text::S(vec![' ']),
                };
                if n < 0 {
                    return Err(rt(
                        "Second argument (output size) for LPAD/RPAD cannot be negative",
                    ));
                }
                if pattern.len() == 0 {
                    return Err(unsup("LPAD/RPAD with an empty pattern"));
                }
                let n = usize::try_from(n).unwrap_or(usize::MAX);
                check_output(n, None)?;
                let need = n.saturating_sub(original.len());
                let out = match (&original, &pattern) {
                    (Text::S(o), Text::S(p)) => {
                        let o = &o[..n.min(o.len())];
                        let fill: Vec<char> = p.iter().cycle().take(need).copied().collect();
                        let s: String = if left {
                            fill.iter().chain(o.iter()).collect()
                        } else {
                            o.iter().chain(fill.iter()).collect()
                        };
                        check_output(0, Some(s.len()))?;
                        Value::String(s)
                    }
                    (Text::B(o), Text::B(p)) => {
                        let o = &o[..n.min(o.len())];
                        let fill: Vec<u8> = p.iter().cycle().take(need).copied().collect();
                        let b: Vec<u8> = if left {
                            fill.iter().chain(o.iter()).copied().collect()
                        } else {
                            o.iter().chain(fill.iter()).copied().collect()
                        };
                        check_output(0, Some(b.len()))?;
                        Value::Bytes(b)
                    }
                    _ => Value::Null,
                };
                Ok(out)
            })
        }
        "REPLACE" => {
            call.arity(3, 3)?;
            let (t, args) = text_args(c, &call.args(c, cx)?, name)?;
            lift_n(&args, t, |values, _| {
                Ok(match (&values[0], &values[1], &values[2]) {
                    (Value::String(s), Value::String(old), Value::String(new)) => {
                        Value::String(if old.is_empty() {
                            s.clone()
                        } else {
                            s.replace(old.as_str(), new)
                        })
                    }
                    (Value::Bytes(s), Value::Bytes(old), Value::Bytes(new)) => {
                        Value::Bytes(if old.is_empty() {
                            s.clone()
                        } else {
                            replace_bytes(s, old, new)
                        })
                    }
                    _ => Value::Null,
                })
            })
        }
        "REPEAT" => {
            call.arity(2, 2)?;
            let args = call.args(c, cx)?;
            let (t, texts) = text_args(c, &args[..1], name)?;
            let times = typed_arg(c, &args[1], EvalType::Int64, name)?;
            lift_n(&[texts[0].clone(), times], t, |values, _| {
                let n = values[1].as_i64().unwrap();
                if n < 0 {
                    return Err(rt(
                        "Second argument (repeat count) for REPEAT cannot be negative",
                    ));
                }
                let n = usize::try_from(n).unwrap_or(usize::MAX);
                Ok(match &values[0] {
                    Value::String(s) => {
                        let units = s.chars().count().saturating_mul(n);
                        if !s.is_empty() && n > 0 {
                            check_output(units, Some(s.len().saturating_mul(n)))?;
                        }
                        Value::String(s.repeat(n))
                    }
                    Value::Bytes(b) => {
                        if !b.is_empty() && n > 0 {
                            check_output(
                                b.len().saturating_mul(n),
                                Some(b.len().saturating_mul(n)),
                            )?;
                        }
                        Value::Bytes(b.repeat(n))
                    }
                    _ => Value::Null,
                })
            })
        }
        "REVERSE" => {
            call.arity(1, 1)?;
            let (t, a) = text_args(c, &call.args(c, cx)?, name)?;
            lift1(&a[0], t, |x, _| {
                Ok(match x {
                    Value::String(s) => Value::String(s.chars().rev().collect()),
                    Value::Bytes(mut b) => {
                        b.reverse();
                        Value::Bytes(b)
                    }
                    other => other,
                })
            })
        }
        "SUBSTR" | "SUBSTRING" => {
            call.arity(2, 3)?;
            let args = call.args(c, cx)?;
            let (t, texts) = text_args(c, &args[..1], name)?;
            let mut all = vec![
                texts[0].clone(),
                typed_arg(c, &args[1], EvalType::Int64, name)?,
            ];
            if let Some(l) = args.get(2) {
                all.push(typed_arg(c, l, EvalType::Int64, name)?);
            }
            lift_n(&all, t, |values, _| {
                let text = Text::of(&values[0]).unwrap();
                let position = values[1].as_i64().unwrap();
                let length = values.get(2).and_then(Value::as_i64);
                if length.is_some_and(|l| l < 0) {
                    return Err(rt("Third argument in SUBSTR() cannot be negative"));
                }
                let size = text.len() as i64;
                let start = if position > 0 {
                    (position - 1).min(size)
                } else if position == 0 {
                    0
                } else {
                    (size + position).max(0)
                };
                let end = match length {
                    None => size,
                    Some(l) => start.saturating_add(l).min(size),
                };
                Ok(text.slice(start as usize, end.max(start) as usize))
            })
        }
        "LEFT" | "RIGHT" => {
            call.arity(2, 2)?;
            let args = call.args(c, cx)?;
            let (t, texts) = text_args(c, &args[..1], name)?;
            let n = typed_arg(c, &args[1], EvalType::Int64, name)?;
            let left = name == "LEFT";
            lift_n(&[texts[0].clone(), n], t, move |values, _| {
                let text = Text::of(&values[0]).unwrap();
                let n = values[1].as_i64().unwrap();
                if n < 0 {
                    return Err(rt(format!(
                        "Second argument in {}() cannot be negative",
                        if left { "LEFT" } else { "RIGHT" }
                    )));
                }
                let size = text.len();
                let n = usize::try_from(n).unwrap_or(usize::MAX).min(size);
                Ok(if left {
                    text.slice(0, n)
                } else {
                    text.slice(size - n, size)
                })
            })
        }
        "STARTS_WITH" | "ENDS_WITH" => {
            call.arity(2, 2)?;
            let (_, args) = text_args(c, &call.args(c, cx)?, name)?;
            let starts = name == "STARTS_WITH";
            lift_n(&args, EvalType::Bool, move |values, _| {
                Ok(Value::Bool(match (&values[0], &values[1]) {
                    (Value::String(s), Value::String(p)) => {
                        if starts {
                            s.starts_with(p.as_str())
                        } else {
                            s.ends_with(p.as_str())
                        }
                    }
                    (Value::Bytes(s), Value::Bytes(p)) => {
                        if starts {
                            s.starts_with(p)
                        } else {
                            s.ends_with(p)
                        }
                    }
                    _ => false,
                }))
            })
        }
        "STRPOS" | "INSTR" => {
            if name == "STRPOS" {
                call.arity(2, 2)?;
            } else {
                call.arity(2, 4)?;
            }
            let args = call.args(c, cx)?;
            let (_, texts) = text_args(c, &args[..2], name)?;
            let mut all = texts;
            for a in &args[2..] {
                all.push(typed_arg(c, a, EvalType::Int64, name)?);
            }
            lift_n(&all, EvalType::Int64, |values, _| {
                let hay = Text::of(&values[0]).unwrap();
                let needle = Text::of(&values[1]).unwrap();
                let position = values.get(2).and_then(Value::as_i64).unwrap_or(1);
                let occurrence = values.get(3).and_then(Value::as_i64).unwrap_or(1);
                Ok(Value::Int64(instr(&hay, &needle, position, occurrence)?))
            })
        }
        "SPLIT" => {
            call.arity(1, 2)?;
            let args = call.args(c, cx)?;
            let (t, mut texts) = text_args(c, &args, name)?;
            if texts.len() == 1 {
                if t == EvalType::Bytes {
                    return Err(anal("SPLIT of BYTES needs a delimiter"));
                }
                texts.push(CExpr::constant(EvalType::String, Value::String(",".into())));
            }
            lift_n(&texts, EvalType::array(t), |values, _| {
                Ok(Value::Array(match (&values[0], &values[1]) {
                    (Value::String(s), Value::String(d)) => {
                        if s.is_empty() {
                            vec![Value::String(String::new())]
                        } else if d.is_empty() {
                            s.chars().map(|ch| Value::String(ch.to_string())).collect()
                        } else {
                            s.split(d.as_str())
                                .map(|p| Value::String(p.to_string()))
                                .collect()
                        }
                    }
                    (Value::Bytes(s), Value::Bytes(d)) => {
                        if s.is_empty() {
                            vec![Value::Bytes(vec![])]
                        } else if d.is_empty() {
                            s.iter().map(|b| Value::Bytes(vec![*b])).collect()
                        } else {
                            split_bytes(s, d).into_iter().map(Value::Bytes).collect()
                        }
                    }
                    _ => vec![],
                }))
            })
        }
        "ASCII" => {
            call.arity(1, 1)?;
            let (_, a) = text_args(c, &call.args(c, cx)?, name)?;
            lift1(&a[0], EvalType::Int64, |x, _| {
                let code = match &x {
                    Value::String(s) => s.chars().next().map_or(0, |ch| ch as i64),
                    Value::Bytes(b) => b.first().map_or(0, |b| *b as i64),
                    _ => 0,
                };
                if code > 127 {
                    return Err(rt(
                        "First char of argument of ASCII is out of range [0, 127]",
                    ));
                }
                Ok(Value::Int64(code))
            })
        }
        "UNICODE" => {
            call.arity(1, 1)?;
            let a = typed_arg(c, &call.arg(c, 0, cx)?, EvalType::String, name)?;
            lift1(&a, EvalType::Int64, |x, _| {
                Ok(Value::Int64(
                    as_str(&x).chars().next().map_or(0, |ch| ch as i64),
                ))
            })
        }
        "CHR" => {
            call.arity(1, 1)?;
            let a = typed_arg(c, &call.arg(c, 0, cx)?, EvalType::Int64, name)?;
            lift1(&a, EvalType::String, |x, _| {
                let code = x.as_i64().unwrap();
                if code == 0 {
                    return Err(unsup("CHR(0) (BigQuery's documentation says an empty string; GoogleSQL returns NUL)"));
                }
                let ch = u32::try_from(code)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or_else(|| rt(format!("Invalid Unicode code point {code}")))?;
                Ok(Value::String(ch.to_string()))
            })
        }
        "TO_CODE_POINTS" => {
            call.arity(1, 1)?;
            let (_, a) = text_args(c, &call.args(c, cx)?, name)?;
            lift1(&a[0], EvalType::array(EvalType::Int64), |x, _| {
                Ok(Value::Array(match &x {
                    Value::String(s) => s.chars().map(|ch| Value::Int64(ch as i64)).collect(),
                    Value::Bytes(b) => b.iter().map(|b| Value::Int64(*b as i64)).collect(),
                    _ => vec![],
                }))
            })
        }
        "CODE_POINTS_TO_STRING" | "CODE_POINTS_TO_BYTES" => {
            call.arity(1, 1)?;
            let mut a = call.arg(c, 0, cx)?;
            if a.lit == Lit::Null {
                a = c.coerce(&a, &EvalType::array(EvalType::Int64), "")?;
            }
            a = c.coerce(&a, &EvalType::array(EvalType::Int64), name)?;
            let to_string = name == "CODE_POINTS_TO_STRING";
            lift1(
                &a,
                if to_string {
                    EvalType::String
                } else {
                    EvalType::Bytes
                },
                move |x, _| {
                    let Value::Array(items) = x else {
                        return Ok(Value::Null);
                    };
                    if items.iter().any(Value::is_null) {
                        return Ok(Value::Null);
                    }
                    if to_string {
                        let mut out = String::new();
                        for i in &items {
                            let code = i.as_i64().unwrap();
                            if code == 0 {
                                return Err(unsup("CODE_POINTS_TO_STRING with a 0 code point"));
                            }
                            let ch = u32::try_from(code)
                                .ok()
                                .and_then(char::from_u32)
                                .ok_or_else(|| rt(format!("Invalid Unicode code point {code}")))?;
                            out.push(ch);
                        }
                        Ok(Value::String(out))
                    } else {
                        let mut out = Vec::new();
                        for i in &items {
                            let code = i.as_i64().unwrap();
                            if !(0..=255).contains(&code) {
                                return Err(rt(format!("Invalid byte value {code}")));
                            }
                            out.push(code as u8);
                        }
                        Ok(Value::Bytes(out))
                    }
                },
            )
        }
        "TRANSLATE" => {
            call.arity(3, 3)?;
            let (t, args) = text_args(c, &call.args(c, cx)?, name)?;
            lift_n(&args, t, |values, _| {
                let (text, src, dst) = (
                    Text::of(&values[0]).unwrap(),
                    Text::of(&values[1]).unwrap(),
                    Text::of(&values[2]).unwrap(),
                );
                Ok(match (text, src, dst) {
                    (Text::S(t), Text::S(s), Text::S(d)) => {
                        let mut map: HashMap<char, Option<char>> = HashMap::new();
                        for (i, ch) in s.iter().enumerate() {
                            if map.insert(*ch, d.get(i).copied()).is_some() {
                                return Err(unsup("TRANSLATE with a repeated source character"));
                            }
                        }
                        Value::String(
                            t.iter()
                                .filter_map(|ch| map.get(ch).copied().unwrap_or(Some(*ch)))
                                .collect(),
                        )
                    }
                    (Text::B(t), Text::B(s), Text::B(d)) => {
                        let mut map: HashMap<u8, Option<u8>> = HashMap::new();
                        for (i, b) in s.iter().enumerate() {
                            if map.insert(*b, d.get(i).copied()).is_some() {
                                return Err(unsup("TRANSLATE with a repeated source character"));
                            }
                        }
                        Value::Bytes(
                            t.iter()
                                .filter_map(|b| map.get(b).copied().unwrap_or(Some(*b)))
                                .collect(),
                        )
                    }
                    _ => Value::Null,
                })
            })
        }
        "TO_HEX" => {
            call.arity(1, 1)?;
            let a = typed_arg(c, &call.arg(c, 0, cx)?, EvalType::Bytes, name)?;
            lift1(&a, EvalType::String, |x, _| match x {
                Value::Bytes(b) => Ok(Value::String(hex::encode(b))),
                _ => Ok(Value::Null),
            })
        }
        "FROM_HEX" => {
            call.arity(1, 1)?;
            let a = typed_arg(c, &call.arg(c, 0, cx)?, EvalType::String, name)?;
            lift1(&a, EvalType::Bytes, |x, _| {
                let s = as_str(&x);
                if !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(rt("Failed to decode hex string: invalid character"));
                }
                let padded = if s.len() % 2 == 1 {
                    format!("0{s}")
                } else {
                    s.to_string()
                };
                Ok(Value::Bytes(
                    hex::decode(padded).map_err(|_| rt("Failed to decode hex string"))?,
                ))
            })
        }
        "TO_BASE64" => {
            call.arity(1, 1)?;
            let a = typed_arg(c, &call.arg(c, 0, cx)?, EvalType::Bytes, name)?;
            lift1(&a, EvalType::String, |x, _| match x {
                Value::Bytes(b) => Ok(Value::String(
                    base64::engine::general_purpose::STANDARD.encode(b),
                )),
                _ => Ok(Value::Null),
            })
        }
        "FROM_BASE64" => {
            call.arity(1, 1)?;
            let a = typed_arg(c, &call.arg(c, 0, cx)?, EvalType::String, name)?;
            lift1(&a, EvalType::Bytes, |x, _| {
                let s = as_str(&x);
                let engine = &base64::engine::general_purpose::STANDARD;
                let data = engine
                    .decode(s)
                    .map_err(|_| unsup("FROM_BASE64 of input other than padded standard base64"))?;
                if engine.encode(&data) != s {
                    return Err(unsup("FROM_BASE64 of non-canonical input"));
                }
                Ok(Value::Bytes(data))
            })
        }
        "SAFE_CONVERT_BYTES_TO_STRING" => {
            call.arity(1, 1)?;
            let a = typed_arg(c, &call.arg(c, 0, cx)?, EvalType::Bytes, name)?;
            lift1(&a, EvalType::String, |x, _| {
                let Value::Bytes(b) = x else {
                    return Ok(Value::Null);
                };
                let mut out = String::new();
                let mut rest: &[u8] = &b;
                loop {
                    match std::str::from_utf8(rest) {
                        Ok(s) => {
                            out.push_str(s);
                            break;
                        }
                        Err(e) => {
                            let good = e.valid_up_to();
                            out.push_str(std::str::from_utf8(&rest[..good]).unwrap());
                            let bad = e.error_len().unwrap_or(rest.len() - good);
                            if bad > 1 {
                                return Err(unsup(
                                    "invalid UTF-8 whose replacement granularity is undocumented",
                                ));
                            }
                            out.push('\u{fffd}');
                            rest = &rest[good + bad..];
                        }
                    }
                }
                Ok(Value::String(out))
            })
        }
        "CONTAINS_SUBSTR" => {
            call.arity(2, 2)?;
            let args = call.args(c, cx)?;
            let hay = typed_arg(c, &args[0], EvalType::String, name)
                .map_err(|_| unsup("CONTAINS_SUBSTR of a value that is not a STRING"))?;
            let needle = typed_arg(c, &args[1], EvalType::String, name)?;
            lift_n(&[hay, needle], EvalType::Bool, |values, _| {
                let (h, n) = (as_str(&values[0]), as_str(&values[1]));
                if !h.is_ascii() || !n.is_ascii() {
                    return Err(unsup(
                        "CONTAINS_SUBSTR of non-ASCII text (NFKC case folding)",
                    ));
                }
                Ok(Value::Bool(
                    h.to_ascii_lowercase().contains(&n.to_ascii_lowercase()),
                ))
            })
        }
        "EDIT_DISTANCE" => {
            call.arity(2, 2)?;
            let (_, args) = text_args(c, &call.args(c, cx)?, name)?;
            lift_n(&args, EvalType::Int64, |values, _| {
                let (a, b) = (Text::of(&values[0]).unwrap(), Text::of(&values[1]).unwrap());
                let (a, b): (Vec<u32>, Vec<u32>) = match (a, b) {
                    (Text::S(a), Text::S(b)) => {
                        if !a.iter().chain(&b).all(char::is_ascii) {
                            return Err(unsup("EDIT_DISTANCE of non-ASCII text"));
                        }
                        (
                            a.iter().map(|c| *c as u32).collect(),
                            b.iter().map(|c| *c as u32).collect(),
                        )
                    }
                    (Text::B(a), Text::B(b)) => (
                        a.iter().map(|c| *c as u32).collect(),
                        b.iter().map(|c| *c as u32).collect(),
                    ),
                    _ => return Ok(Value::Null),
                };
                let mut previous: Vec<usize> = (0..=b.len()).collect();
                for (i, ca) in a.iter().enumerate() {
                    let mut current = vec![i + 1];
                    for (j, cb) in b.iter().enumerate() {
                        current.push(
                            (previous[j + 1] + 1)
                                .min(current[j] + 1)
                                .min(previous[j] + usize::from(ca != cb)),
                        );
                    }
                    previous = current;
                }
                Ok(Value::Int64(previous[b.len()] as i64))
            })
        }
        "REGEXP_CONTAINS" | "REGEXP_EXTRACT" | "REGEXP_SUBSTR" | "REGEXP_EXTRACT_ALL"
        | "REGEXP_REPLACE" | "REGEXP_INSTR" => regexp(c, call, cx)?,
        "FORMAT" => {
            if call.is_empty() {
                return Err(anal(
                    "No matching signature for function FORMAT with no arguments",
                ));
            }
            let args = call.args(c, cx)?;
            let template = typed_arg(c, &args[0], EvalType::String, name)?;
            let values = args[1..].to_vec();
            let types: Vec<EvalType> = values.iter().map(|v| v.ty.clone()).collect();
            let tf = template.f.clone();
            let fns: Vec<_> = values.iter().map(|v| v.f.clone()).collect();
            CExpr::from_fn(EvalType::String, move |env| {
                let text = tf(env)?;
                let vals = fns.iter().map(|f| f(env)).collect::<R<Vec<_>>>()?;
                match text {
                    Value::String(t) => format_values(&types, &t, &vals),
                    _ => Ok(Value::Null),
                }
            })
        }
        "NORMALIZE" | "NORMALIZE_AND_CASEFOLD" => {
            return Err(unsup(format!("{name} (Unicode normalization tables)")))
        }
        "SOUNDEX" | "TO_BASE32" | "FROM_BASE32" => return Err(unsup(format!("function {name}"))),
        _ => return Ok(None),
    }))
}

fn replace_bytes(s: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if s[i..].starts_with(old) {
            out.extend_from_slice(new);
            i += old.len();
        } else {
            out.push(s[i]);
            i += 1;
        }
    }
    out
}

fn split_bytes(s: &[u8], d: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i + d.len() <= s.len() {
        if &s[i..i + d.len()] == d {
            out.push(s[start..i].to_vec());
            i += d.len();
            start = i;
        } else {
            i += 1;
        }
    }
    out.push(s[start..].to_vec());
    out
}

fn find_from(hay: &Text, needle: &Text, from: usize) -> Option<usize> {
    let (n, m) = (hay.len(), needle.len());
    if m > n {
        return None;
    }
    (from..=n - m).find(|&i| match (hay, needle) {
        (Text::S(h), Text::S(x)) => h[i..i + m] == x[..],
        (Text::B(h), Text::B(x)) => h[i..i + m] == x[..],
        _ => false,
    })
}

fn rfind_before(hay: &Text, needle: &Text, end: usize) -> Option<usize> {
    let m = needle.len();
    if m > end {
        return None;
    }
    (0..=end - m).rev().find(|&i| match (hay, needle) {
        (Text::S(h), Text::S(x)) => h[i..i + m] == x[..],
        (Text::B(h), Text::B(x)) => h[i..i + m] == x[..],
        _ => false,
    })
}

fn instr(hay: &Text, needle: &Text, position: i64, occurrence: i64) -> R<i64> {
    if position == 0 {
        return Err(rt("Position must not be 0"));
    }
    if occurrence <= 0 {
        return Err(rt("Occurrence must be positive"));
    }
    if needle.len() == 0 {
        return Err(unsup(
            "STRPOS/INSTR of an empty string (BigQuery's answer is undocumented)",
        ));
    }
    let size = hay.len() as i64;
    if position > size {
        return Ok(0);
    }
    if position > 0 {
        let mut start = (position - 1) as usize;
        let mut found = 0;
        loop {
            if start > hay.len() {
                return Ok(0);
            }
            let Some(at) = find_from(hay, needle, start) else {
                return Ok(0);
            };
            found += 1;
            if found == occurrence {
                return Ok(at as i64 + 1);
            }
            start = at + 1;
        }
    }
    let n = needle.len() as i64;
    let limit = size + position + 1;
    if limit < 1 {
        return Err(unsup("INSTR with a negative position beyond the start"));
    }
    let backward = |max_start: i64, step: i64| -> i64 {
        let mut at = max_start;
        let mut found = 0;
        while at >= 0 {
            let end = (at as usize).saturating_add(needle.len()).min(hay.len());
            let Some(hit) = rfind_before(hay, needle, end) else {
                return 0;
            };
            found += 1;
            if found == occurrence {
                return hit as i64 + 1;
            }
            at = hit as i64 - step;
        }
        0
    };
    let mut answers = std::collections::HashSet::new();
    for max_start in [limit - 1, limit - n] {
        for step in [1, n] {
            answers.insert(backward(max_start, step));
        }
    }
    if answers.len() != 1 {
        return Err(unsup("INSTR with a negative position (readings differ)"));
    }
    Ok(answers.into_iter().next().unwrap())
}

// --- regular expressions -----------------------------------------------------------------------------------------
//
// Accepted: literals, `.`, `[...]` classes (ranges, negation, `\d \w \s` and single-character escapes),
// `^ $ \A \z \b \B`, groups `(...) (?:...) (?P<name>...)`, alternation, greedy and lazy `* + ? {n} {n,} {n,m}`
// (counts up to 1000), and the escapes `\n \r \t \f \v \a \xHH` and punctuation. Leading flags `(?i) (?m) (?s)`
// are accepted; `i` only when pattern and text are ASCII. Everything else is declined: the two engines disagree on
// some of those constructs. `\d \w \s` become their ASCII classes (RE2's are ASCII), `\b` and `\B` are declined on
// non-ASCII text (RE2 scans bytes).

const MAX_REPEAT: u64 = 1000;

struct Compiled {
    text: String,
    groups: usize,
    nullable: bool,
    context: bool,
    ignorecase: bool,
    empty: bool,
    boundary: bool,
}

struct RegexParser<'a> {
    p: &'a [char],
    i: usize,
    groups: usize,
    names: Vec<String>,
    multiline: bool,
    dotall: bool,
    ignorecase: bool,
    context: bool,
    boundary: bool,
    bytes: bool,
}

impl RegexParser<'_> {
    fn fail<T>(&self, why: &str) -> R<T> {
        Err(unsup(format!(
            "regular expression construct outside the RE2 common subset: {why}"
        )))
    }

    fn invalid<T>(&self, why: &str) -> R<T> {
        Err(rt(format!("Cannot parse regular expression: {why}")))
    }

    fn lit(&self, ch: char) -> String {
        if self.bytes {
            format!("\\x{:02x}", ch as u32)
        } else {
            regex::escape(&ch.to_string())
        }
    }

    fn class_char(&self, ch: char) -> String {
        if self.bytes || (ch as u32) < 0x20 || ch as u32 == 0x7f {
            return format!("\\x{:02x}", ch as u32);
        }
        if ch.is_alphanumeric() || (ch as u32) >= 0x80 || ch == ' ' {
            return ch.to_string();
        }
        format!("\\{ch}")
    }

    fn parse(&mut self) -> R<(String, bool)> {
        loop {
            if self.p.get(self.i) == Some(&'(') && self.p.get(self.i + 1) == Some(&'?') {
                let mut k = self.i + 2;
                while k < self.p.len() && "ims".contains(self.p[k]) {
                    k += 1;
                }
                if k > self.i + 2 && self.p.get(k) == Some(&')') {
                    for f in &self.p[self.i + 2..k] {
                        match f {
                            'i' => self.ignorecase = true,
                            'm' => self.multiline = true,
                            _ => self.dotall = true,
                        }
                    }
                    self.i = k + 1;
                    continue;
                }
            }
            break;
        }
        let (text, nullable, _) = self.alternation(0)?;
        if self.i != self.p.len() {
            return self.invalid("unbalanced parenthesis");
        }
        Ok((text, nullable))
    }

    fn alternation(&mut self, depth: usize) -> R<(String, bool, u64)> {
        let mut branches = Vec::new();
        let mut nullable = false;
        let mut product = 1;
        loop {
            let (t, n, p) = self.sequence(depth)?;
            branches.push(t);
            nullable |= n;
            product = product.max(p);
            if self.p.get(self.i) == Some(&'|') {
                self.i += 1;
                continue;
            }
            break;
        }
        Ok((branches.join("|"), nullable, product))
    }

    fn sequence(&mut self, depth: usize) -> R<(String, bool, u64)> {
        let mut out = String::new();
        let mut nullable = true;
        let mut product: u64 = 1;
        while self.i < self.p.len()
            && self.p[self.i] != '|'
            && !(self.p[self.i] == ')' && depth > 0)
        {
            let (mut text, mut atom_null, zero_width, mut prod) = self.atom(depth)?;
            if let Some((q, lo, hi)) = self.quantifier()? {
                if zero_width {
                    return self.fail("repetition of an assertion");
                }
                if atom_null {
                    return self.fail("repetition of a group that can match the empty string");
                }
                text = format!("(?:{text}){q}");
                match hi {
                    Some(h) if h > 1 => prod = prod.saturating_mul(h),
                    None if lo > 1 => prod = prod.saturating_mul(lo),
                    _ => {}
                }
                if prod > MAX_REPEAT {
                    return self.fail("nested repetition counts beyond 1000");
                }
                atom_null = lo == 0;
            }
            product = product.max(prod);
            out.push_str(&text);
            nullable &= atom_null;
        }
        Ok((out, nullable, product))
    }

    fn quantifier(&mut self) -> R<Option<(String, u64, Option<u64>)>> {
        let Some(&ch) = self.p.get(self.i) else {
            return Ok(None);
        };
        let (mut text, lo, hi) = match ch {
            '*' | '+' | '?' => {
                self.i += 1;
                let (lo, hi) = match ch {
                    '*' => (0, None),
                    '+' => (1, None),
                    _ => (0, Some(1)),
                };
                (ch.to_string(), lo, hi)
            }
            '{' => {
                let rest: String = self.p[self.i..].iter().collect();
                let re = regex::Regex::new(r"^\{([0-9]+)(?:(,)([0-9]*))?\}").unwrap();
                let Some(m) = re.captures(&rest) else {
                    return self.fail("a '{' that is not a repeat");
                };
                let lo: u64 = m[1].parse().unwrap_or(u64::MAX);
                let hi: Option<u64> = if m.get(2).is_some() {
                    m.get(3)
                        .filter(|x| !x.as_str().is_empty())
                        .map(|x| x.as_str().parse().unwrap_or(u64::MAX))
                } else {
                    Some(lo)
                };
                if lo > MAX_REPEAT || hi.is_some_and(|h| h > MAX_REPEAT || h < lo) {
                    return self.invalid("bad repetition operator");
                }
                self.i += m[0].chars().count();
                (m[0].to_string(), lo, hi)
            }
            _ => return Ok(None),
        };
        if self.p.get(self.i) == Some(&'?') {
            self.i += 1;
            text.push('?');
        }
        if self.p.get(self.i).is_some_and(|c| "*+?{".contains(*c)) {
            return self.fail("stacked repetition operators");
        }
        Ok(Some((text, lo, hi)))
    }

    fn atom(&mut self, depth: usize) -> R<(String, bool, bool, u64)> {
        let ch = self.p[self.i];
        match ch {
            '(' => self.group(depth),
            '[' => Ok((self.char_class()?, false, false, 1)),
            '.' => {
                self.i += 1;
                Ok((".".into(), false, false, 1))
            }
            '^' => {
                self.i += 1;
                self.context = true;
                Ok(("^".into(), true, true, 1))
            }
            '$' => {
                self.i += 1;
                Ok(("$".into(), true, true, 1))
            }
            '\\' => self.escape(),
            '*' | '+' | '?' => self.invalid("missing argument to repetition operator"),
            '{' => self.fail("a '{' that is not a repeat"),
            ')' => self.invalid("unbalanced parenthesis"),
            _ => {
                self.i += 1;
                if self.ignorecase && !ch.is_ascii() {
                    return self.fail("case-insensitive match of a non-ASCII pattern");
                }
                Ok((self.lit(ch), false, false, 1))
            }
        }
    }

    fn group(&mut self, depth: usize) -> R<(String, bool, bool, u64)> {
        self.i += 1;
        let prefix = if self.p.get(self.i) == Some(&'?') {
            if self.p.get(self.i + 1) == Some(&':') {
                self.i += 2;
                "(?:".to_string()
            } else if self.p.get(self.i + 1) == Some(&'P') && self.p.get(self.i + 2) == Some(&'<') {
                let mut k = self.i + 3;
                let mut name = String::new();
                while k < self.p.len() && (self.p[k].is_ascii_alphanumeric() || self.p[k] == '_') {
                    name.push(self.p[k]);
                    k += 1;
                }
                if name.is_empty()
                    || name.starts_with(|c: char| c.is_ascii_digit())
                    || self.p.get(k) != Some(&'>')
                    || self.names.contains(&name)
                {
                    return self.fail("group name");
                }
                self.names.push(name.clone());
                self.groups += 1;
                self.i = k + 1;
                format!("(?P<{name}>")
            } else {
                return self.fail("(? group");
            }
        } else {
            self.groups += 1;
            "(".to_string()
        };
        let (text, nullable, product) = self.alternation(depth + 1)?;
        if self.p.get(self.i) != Some(&')') {
            return self.invalid("unbalanced parenthesis");
        }
        self.i += 1;
        Ok((format!("{prefix}{text})"), nullable, false, product))
    }

    fn simple(ch: char) -> Option<char> {
        Some(match ch {
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'f' => '\u{c}',
            'v' => '\u{b}',
            'a' => '\u{7}',
            _ => return None,
        })
    }

    fn hex_byte(&mut self) -> R<char> {
        let h: String = self.p[self.i..(self.i + 2).min(self.p.len())]
            .iter()
            .collect();
        if h.len() != 2 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
            return self.fail("\\x escape");
        }
        self.i += 2;
        Ok(char::from_u32(u32::from_str_radix(&h, 16).unwrap()).unwrap())
    }

    fn escape(&mut self) -> R<(String, bool, bool, u64)> {
        let Some(&ch) = self.p.get(self.i + 1) else {
            return self.invalid("trailing backslash");
        };
        self.i += 2;
        Ok(match ch {
            'd' => ("[0-9]".into(), false, false, 1),
            'D' => ("[^0-9]".into(), false, false, 1),
            'w' => ("[0-9A-Za-z_]".into(), false, false, 1),
            'W' => ("[^0-9A-Za-z_]".into(), false, false, 1),
            's' => ("[\\t\\n\\x0c\\r ]".into(), false, false, 1),
            'S' => ("[^\\t\\n\\x0c\\r ]".into(), false, false, 1),
            'b' | 'B' => {
                self.context = true;
                self.boundary = true;
                (format!("\\{ch}"), true, true, 1)
            }
            'A' => {
                self.context = true;
                ("\\A".into(), true, true, 1)
            }
            'z' => ("\\z".into(), true, true, 1),
            'x' => {
                let c = self.hex_byte()?;
                (self.lit(c), false, false, 1)
            }
            c if Self::simple(c).is_some() => (self.lit(Self::simple(c).unwrap()), false, false, 1),
            c if c.is_ascii() && !c.is_ascii_alphanumeric() => (self.lit(c), false, false, 1),
            c => return self.fail(&format!("escape \\{c}")),
        })
    }

    /// An escape inside `[...]`: `(true, text)` for a class, `(false, ch)` for one character.
    fn class_escape(&mut self) -> R<(bool, String, char)> {
        let Some(&ch) = self.p.get(self.i + 1) else {
            return self.invalid("trailing backslash");
        };
        self.i += 2;
        Ok(match ch {
            'd' => (true, "0-9".into(), ' '),
            'w' => (true, "0-9A-Za-z_".into(), ' '),
            's' => (true, "\\t\\n\\x0c\\r ".into(), ' '),
            'x' => {
                let c = self.hex_byte()?;
                (false, String::new(), c)
            }
            c if Self::simple(c).is_some() => (false, String::new(), Self::simple(c).unwrap()),
            c if c.is_ascii() && !c.is_ascii_alphanumeric() => (false, String::new(), c),
            c => return self.fail(&format!("escape \\{c} inside a class")),
        })
    }

    fn char_class(&mut self) -> R<String> {
        self.i += 1;
        let negate = if self.p.get(self.i) == Some(&'^') {
            self.i += 1;
            true
        } else {
            false
        };
        let mut body = String::new();
        let mut first = true;
        loop {
            let Some(&ch) = self.p.get(self.i) else {
                return self.invalid("missing closing ]");
            };
            if ch == ']' && !first {
                self.i += 1;
                break;
            }
            first = false;
            if ch == '[' {
                return self.fail("'[' inside a class");
            }
            let (is_set, set, single) = if ch == '\\' {
                self.class_escape()?
            } else {
                self.i += 1;
                (false, String::new(), ch)
            };
            if is_set {
                body.push_str(&set);
                continue;
            }
            if self.ignorecase && !single.is_ascii() {
                return self.fail("case-insensitive match of a non-ASCII class");
            }
            if self.p.get(self.i) == Some(&'-') && self.p.get(self.i + 1).is_some_and(|c| *c != ']')
            {
                self.i += 1;
                let end = self.p[self.i];
                if end == '[' {
                    return self.fail("'[' inside a class");
                }
                let end = if end == '\\' {
                    let (is_set, _, c) = self.class_escape()?;
                    if is_set {
                        return self.fail("class as the end of a range");
                    }
                    c
                } else {
                    self.i += 1;
                    end
                };
                if (end as u32) < (single as u32) {
                    return self.invalid("invalid character class range");
                }
                if self.p.get(self.i) == Some(&'-')
                    && self.p.get(self.i + 1).is_some_and(|c| *c != ']')
                {
                    return self.fail("range followed by '-'");
                }
                body.push_str(&format!(
                    "{}-{}",
                    self.class_char(single),
                    self.class_char(end)
                ));
                continue;
            }
            body.push_str(&self.class_char(single));
        }
        Ok(format!("[{}{}]", if negate { "^" } else { "" }, body))
    }
}

fn compile_re2(pattern: &str, bytes: bool) -> R<Compiled> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut p = RegexParser {
        p: &chars,
        i: 0,
        groups: 0,
        names: vec![],
        multiline: false,
        dotall: false,
        ignorecase: false,
        context: false,
        boundary: false,
        bytes,
    };
    let (text, nullable) = p.parse()?;
    let mut flags = String::new();
    if bytes {
        flags.push_str("-u");
    }
    if p.multiline {
        flags.push('m');
    }
    if p.dotall {
        flags.push('s');
    }
    if p.ignorecase {
        flags.push('i');
    }
    let full = if flags.is_empty() {
        text
    } else {
        format!("(?{flags}){text}")
    };
    Ok(Compiled {
        text: full,
        groups: p.groups,
        nullable,
        context: p.context,
        ignorecase: p.ignorecase,
        empty: pattern.is_empty(),
        boundary: p.boundary,
    })
}

/// A compiled pattern on either text kind, matching on `&[u8]` positions (STRING text is UTF-8).
enum Re {
    S(regex::Regex),
    B(regex::bytes::Regex),
}

struct Match {
    end: usize,
    group: Option<(usize, usize)>,
}

impl Re {
    fn captures_at(&self, text: &[u8], start: usize, group: usize) -> Option<Match> {
        match self {
            Re::S(r) => {
                let s = std::str::from_utf8(text).ok()?;
                let c = r.captures_at(s, start)?;
                let m = c.get(0)?;
                Some(Match {
                    end: m.end(),
                    group: c.get(group).map(|g| (g.start(), g.end())),
                })
            }
            Re::B(r) => {
                let c = r.captures_at(text, start)?;
                let m = c.get(0)?;
                Some(Match {
                    end: m.end(),
                    group: c.get(group).map(|g| (g.start(), g.end())),
                })
            }
        }
    }

    fn captures_all(&self, text: &[u8], groups: usize) -> Vec<Vec<Option<(usize, usize)>>> {
        let collect =
            |c: &dyn Fn(usize) -> Option<(usize, usize)>| (0..=groups).map(c).collect::<Vec<_>>();
        match self {
            Re::S(r) => {
                let s = std::str::from_utf8(text).unwrap_or("");
                r.captures_iter(s)
                    .map(|c| collect(&|i| c.get(i).map(|g| (g.start(), g.end()))))
                    .collect()
            }
            Re::B(r) => r
                .captures_iter(text)
                .map(|c| collect(&|i| c.get(i).map(|g| (g.start(), g.end()))))
                .collect(),
        }
    }
}

type CachedRegex = Rc<(Compiled, Re)>;

#[derive(Default)]
struct RegexCache {
    map: RefCell<HashMap<(Vec<u8>, bool), CachedRegex>>,
}

impl RegexCache {
    fn get(&self, pattern: &Value) -> R<Rc<(Compiled, Re)>> {
        let (key, bytes) = match pattern {
            Value::String(s) => (s.as_bytes().to_vec(), false),
            Value::Bytes(b) => (b.clone(), true),
            _ => return Err(unsup("regular expression of this type")),
        };
        if let Some(hit) = self.map.borrow().get(&(key.clone(), bytes)) {
            return Ok(hit.clone());
        }
        let text: String = if bytes {
            key.iter().map(|b| *b as char).collect()
        } else {
            String::from_utf8(key.clone()).unwrap()
        };
        let compiled = compile_re2(&text, bytes)?;
        let re = if bytes {
            Re::B(
                regex::bytes::Regex::new(&compiled.text)
                    .map_err(|_| unsup("regular expression the regex crate rejects"))?,
            )
        } else {
            Re::S(
                regex::Regex::new(&compiled.text)
                    .map_err(|_| unsup("regular expression the regex crate rejects"))?,
            )
        };
        let entry = Rc::new((compiled, re));
        let mut map = self.map.borrow_mut();
        if map.len() > 256 {
            map.clear();
        }
        map.insert((key, bytes), entry.clone());
        Ok(entry)
    }
}

fn text_bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::String(s) => s.as_bytes().to_vec(),
        Value::Bytes(b) => b.clone(),
        _ => vec![],
    }
}

fn out(bytes: &[u8], as_bytes: bool) -> Value {
    if as_bytes {
        Value::Bytes(bytes.to_vec())
    } else {
        Value::String(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Byte offset of the 1-based character `position` (for STRING; bytes are their own positions).
fn byte_offset(text: &[u8], position: usize, as_bytes: bool) -> usize {
    if as_bytes {
        return position.min(text.len());
    }
    let s = std::str::from_utf8(text).unwrap_or("");
    s.char_indices().nth(position).map_or(s.len(), |(i, _)| i)
}

fn units(text: &[u8], as_bytes: bool) -> usize {
    if as_bytes {
        text.len()
    } else {
        std::str::from_utf8(text).map_or(0, |s| s.chars().count())
    }
}

fn check_text(c: &Compiled, text: &[u8], as_bytes: bool) -> R<()> {
    if c.ignorecase && !text.is_ascii() {
        return Err(unsup(
            "case-insensitive regular expression on a non-ASCII value",
        ));
    }
    if c.boundary && !as_bytes && !text.is_ascii() {
        return Err(unsup("\\b or \\B on a non-ASCII value"));
    }
    Ok(())
}

fn capture_group(c: &Compiled) -> R<usize> {
    if c.groups > 1 {
        return Err(rt("Regular expressions passed into extraction functions must not have more than 1 capturing group"));
    }
    Ok(usize::from(c.groups == 1))
}

fn search_from(
    c: &Compiled,
    re: &Re,
    text: &[u8],
    position: i64,
    occurrence: i64,
    as_bytes: bool,
    what: &str,
) -> R<Option<Match>> {
    let len = units(text, as_bytes);
    if position < 1 || occurrence < 1 {
        return Err(unsup(format!(
            "{what} with a non-positive position or occurrence"
        )));
    }
    if position > len as i64 && !(position == 1 && len == 0) {
        return Err(unsup(format!("{what} with a position beyond the value")));
    }
    if (position > 1 || occurrence > 1) && c.context {
        return Err(unsup(format!(
            "{what} resumed in the middle of a value with an anchor or word boundary in the pattern"
        )));
    }
    if occurrence > 1 && c.nullable {
        return Err(unsup(format!(
            "{what} occurrence of a pattern that can match the empty string"
        )));
    }
    let group = capture_group(c)?;
    let mut start = byte_offset(text, (position - 1) as usize, as_bytes);
    let mut found = None;
    for _ in 0..occurrence {
        let Some(m) = re.captures_at(text, start, group) else {
            return Ok(None);
        };
        start = m.end;
        found = Some(m);
    }
    Ok(found)
}

fn parse_replacement(template: &[u8], groups: usize) -> R<Vec<Result<Vec<u8>, usize>>> {
    let mut parts = Vec::new();
    let mut buf = Vec::new();
    let mut i = 0;
    while i < template.len() {
        let ch = template[i];
        if ch != b'\\' {
            buf.push(ch);
            i += 1;
            continue;
        }
        match template.get(i + 1) {
            Some(b'\\') => buf.push(b'\\'),
            Some(d) if d.is_ascii_digit() => {
                let n = (d - b'0') as usize;
                if n > groups {
                    return Err(unsup(
                        "REGEXP_REPLACE referring to a group the pattern lacks",
                    ));
                }
                if !buf.is_empty() {
                    parts.push(Ok(std::mem::take(&mut buf)));
                }
                parts.push(Err(n));
            }
            _ => {
                return Err(unsup(
                    "REGEXP_REPLACE with a backslash that is not \\\\ or \\digit",
                ))
            }
        }
        i += 2;
    }
    if !buf.is_empty() {
        parts.push(Ok(buf));
    }
    Ok(parts)
}

fn regexp(c: &Compiler, call: &Call, cx: &Cx) -> R<CExpr> {
    let name = call.name.clone();
    let (low, high) = match name.as_str() {
        "REGEXP_CONTAINS" | "REGEXP_EXTRACT_ALL" => (2, 2),
        "REGEXP_REPLACE" => (3, 3),
        "REGEXP_INSTR" => (2, 5),
        _ => (2, 4),
    };
    call.arity(low, high)?;
    let args = call.args(c, cx)?;
    let text_count = if name == "REGEXP_REPLACE" { 3 } else { 2 };
    let (t, texts) = text_args(c, &args[..text_count], &name)?;
    let mut all = texts;
    for a in &args[text_count..] {
        all.push(typed_arg(c, a, EvalType::Int64, &name)?);
    }
    let as_bytes = t == EvalType::Bytes;
    let cache = Rc::new(RegexCache::default());
    let out_type = match name.as_str() {
        "REGEXP_CONTAINS" => EvalType::Bool,
        "REGEXP_INSTR" => EvalType::Int64,
        "REGEXP_EXTRACT_ALL" => EvalType::array(t.clone()),
        _ => t.clone(),
    };
    Ok(lift_n(&all, out_type, move |values, _| {
        let entry = cache.get(&values[1])?;
        let (compiled, re) = (&entry.0, &entry.1);
        let text = text_bytes(&values[0]);
        check_text(compiled, &text, as_bytes)?;
        match name.as_str() {
            "REGEXP_CONTAINS" => Ok(Value::Bool(re.captures_at(&text, 0, 0).is_some())),
            "REGEXP_EXTRACT" | "REGEXP_SUBSTR" => {
                let position = values.get(2).and_then(Value::as_i64).unwrap_or(1);
                let occurrence = values.get(3).and_then(Value::as_i64).unwrap_or(1);
                let group = capture_group(compiled)?;
                let _ = group;
                let Some(m) =
                    search_from(compiled, re, &text, position, occurrence, as_bytes, &name)?
                else {
                    return Ok(Value::Null);
                };
                Ok(m.group
                    .map_or(Value::Null, |(a, b)| out(&text[a..b], as_bytes)))
            }
            "REGEXP_EXTRACT_ALL" => {
                let group = capture_group(compiled)?;
                if compiled.empty {
                    let n = units(&text, as_bytes);
                    if n == 0 {
                        return Err(unsup(
                            "REGEXP_EXTRACT_ALL of an empty pattern on an empty value",
                        ));
                    }
                    return Ok(Value::Array(vec![out(b"", as_bytes); n]));
                }
                if compiled.nullable {
                    return Err(unsup(
                        "REGEXP_EXTRACT_ALL with a pattern that can match the empty string",
                    ));
                }
                if compiled.context {
                    return Err(unsup(
                        "REGEXP_EXTRACT_ALL with an anchor or word boundary in the pattern",
                    ));
                }
                let mut items = Vec::new();
                for caps in re.captures_all(&text, compiled.groups) {
                    let Some((a, b)) = caps[group] else {
                        return Err(unsup(
                            "REGEXP_EXTRACT_ALL with a group that did not take part in a match",
                        ));
                    };
                    items.push(out(&text[a..b], as_bytes));
                }
                Ok(Value::Array(items))
            }
            "REGEXP_REPLACE" => {
                let template = text_bytes(&values[2]);
                let parts = parse_replacement(&template, compiled.groups)?;
                if compiled.empty {
                    if parts.iter().any(|p| matches!(p, Err(n) if *n != 0)) {
                        return Err(unsup(
                            "REGEXP_REPLACE of an empty pattern referring to a group",
                        ));
                    }
                    let rep: Vec<u8> = parts
                        .iter()
                        .filter_map(|p| p.as_ref().ok())
                        .flatten()
                        .copied()
                        .collect();
                    let mut result = rep.clone();
                    if as_bytes {
                        for b in &text {
                            result.push(*b);
                            result.extend_from_slice(&rep);
                        }
                    } else {
                        for ch in std::str::from_utf8(&text).unwrap_or("").chars() {
                            let mut buf = [0u8; 4];
                            result.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            result.extend_from_slice(&rep);
                        }
                    }
                    return Ok(out(&result, as_bytes));
                }
                if compiled.nullable {
                    return Err(unsup(
                        "REGEXP_REPLACE with a pattern that can match the empty string",
                    ));
                }
                if compiled.context {
                    return Err(unsup(
                        "REGEXP_REPLACE with an anchor or word boundary in the pattern",
                    ));
                }
                let mut result = Vec::new();
                let mut last = 0;
                for caps in re.captures_all(&text, compiled.groups) {
                    let (s, e) = caps[0].unwrap();
                    result.extend_from_slice(&text[last..s]);
                    for part in &parts {
                        match part {
                            Ok(lit) => result.extend_from_slice(lit),
                            Err(n) => {
                                if let Some((a, b)) = caps[*n] {
                                    result.extend_from_slice(&text[a..b]);
                                }
                            }
                        }
                    }
                    last = e;
                }
                result.extend_from_slice(&text[last..]);
                Ok(out(&result, as_bytes))
            }
            _ => {
                let position = values.get(2).and_then(Value::as_i64).unwrap_or(1);
                let occurrence = values.get(3).and_then(Value::as_i64).unwrap_or(1);
                let option = values.get(4).and_then(Value::as_i64).unwrap_or(0);
                capture_group(compiled)?;
                if option != 0 && option != 1 {
                    return Err(unsup("REGEXP_INSTR with an option other than 0 or 1"));
                }
                let n = units(&text, as_bytes) as i64;
                if compiled.empty && n > 0 && (1..=n).contains(&position) && occurrence >= 1 {
                    return Ok(Value::Int64(0));
                }
                if compiled.nullable {
                    return Err(unsup(
                        "REGEXP_INSTR with a pattern that can match the empty string",
                    ));
                }
                let Some(m) = search_from(
                    compiled,
                    re,
                    &text,
                    position,
                    occurrence,
                    as_bytes,
                    "REGEXP_INSTR",
                )?
                else {
                    return Ok(Value::Int64(0));
                };
                let Some((a, b)) = m.group else {
                    return Err(unsup(
                        "REGEXP_INSTR with a group that did not take part in the match",
                    ));
                };
                let at = if option == 1 { b } else { a };
                Ok(Value::Int64(units(&text[..at], as_bytes) as i64 + 1))
            }
        }
    }))
}

// --- FORMAT ------------------------------------------------------------------------------------------------------
//
// Implemented: `%[flags][width][.precision]specifier` with flags `- + space # 0`, `*` for width and precision,
// `d i x X o` on INT64, `f F e E g G` on FLOAT64, `s t T` on STRING, `t T` on INT64/BOOL (`t` on finite FLOAT64),
// and `%%`. Everything else is declined when met.

#[derive(Clone)]
struct Spec {
    flags: String,
    width: Option<Option<usize>>,
    prec: Option<Option<usize>>,
    conv: char,
}

enum Part {
    Lit(String),
    Spec(Spec),
}

fn parse_format(template: &str) -> R<Vec<Part>> {
    let t: Vec<char> = template.chars().collect();
    let mut parts = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < t.len() {
        if t[i] != '%' {
            buf.push(t[i]);
            i += 1;
            continue;
        }
        i += 1;
        let mut flags = String::new();
        while i < t.len() && "-+ #0'".contains(t[i]) {
            flags.push(t[i]);
            i += 1;
        }
        // width: None = absent, Some(None) = '*', Some(Some(n)) = n
        let width = if i < t.len() && t[i] == '*' {
            i += 1;
            Some(None)
        } else {
            let start = i;
            while i < t.len() && t[i].is_ascii_digit() {
                i += 1;
            }
            if i > start {
                Some(Some(
                    t[start..i]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .map_err(|_| unsup("FORMAT width"))?,
                ))
            } else {
                None
            }
        };
        let mut prec = None;
        if i < t.len() && t[i] == '.' {
            i += 1;
            if i < t.len() && t[i] == '*' {
                i += 1;
                prec = Some(None);
            } else {
                let start = i;
                while i < t.len() && t[i].is_ascii_digit() {
                    i += 1;
                }
                prec = Some(Some(if i > start {
                    t[start..i]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .map_err(|_| unsup("FORMAT precision"))?
                } else {
                    0
                }));
            }
        }
        let Some(&conv) = t.get(i) else {
            return Err(unsup("FORMAT pattern ending inside a specifier"));
        };
        i += 1;
        if flags.contains('\'') {
            return Err(unsup("FORMAT flag '"));
        }
        if conv == '%' {
            if !flags.is_empty() || width.is_some() || prec.is_some() {
                return Err(unsup("FORMAT %% with flags"));
            }
            buf.push('%');
            continue;
        }
        if !"dixXofFeEgGstT".contains(conv) {
            return Err(unsup(format!("FORMAT specifier %{conv}")));
        }
        if !buf.is_empty() {
            parts.push(Part::Lit(std::mem::take(&mut buf)));
        }
        parts.push(Part::Spec(Spec {
            flags,
            width,
            prec,
            conv,
        }));
    }
    if !buf.is_empty() {
        parts.push(Part::Lit(buf));
    }
    Ok(parts)
}

fn pad(body: String, width: Option<usize>, flags: &str, sign_len: usize, zero_ok: bool) -> String {
    let Some(w) = width else { return body };
    let len = body.chars().count();
    if len >= w {
        return body;
    }
    if flags.contains('-') {
        return format!("{body}{}", " ".repeat(w - len));
    }
    if flags.contains('0') && zero_ok {
        let (sign, rest) = body.split_at(sign_len);
        return format!("{sign}{}{rest}", "0".repeat(w - len));
    }
    format!("{}{body}", " ".repeat(w - len))
}

fn format_int(spec: &Spec, width: Option<usize>, prec: Option<usize>, value: i64) -> R<String> {
    let flags = &spec.flags;
    let (sign, prefix, mut digits) = if "di".contains(spec.conv) {
        if flags.contains('#') {
            return Err(unsup("FORMAT # flag with %d"));
        }
        let sign = if value < 0 {
            "-"
        } else if flags.contains('+') {
            "+"
        } else if flags.contains(' ') {
            " "
        } else {
            ""
        };
        (
            sign.to_string(),
            String::new(),
            value.unsigned_abs().to_string(),
        )
    } else {
        if value < 0 {
            return Err(unsup("FORMAT of a negative integer with %x %X %o"));
        }
        if flags.contains('+') || flags.contains(' ') {
            return Err(unsup("FORMAT sign flags with %x %X %o"));
        }
        let digits = match spec.conv {
            'x' => format!("{value:x}"),
            'X' => format!("{value:X}"),
            _ => format!("{value:o}"),
        };
        let prefix = if flags.contains('#') && spec.conv != 'o' && value != 0 {
            format!("0{}", spec.conv)
        } else {
            String::new()
        };
        let digits = if flags.contains('#') && spec.conv == 'o' && !digits.starts_with('0') {
            format!("0{digits}")
        } else {
            digits
        };
        (String::new(), prefix, digits)
    };
    if let Some(p) = prec {
        if p == 0 && value == 0 {
            return Err(unsup("FORMAT %.0d of zero"));
        }
        while digits.len() < p {
            digits.insert(0, '0');
        }
    }
    let head = format!("{sign}{prefix}");
    Ok(pad(
        format!("{head}{digits}"),
        width,
        flags,
        head.len(),
        prec.is_none(),
    ))
}

fn format_float(spec: &Spec, width: Option<usize>, prec: Option<usize>, value: f64) -> R<String> {
    let flags = &spec.flags;
    let upper = spec.conv.is_ascii_uppercase();
    if !value.is_finite() {
        if !flags.is_empty() || width.is_some() || prec.is_some() {
            return Err(unsup(
                "FORMAT of a non-finite float with flags, width or precision",
            ));
        }
        let text = if value.is_nan() {
            "nan".to_string()
        } else if value > 0.0 {
            "inf".to_string()
        } else {
            "-inf".to_string()
        };
        return Ok(if upper { text.to_uppercase() } else { text });
    }
    let p = prec.unwrap_or(6);
    let alt = flags.contains('#');
    let mut body = match spec.conv.to_ascii_lowercase() {
        'f' => {
            let mut s = format!("{:.*}", p, value.abs());
            if alt && p == 0 {
                s.push('.');
            }
            s
        }
        'e' => {
            let mut s = fmt_e(value.abs(), p, upper);
            if alt && p == 0 {
                if let Some(i) = s.find(['e', 'E']) {
                    s.insert(i, '.');
                }
            }
            s
        }
        _ => fmt_g(value.abs(), p, alt, upper),
    };
    let negative = value.is_sign_negative();
    let sign = if negative {
        "-"
    } else if flags.contains('+') {
        "+"
    } else if flags.contains(' ') {
        " "
    } else {
        ""
    };
    body = format!("{sign}{body}");
    Ok(pad(body, width, flags, sign.len(), true))
}

fn sql_string_literal(value: &str) -> R<String> {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (' '..='~').contains(&c) && !"\"'`?".contains(c) => out.push(c),
            c if !c.is_ascii() && !c.is_control() => out.push(c),
            _ => {
                return Err(unsup(
                    "FORMAT %T of a string with quotes, control or non-printable characters",
                ))
            }
        }
    }
    out.push('"');
    Ok(out)
}

fn format_text(spec: &Spec, width: Option<usize>, prec: Option<usize>, value: &Value) -> R<String> {
    let conv = spec.conv;
    let mut text = match value {
        Value::String(s) => {
            if "st".contains(conv) {
                s.clone()
            } else {
                sql_string_literal(s)?
            }
        }
        Value::Int64(i) if "tT".contains(conv) => i.to_string(),
        Value::Bool(b) if "tT".contains(conv) => b.to_string(),
        Value::Float64(f) if conv == 't' && f.is_finite() => format_double(*f),
        other => {
            return Err(unsup(format!(
                "FORMAT %{conv} of {}",
                v::type_name_of(other)
            )))
        }
    };
    if spec.flags.chars().any(|c| c != '-') {
        return Err(unsup("FORMAT flags other than - on %s %t %T"));
    }
    if (width.is_some() || prec.is_some()) && !text.is_ascii() {
        return Err(unsup("FORMAT width or precision on non-ASCII text"));
    }
    if let Some(p) = prec {
        text.truncate(p);
    }
    Ok(pad(text, width, &spec.flags, 0, false))
}

fn format_values(types: &[EvalType], template: &str, values: &[Value]) -> R<Value> {
    let parts = parse_format(template)?;
    let mut out = String::new();
    let mut index = 0;
    let too_few = |index: usize| {
        rt(format!(
            "Too few arguments to FORMAT for pattern \"{template}\"; Expected {}; Got {}",
            index + 2,
            values.len() + 1
        ))
    };
    for part in &parts {
        let spec = match part {
            Part::Lit(s) => {
                out.push_str(s);
                continue;
            }
            Part::Spec(s) => s,
        };
        let starred = matches!(spec.width, Some(None)) || matches!(spec.prec, Some(None));
        let mut resolve = |operand: Option<Option<usize>>| -> R<Result<Option<usize>, ()>> {
            match operand {
                None => Ok(Ok(None)),
                Some(Some(n)) => Ok(Ok(Some(n))),
                Some(None) => {
                    if index >= values.len() {
                        return Err(too_few(index));
                    }
                    let i = index;
                    index += 1;
                    match &values[i] {
                        Value::Null => Ok(Err(())),
                        Value::Int64(n) if *n < 0 => Err(unsup("FORMAT with a negative * operand")),
                        Value::Int64(n) => Ok(Ok(Some(*n as usize))),
                        _ => Err(rt(
                            "Invalid type for the * argument of FORMAT; Expected integer",
                        )),
                    }
                }
            }
        };
        let Ok(width) = resolve(spec.width)? else {
            return Ok(Value::Null);
        };
        let Ok(prec) = resolve(spec.prec)? else {
            return Ok(Value::Null);
        };
        if index >= values.len() {
            return Err(too_few(index));
        }
        let i = index;
        index += 1;
        let value = &values[i];
        let kind = &types[i];
        if value.is_null() {
            if starred && "dixXofFeEgG".contains(spec.conv) {
                return Ok(Value::Null);
            }
            return Err(unsup("FORMAT with a NULL argument"));
        }
        let not_integer = matches!(kind, EvalType::String | EvalType::Bytes | EvalType::Bool);
        if "dixXo".contains(spec.conv) {
            let Value::Int64(n) = value else {
                if not_integer {
                    return Err(rt(format!(
                        "Invalid type for argument {} to FORMAT; Expected integer; Got {kind}",
                        i + 2
                    )));
                }
                return Err(unsup(format!("FORMAT %{} of {kind}", spec.conv)));
            };
            out.push_str(&format_int(spec, width, prec, *n)?);
        } else if "fFeEgG".contains(spec.conv) {
            let Value::Float64(x) = value else {
                if not_integer {
                    return Err(rt(format!(
                        "Invalid type for argument {} to FORMAT; Expected floating point; Got {kind}",
                        i + 2
                    )));
                }
                return Err(unsup(format!("FORMAT %{} of {kind}", spec.conv)));
            };
            out.push_str(&format_float(spec, width, prec, *x)?);
        } else {
            out.push_str(&format_text(spec, width, prec, value)?);
        }
    }
    if index != values.len() {
        return Err(rt(format!(
            "Too many arguments to FORMAT for pattern \"{template}\"; Expected {}; Got {}",
            index + 1,
            values.len() + 1
        )));
    }
    Ok(Value::String(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_re2() {
        let c = compile_re2(r"\d+(\w)", false).unwrap();
        assert_eq!(c.groups, 1);
        assert!(!c.nullable);
        let c = compile_re2(r"a*", false).unwrap();
        assert!(c.nullable);
        assert!(compile_re2(r"(?=a)", false).is_err());
    }

    #[test]
    fn formats_like_printf() {
        let f = |t: &str, v: Vec<Value>| -> String {
            let types: Vec<EvalType> = v
                .iter()
                .map(|x| match x {
                    Value::Int64(_) => EvalType::Int64,
                    Value::Float64(_) => EvalType::Float64,
                    _ => EvalType::String,
                })
                .collect();
            match format_values(&types, t, &v).unwrap() {
                Value::String(s) => s,
                _ => String::new(),
            }
        };
        assert_eq!(
            f(
                "%05d|%-4d|%x",
                vec![Value::Int64(42), Value::Int64(7), Value::Int64(255)]
            ),
            "00042|7   |ff"
        );
        assert_eq!(
            f(
                "%.2f %e %g",
                vec![
                    Value::Float64(1.23456),
                    Value::Float64(12345.678),
                    Value::Float64(0.0001)
                ]
            ),
            "1.23 1.234568e+04 0.0001"
        );
        assert_eq!(
            f("%s-%t", vec![Value::String("a".into()), Value::Int64(3)]),
            "a-3"
        );
    }
}
