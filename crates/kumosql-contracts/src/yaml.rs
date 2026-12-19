//! The YAML form of the manifest: the same document as the JSON form, read into the same JSON
//! value and then through the same strict reader, and written from the same normalized value.
//!
//! YAML is wider than JSON, so the reader refuses what JSON cannot say or what would make a file
//! mean something its text does not show: anchors and aliases, tags, mapping keys that are not
//! strings, duplicate mapping keys, numbers that are not finite and more than one document. Errors
//! give a place (`contracts[2].fact`) or a line and column, never a fragment of the text.

use serde_json::{Map, Number, Value};
use serde_yaml::Value as Yaml;

use crate::manifest::{clip, join, ManifestError};

/// Characters from the private-use area that stand in for `&` when anchors are looked for. The
/// first one the text does not contain is used.
const STAND_INS: [char; 4] = ['\u{E000}', '\u{E001}', '\u{E002}', '\u{E003}'];

/// Reads YAML text into the JSON value the manifest reader takes.
pub(crate) fn parse(text: &str) -> Result<Value, ManifestError> {
    if !text.contains('&') {
        // Without `&` there is no anchor, so an alias can only be an unknown one, which the
        // parser refuses.
        return convert(&load(text)?, "$");
    }
    // Anchors are found by reading the text a second time with every `&` replaced by a
    // character that means nothing to YAML. Where `&` is part of a scalar or a comment the two
    // readings agree once the stand-in is mapped back; an anchor turns into text (so the
    // readings differ) and an alias of it is left without its anchor (so the second fails).
    let Some(stand_in) = STAND_INS.iter().copied().find(|c| !text.contains(*c)) else {
        return Err(ManifestError::new(
            "$",
            "the text holds characters that keep anchors from being checked",
        ));
    };
    let swapped = text.replace('&', &stand_in.to_string());
    let second = match load(&swapped) {
        Ok(yaml) => yaml,
        Err(_) => {
            // a genuine syntax error is reported where it is; otherwise the anchor broke it
            load(text)?;
            return Err(anchors());
        }
    };
    let first = convert(&load(text)?, "$")?;
    let mut second = convert(&second, "$").map_err(|_| anchors())?;
    let mut first_mapped = first.clone();
    unmark(&mut first_mapped, stand_in);
    unmark(&mut second, stand_in);
    if first_mapped != second {
        return Err(anchors());
    }
    Ok(first)
}

/// Writes the manifest's JSON value as YAML. Keys come out in the order of the value (sorted),
/// and strings that would read back as another type are quoted, so the text reads back to the
/// same value.
pub(crate) fn write(doc: &Value) -> Result<String, ManifestError> {
    serde_yaml::to_string(doc).map_err(|_| ManifestError::new("$", "cannot write YAML"))
}

fn anchors() -> ManifestError {
    ManifestError::new("$", "YAML anchors and aliases are not accepted")
}

fn load(text: &str) -> Result<Yaml, ManifestError> {
    serde_yaml::from_str::<Yaml>(text).map_err(|e| {
        let what = class(&e.to_string());
        let message = match e.location() {
            Some(at) => format!(
                "not valid YAML (line {}, column {}): {what}",
                at.line(),
                at.column()
            ),
            None => format!("not valid YAML: {what}"),
        };
        if what == ALIAS {
            anchors()
        } else {
            ManifestError::new("$", clip(&message))
        }
    })
}

const ALIAS: &str = "alias";

/// A parser error as a fixed class, so no fragment of the text (a duplicate key, a scalar) is
/// echoed.
fn class(message: &str) -> &'static str {
    if message.contains("duplicate entry") {
        "duplicate mapping key"
    } else if message.contains("unknown anchor") {
        ALIAS
    } else if message.contains("more than one document") {
        "more than one YAML document"
    } else if message.contains("recursion limit exceeded") {
        "nested too deeply"
    } else if message.contains("repetition limit exceeded") {
        "too many repetitions"
    } else {
        "syntax error"
    }
}

fn convert(yaml: &Yaml, path: &str) -> Result<Value, ManifestError> {
    Ok(match yaml {
        Yaml::Null => Value::Null,
        Yaml::Bool(b) => Value::Bool(*b),
        Yaml::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                Value::Number(u.into())
            } else {
                n.as_f64()
                    .and_then(Number::from_f64)
                    .map(Value::Number)
                    .ok_or_else(|| ManifestError::new(path, "must be a finite number"))?
            }
        }
        Yaml::String(s) => Value::String(s.clone()),
        Yaml::Sequence(items) => Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(i, item)| convert(item, &format!("{path}[{i}]")))
                .collect::<Result<_, _>>()?,
        ),
        Yaml::Mapping(entries) => {
            let mut map = Map::new();
            for (key, value) in entries {
                let Yaml::String(key) = key else {
                    return Err(ManifestError::new(path, "a mapping key is not a string"));
                };
                let value = convert(value, &join(path, key))?;
                map.insert(key.clone(), value);
            }
            Value::Object(map)
        }
        Yaml::Tagged(_) => return Err(ManifestError::new(path, "YAML tags are not accepted")),
    })
}

/// Maps the stand-in back to `&` in every key and string.
fn unmark(value: &mut Value, stand_in: char) {
    let fix = |s: &str| s.replace(stand_in, "&");
    match value {
        Value::String(s) => *s = fix(s),
        Value::Array(items) => items.iter_mut().for_each(|v| unmark(v, stand_in)),
        Value::Object(map) => {
            let old = std::mem::take(map);
            for (k, mut v) in old {
                unmark(&mut v, stand_in);
                map.insert(fix(&k), v);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}
