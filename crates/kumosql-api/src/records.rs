//! Line-delimited JSON (NDJSON) records: one self-describing object per line.
//!
//! `lineage --format ndjson` and `impact --format ndjson` write one record per edge. Every record
//! carries the `schema` and `kumosql_version` of a report, a `record` kind and the `command` that
//! wrote it, so a line is valid on its own; `kumosql schema lineage` describes them. Records are
//! compact, `\n`-terminated and written in a fixed order, the same on every OS.

use serde_json::{json, Value};

use crate::{Command, VERSION};

/// The last record of an answer that may lack edges, with the reasons.
pub(crate) fn incomplete<'a>(command: &str, reasons: impl IntoIterator<Item = &'a str>) -> Value {
    let reasons: Vec<&str> = reasons.into_iter().collect();
    record(command, "incomplete", json!({"reasons": reasons}))
}

/// A record of `kind` (`edge`, `consumer` or `incomplete`) written by `command`, around the fields in `body`.
pub(crate) fn record(command: &str, kind: &str, body: Value) -> Value {
    let mut out = match body {
        Value::Object(fields) => fields,
        _ => serde_json::Map::new(),
    };
    out.insert("schema".into(), json!(Command::Lineage.schema_id()));
    out.insert("kumosql_version".into(), json!(VERSION));
    out.insert("record".into(), json!(kind));
    out.insert("command".into(), json!(command));
    Value::Object(out)
}

/// The records as lines of compact JSON.
pub(crate) fn render(records: impl IntoIterator<Item = Value>) -> String {
    let mut text = String::new();
    for record in records {
        text.push_str(&serde_json::to_string(&record).unwrap_or_default());
        text.push('\n');
    }
    text
}
