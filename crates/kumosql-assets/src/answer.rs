//! Bounded answers, shared by the command line and the agent-facing server.
//!
//! An agent pays for every byte it reads, so an answer is small by construction. A question builds
//! an [`Answer`]: a one-sentence summary, a few core fields, counts, lists, the things it could not
//! determine (each with a reason) and the next step. [`render`] turns it into one JSON object that
//! fits `max_bytes` (about 2 KB by default): when it does not fit, the longest lists are cut and the
//! answer says how many items it showed (`readers_shown: "1-6 of 7"`), and `more` names the
//! argument that asks for the rest (`offset=6`, or `max_bytes=2129`). `unknown` and `next` are cut
//! last and always keep one entry.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use serde_json::{Map, Value};

pub const DEFAULT_BYTES: usize = 2000;
pub const MIN_BYTES: usize = 1000;
pub const MAX_BYTES: usize = 20000;
pub const MAX_CLIP: usize = 160;

/// A question that cannot be answered as asked. The answer says why and what to do instead.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub message: String,
    pub next: Vec<String>,
    pub extra: BTreeMap<String, Value>,
}

impl ToolError {
    pub fn new(message: impl Into<String>) -> Self {
        ToolError {
            message: message.into(),
            next: Vec::new(),
            extra: BTreeMap::new(),
        }
    }

    pub fn with_next(mut self, step: impl Into<String>) -> Self {
        self.next.push(step.into());
        self
    }

    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.extra.insert(key.to_string(), value.into());
        self
    }

    /// `{"error": ..., extra..., "next": [...]}`, strings clipped.
    pub fn body(&self) -> Value {
        let mut out = Map::new();
        out.insert("error".into(), Value::String(self.message.clone()));
        for (k, v) in &self.extra {
            out.insert(k.clone(), v.clone());
        }
        if !self.next.is_empty() {
            out.insert(
                "next".into(),
                Value::Array(self.next.iter().cloned().map(Value::String).collect()),
            );
        }
        clip_strings(&Value::Object(out), 300)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

/// A list inside an answer: `items` is the page shown from `offset`, `total` counts all of them.
#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub items: Vec<Value>,
    pub total: usize,
    pub offset: usize,
    /// The list that `offset` pages.
    pub primary: bool,
    /// The fewest items kept when the answer must shrink.
    pub keep: usize,
}

/// What a question returns; [`render`] bounds it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Answer {
    pub summary: String,
    pub fields: IndexMap<String, Value>,
    pub counts: IndexMap<String, Value>,
    pub lists: IndexMap<String, Listing>,
}

impl Answer {
    pub fn new(summary: impl Into<String>) -> Self {
        Answer {
            summary: summary.into(),
            ..Answer::default()
        }
    }

    pub fn field(&mut self, key: &str, value: impl Into<Value>) {
        self.fields.insert(key.to_string(), value.into());
    }

    pub fn count(&mut self, key: &str, value: impl Into<Value>) {
        self.counts.insert(key.to_string(), value.into());
    }

    /// Add a list (left out when it has no items and no total).
    pub fn add_list(
        &mut self,
        name: &str,
        items: Vec<Value>,
        total: Option<usize>,
        offset: usize,
        primary: bool,
    ) {
        let total = total.unwrap_or(offset + items.len());
        if items.is_empty() && total == 0 {
            return;
        }
        self.lists.insert(
            name.to_string(),
            Listing {
                items,
                total,
                offset,
                primary,
                keep: 0,
            },
        );
    }

    fn push_kept(&mut self, name: &str, entry: Value) {
        let listing = self.lists.entry(name.to_string()).or_insert(Listing {
            items: Vec::new(),
            total: 0,
            offset: 0,
            primary: false,
            keep: 1,
        });
        listing.items.push(entry);
        listing.total = listing.items.len();
    }

    /// Something the question could not determine. It stays in the answer, with its reason.
    pub fn unknown(&mut self, what: impl Into<String>, reason: impl Into<String>) {
        let mut entry = Map::new();
        entry.insert("what".into(), Value::String(what.into()));
        entry.insert("reason".into(), Value::String(reason.into()));
        self.push_kept("unknown", Value::Object(entry));
    }

    pub fn next(&mut self, step: impl Into<String>) {
        self.push_kept("next", Value::String(step.into()));
    }

    /// The `unknown` entries as `(what, reason)`.
    pub fn unknowns(&self) -> Vec<(String, String)> {
        self.lists
            .get("unknown")
            .map(|l| {
                l.items
                    .iter()
                    .map(|i| {
                        (
                            i["what"].as_str().unwrap_or("").to_string(),
                            i["reason"].as_str().unwrap_or("").to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The whole answer with nothing cut.
    pub fn full(&self) -> Value {
        render(self, usize::MAX / 4)
    }
}

/// Bytes of `value` as compact JSON.
pub fn size(value: &Value) -> usize {
    serde_json::to_string(value).map(|s| s.len()).unwrap_or(0)
}

/// Spaces collapsed and the text cut at `limit` characters with `...`.
pub fn clip(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= limit {
        return text;
    }
    let keep = limit.saturating_sub(3).max(1);
    format!("{}...", text.chars().take(keep).collect::<String>())
}

fn clip_strings(value: &Value, limit: usize) -> Value {
    match value {
        Value::String(s) => Value::String(clip(s, limit)),
        Value::Array(items) => Value::Array(items.iter().map(|i| clip_strings(i, limit)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), clip_strings(v, limit)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn put(out: &mut Map<String, Value>, name: &str, listing: &Listing, count: usize) {
    if listing.items.is_empty() && listing.total == 0 {
        return;
    }
    if count > 0 {
        out.insert(
            name.to_string(),
            Value::Array(listing.items[..count].to_vec()),
        );
    }
    let complete = count == listing.items.len()
        && listing.total == listing.offset + listing.items.len()
        && listing.offset == 0;
    if !complete {
        let text = if count > 0 {
            format!(
                "{}-{} of {}",
                listing.offset + 1,
                listing.offset + count,
                listing.total
            )
        } else {
            format!("0 of {}", listing.total)
        };
        out.insert(format!("{name}_shown"), Value::String(text));
    }
}

fn more(answer: &Answer, shown: &IndexMap<String, usize>, full: usize, max_bytes: usize) -> String {
    let mut parts = Vec::new();
    for (name, listing) in &answer.lists {
        let count = shown[name];
        if listing.primary
            && listing.offset + count < listing.total
            && (count > 0 || listing.offset > 0)
        {
            parts.push(format!(
                "offset={} for the next {name}",
                listing.offset + count
            ));
        }
    }
    let cut = answer
        .lists
        .iter()
        .any(|(name, listing)| shown[name] < listing.items.len());
    if cut {
        parts.push(format!(
            "max_bytes={} for everything on this page",
            MAX_BYTES.min((full + 100).max(max_bytes + 1))
        ));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("Ask again with {}.", parts.join(", or "))
}

fn build(answer: &Answer, shown: &IndexMap<String, usize>, more_text: Option<&str>) -> Value {
    let mut out = Map::new();
    out.insert("answer".into(), Value::String(answer.summary.clone()));
    for (k, v) in &answer.fields {
        out.insert(k.clone(), v.clone());
    }
    if !answer.counts.is_empty() {
        out.insert(
            "counts".into(),
            Value::Object(
                answer
                    .counts
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            ),
        );
    }
    for (name, listing) in &answer.lists {
        if name != "unknown" && name != "next" {
            put(&mut out, name, listing, shown[name]);
        }
    }
    for name in ["unknown", "next"] {
        if let Some(listing) = answer.lists.get(name) {
            put(&mut out, name, listing, shown[name]);
        }
    }
    if let Some(text) = more_text.filter(|t| !t.is_empty()) {
        out.insert("more".into(), Value::String(text.to_string()));
    }
    Value::Object(out)
}

/// The answer as one JSON object of at most about `max_bytes` bytes, saying what it left out.
pub fn render(answer: &Answer, max_bytes: usize) -> Value {
    let mut shown: IndexMap<String, usize> = answer
        .lists
        .iter()
        .map(|(n, l)| (n.clone(), l.items.len()))
        .collect();
    let full = size(&build(answer, &shown, None));
    loop {
        let text = more(answer, &shown, full, max_bytes);
        if size(&build(answer, &shown, Some(&text))) <= max_bytes {
            break;
        }
        // cut the plain lists first; unknowns and next steps go only when nothing else is left
        let mut candidates: Vec<&String> = answer
            .lists
            .iter()
            .filter(|(n, l)| shown[*n] > 0 && l.keep == 0)
            .map(|(n, _)| n)
            .collect();
        if candidates.is_empty() {
            candidates = answer
                .lists
                .iter()
                .filter(|(n, l)| shown[*n] > l.keep)
                .map(|(n, _)| n)
                .collect();
        }
        let Some(name) = candidates
            .into_iter()
            .max_by_key(|n| {
                let items = Value::Array(answer.lists[*n].items[..shown[*n]].to_vec());
                (size(&items), (*n).clone())
            })
            .cloned()
        else {
            break;
        };
        *shown.get_mut(&name).expect("a list") -= 1;
    }
    let text = more(answer, &shown, full, max_bytes);
    let mut out = build(answer, &shown, Some(&text));
    if size(&out) > max_bytes {
        out = clip_strings(&out, 100);
    }
    if size(&out) > max_bytes {
        if let Value::Object(map) = &out {
            let kept: Map<String, Value> = map
                .iter()
                .filter(|(k, _)| {
                    matches!(
                        k.as_str(),
                        "answer" | "counts" | "unknown" | "next" | "more"
                    ) || k.ends_with("_shown")
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            out = clip_strings(&Value::Object(kept), 60);
        }
    }
    out
}

/// A bound asked for by a caller, kept between [`MIN_BYTES`] and [`MAX_BYTES`].
pub fn bytes_wanted(asked: Option<usize>) -> usize {
    asked.unwrap_or(DEFAULT_BYTES).clamp(MIN_BYTES, MAX_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_long_answer_is_cut_and_says_how_to_get_the_rest() {
        let mut answer = Answer::new("many readers");
        let items: Vec<Value> = (0..200)
            .map(|i| json!({"principal": format!("user{i}@x.example"), "jobs": i}))
            .collect();
        answer.add_list("readers", items, None, 0, true);
        answer.unknown("job history", "not ingested");
        answer.next("ask again");
        let out = render(&answer, DEFAULT_BYTES);
        assert!(size(&out) <= DEFAULT_BYTES);
        assert!(out["readers_shown"].as_str().unwrap().ends_with("of 200"));
        assert!(out["more"].as_str().unwrap().contains("offset="));
        assert_eq!(out["unknown"].as_array().unwrap().len(), 1);
        let whole = answer.full();
        assert_eq!(whole["readers"].as_array().unwrap().len(), 200);
        assert!(whole.get("readers_shown").is_none());
    }
}
