//! Bounded answers, shared by the command line and the agent-facing server.
//!
//! An agent pays for every byte it reads, so an answer is small by construction. A tool or question
//! builds an [`Answer`]: a one-sentence summary, a few core fields, counts, lists, the things it
//! could not determine (each with a reason) and the next step. [`render_j`] turns it into one
//! insertion-ordered [`J`] object (and [`render`] returns the equivalent `serde_json::Value`) that
//! fits `max_bytes` (about 2 KB by default): when it does not fit, the longest lists are cut and
//! the answer says how many items it showed (`columns_shown: "1-6 of 7"`), and `more` names the
//! argument that asks for the rest (`offset=6`, or `max_bytes=2129`). `unknown` and `next` are cut
//! last and always keep one entry.

use indexmap::IndexMap;
use serde_json::Value;

use crate::json::J;

pub const DEFAULT_BYTES: usize = 2000;
pub const MIN_BYTES: usize = 1000;
pub const MAX_BYTES: usize = 20000;
pub const MAX_CLIP: usize = 160;
/// Most `references` (action key and file) one answer cites.
pub const MAX_REFERENCES: usize = 10;

/// Which lists may lose an item in one round of cutting.
type Tier = dyn Fn(&Listing, usize) -> bool;

/// `item -> (shown, all)`: how many underlying things one item holds.
pub type Unit = Box<dyn Fn(&J) -> (usize, usize) + Send + Sync>;

/// A question the tool cannot answer as asked. The answer says why and what to do instead.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub message: String,
    pub next: Vec<String>,
    pub extra: IndexMap<String, J>,
}

impl ToolError {
    pub fn new(message: impl Into<String>) -> Self {
        ToolError {
            message: message.into(),
            next: Vec::new(),
            extra: IndexMap::new(),
        }
    }

    pub fn with_next(mut self, step: impl Into<String>) -> Self {
        self.next.push(step.into());
        self
    }

    pub fn with(mut self, key: &str, value: impl Into<J>) -> Self {
        self.extra.insert(key.to_string(), value.into());
        self
    }

    /// The error answer: `{"error": ..., extra..., "next": [...]}`, strings clipped.
    pub fn body(&self) -> J {
        let mut out = J::map().with("error", self.message.as_str());
        for (k, v) in &self.extra {
            out.insert(k, v.clone());
        }
        if !self.next.is_empty() {
            out.insert("next", self.next.clone());
        }
        clip_strings(&out, 300)
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

/// A list inside an answer: `items` is the page shown from `offset`, `total` counts all of them.
pub struct Listing {
    pub items: Vec<J>,
    pub total: usize,
    pub offset: usize,
    /// The list that `offset` pages.
    pub primary: bool,
    /// The fewest items kept when the answer must shrink.
    pub keep: usize,
    pub unit: Option<Unit>,
    pub unit_name: String,
    /// Extra detail the answer is complete without: cut before every other list, and when cut to
    /// nothing left out with no `_shown` note.
    pub optional: bool,
    /// Detail that gives way to the other lists, but always with its `_shown` note.
    pub cut_first: bool,
    /// What the verdict rests on (a premise): cut only after every other list, never without an
    /// `incomplete` line in the answer saying so, which survives every later cut. Holds the words
    /// of that line.
    pub must_show: Option<String>,
}

impl Listing {
    pub fn new<T: Into<J>>(items: Vec<T>) -> Self {
        let items: Vec<J> = items.into_iter().map(Into::into).collect();
        Listing {
            total: items.len(),
            items,
            offset: 0,
            primary: false,
            keep: 0,
            unit: None,
            unit_name: "items".into(),
            optional: false,
            cut_first: false,
            must_show: None,
        }
    }

    /// A page of `all`: the items from `offset`, at most `page` of them.
    pub fn page<T: Into<J> + Clone>(all: &[T], offset: usize, page: usize) -> Self {
        let items: Vec<J> = all
            .iter()
            .skip(offset)
            .take(page)
            .cloned()
            .map(Into::into)
            .collect();
        let mut listing = Listing::new(items);
        listing.total = all.len();
        listing.offset = offset.min(all.len());
        listing
    }

    pub fn total(mut self, total: usize) -> Self {
        self.total = total;
        self
    }

    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = offset;
        self
    }

    pub fn primary(mut self) -> Self {
        self.primary = true;
        self
    }

    pub fn keep(mut self, keep: usize) -> Self {
        self.keep = keep;
        self
    }

    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }

    pub fn cut_first(mut self) -> Self {
        self.cut_first = true;
        self
    }

    /// Mark the list as premises of the verdict: `what` finishes the sentence "the answer shows
    /// only part of ..." (for example "the premises of the proof"). Such a list is never cut
    /// silently and not before every other list has been cut; when it is cut or a line of it is
    /// shortened, the answer carries an `incomplete` field and `more` names `max_bytes`.
    pub fn must_show(mut self, what: &str) -> Self {
        self.must_show = Some(what.to_string());
        self.keep = self.items.len();
        self
    }

    pub fn unit(mut self, unit: Unit, name: &str) -> Self {
        self.unit = Some(unit);
        self.unit_name = name.to_string();
        self
    }
}

impl std::fmt::Debug for Listing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Listing")
            .field("items", &self.items)
            .field("total", &self.total)
            .field("offset", &self.offset)
            .field("primary", &self.primary)
            .field("keep", &self.keep)
            .field("unit", &self.unit.as_ref().map(|_| "<fn>"))
            .field("unit_name", &self.unit_name)
            .field("optional", &self.optional)
            .field("cut_first", &self.cut_first)
            .field("must_show", &self.must_show)
            .finish()
    }
}

/// What a tool or question returns; [`render_j`] / [`render`] bound it.
#[derive(Debug, Default)]
pub struct Answer {
    pub summary: String,
    pub fields: IndexMap<String, J>,
    pub counts: IndexMap<String, J>,
    pub lists: IndexMap<String, Listing>,
}

impl Answer {
    pub fn new(summary: impl Into<String>) -> Self {
        Answer {
            summary: summary.into(),
            ..Answer::default()
        }
    }

    pub fn field(&mut self, key: &str, value: impl Into<J>) {
        self.fields.insert(key.to_string(), value.into());
    }

    pub fn count(&mut self, key: &str, value: impl Into<J>) {
        self.counts.insert(key.to_string(), value.into());
    }

    /// Add a list (left out when it has no items and no total).
    pub fn list(&mut self, name: &str, listing: Listing) {
        if !listing.items.is_empty() || listing.total > 0 {
            self.lists.insert(name.to_string(), listing);
        }
    }

    /// Add a list of `serde_json::Value` items (left out when it has no items and no total).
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
        let converted: Vec<J> = items
            .into_iter()
            .map(|item| match (name, &item) {
                // what, then reason: the order every answer uses
                ("unknown", Value::Object(map)) => crate::obj! {
                    "what" => J::from(map.get("what").unwrap_or(&Value::Null)),
                    "reason" => J::from(map.get("reason").unwrap_or(&Value::Null)),
                },
                _ => J::from(item),
            })
            .collect();
        let mut listing = Listing::new(converted).total(total).offset(offset);
        if primary {
            listing = listing.primary();
        }
        self.lists.insert(name.to_string(), listing);
    }

    /// Something the tool could not determine. It stays in the answer, with its reason.
    pub fn unknown(&mut self, what: impl Into<String>, reason: impl Into<String>) {
        let entry = crate::obj! {"what" => what.into(), "reason" => reason.into()};
        self.push_kept("unknown", entry);
    }

    /// Cite a place to open: the action (model) key and its project-relative file, written with
    /// `/`. Kept in the answer (one entry survives every cut); a key is cited once and at most
    /// [`MAX_REFERENCES`] are carried.
    pub fn reference(&mut self, action: &str, path: Option<String>) {
        let listing = self
            .lists
            .entry("references".to_string())
            .or_insert_with(|| Listing::new(Vec::<J>::new()).keep(1));
        let cited = listing
            .items
            .iter()
            .any(|i| i.get("action").and_then(J::as_str) == Some(action));
        if cited || listing.items.len() >= MAX_REFERENCES {
            return;
        }
        let mut item = J::map().with("action", action);
        if let Some(path) = path {
            item.insert("path", path);
        }
        listing.items.push(item);
        listing.total = listing.items.len();
    }

    pub fn next(&mut self, step: impl Into<String>) {
        self.push_kept("next", J::Str(step.into()));
    }

    fn push_kept(&mut self, name: &str, item: J) {
        let listing = self
            .lists
            .entry(name.to_string())
            .or_insert_with(|| Listing::new(Vec::<J>::new()).keep(1));
        listing.items.push(item);
        listing.total = listing.items.len();
    }

    pub fn has_unknown(&self) -> bool {
        self.lists.contains_key("unknown")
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
                            i.get("what").and_then(J::as_str).unwrap_or("").to_string(),
                            i.get("reason")
                                .and_then(J::as_str)
                                .unwrap_or("")
                                .to_string(),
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

/// Collapse whitespace and cut `text` to `limit` characters (with `...`).
pub fn clip(text: &str, limit: usize) -> String {
    kumosql_core::clip_ellipsis(text, limit)
}

/// Every string inside `value`, clipped.
pub fn clip_strings(value: &J, limit: usize) -> J {
    match value {
        J::Str(s) => J::Str(clip(s, limit)),
        J::List(items) => J::List(items.iter().map(|i| clip_strings(i, limit)).collect()),
        J::Map(map) => J::Map(
            map.iter()
                .map(|(k, v)| (k.clone(), clip_strings(v, limit)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn list_size(items: &[J]) -> usize {
    J::List(items.to_vec()).size()
}

fn put(out: &mut J, name: &str, listing: &Listing, count: usize) {
    if (listing.items.is_empty() && listing.total == 0) || (listing.optional && count == 0) {
        return;
    }
    if count > 0 {
        out.insert(name, J::List(listing.items[..count].to_vec()));
    }
    let complete = count == listing.items.len()
        && listing.total == listing.offset + listing.items.len()
        && listing.offset == 0;
    if !complete {
        let mut text = if count > 0 {
            format!(
                "{}-{} of {}",
                listing.offset + 1,
                listing.offset + count,
                listing.total
            )
        } else {
            format!("0 of {}", listing.total)
        };
        if let Some(unit) = &listing.unit {
            if count < listing.items.len() {
                let seen: usize = listing.items[..count].iter().map(|i| unit(i).0).sum();
                let every: usize = listing.items.iter().map(|i| unit(i).1).sum();
                text.push_str(&format!(" ({seen} of {every} {})", listing.unit_name));
            }
        }
        out.insert(&format!("{name}_shown"), text);
    }
}

/// How an answer goes on: the `more` sentence, whether anything was left out, and the cursor
/// that asks for the next part.
struct Tail {
    more: String,
    truncated: bool,
    cursor: Option<String>,
}

/// The cursor that raises the size bound to `bytes`, when that is more than `max_bytes`.
fn bytes_cursor(salt: &str, bytes: usize, max_bytes: usize) -> Option<String> {
    (bytes > max_bytes).then(|| cursor::encode(salt, 'b', bytes))
}

fn tail(
    answer: &Answer,
    shown: &IndexMap<String, usize>,
    full: usize,
    max_bytes: usize,
    salt: &str,
) -> Tail {
    let mut parts = Vec::new();
    let mut cursor = None;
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
            if count > 0 && cursor.is_none() {
                cursor = Some(cursor::encode(salt, 'o', listing.offset + count));
            }
        }
    }
    let cut = answer.lists.iter().any(|(name, listing)| {
        let count = shown[name];
        count < listing.items.len() && !(listing.optional && count == 0)
    });
    if cut {
        let bytes = MAX_BYTES.min((full + 100).max(max_bytes + 1));
        parts.push(format!("max_bytes={bytes} for everything on this page"));
        if cursor.is_none() {
            cursor = bytes_cursor(salt, bytes, max_bytes);
        }
    }
    if parts.is_empty() {
        return Tail {
            more: String::new(),
            truncated: false,
            cursor: None,
        };
    }
    let more = match &cursor {
        Some(token) => format!(
            "Ask again with cursor={token} (or {}).",
            parts.join(", or ")
        ),
        None => format!("Ask again with {}.", parts.join(", or ")),
    };
    Tail {
        more,
        truncated: true,
        cursor,
    }
}

/// The words of the `incomplete` field for a premise list that is not shown whole.
fn incomplete_line(name: &str, listing: &Listing, shown: usize) -> String {
    let what = listing
        .must_show
        .as_deref()
        .unwrap_or("what the verdict rests on");
    let all = listing.items.len();
    if shown >= all {
        format!("the answer shows only part of {what} ({name}: all {all} lines, some cut short)")
    } else {
        format!("the answer shows only part of {what} ({name}: {shown} of {all} lines)")
    }
}

fn build(answer: &Answer, shown: &IndexMap<String, usize>, tail: Option<&Tail>) -> J {
    let mut out = J::map().with("answer", answer.summary.as_str());
    for (k, v) in &answer.fields {
        out.insert(k, v.clone());
    }
    if !answer.counts.is_empty() {
        out.insert("counts", J::Map(answer.counts.clone()));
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
    let partial: Vec<String> = answer
        .lists
        .iter()
        .filter(|(name, l)| l.must_show.is_some() && shown[*name] < l.items.len())
        .map(|(name, l)| incomplete_line(name, l, shown[name]))
        .collect();
    if !partial.is_empty() {
        out.insert("incomplete", partial.join("; "));
    }
    if let Some(tail) = tail.filter(|t| t.truncated) {
        out.insert("truncated", true);
        if let Some(token) = &tail.cursor {
            out.insert("cursor", token.as_str());
        }
        out.insert("more", tail.more.as_str());
    }
    out
}

/// The answer as one insertion-ordered [`J`] object of at most about `max_bytes` bytes, saying
/// what it left out.
pub fn render_j(answer: &Answer, max_bytes: usize) -> J {
    render_j_for(answer, max_bytes, "")
}

/// [`render_j`] for the tool `salt`: the cursor of a cut answer only works for that tool.
pub fn render_j_for(answer: &Answer, max_bytes: usize, salt: &str) -> J {
    let mut shown: IndexMap<String, usize> = answer
        .lists
        .iter()
        .map(|(name, listing)| (name.clone(), listing.items.len()))
        .collect();
    let full = build(answer, &shown, None).size();
    let with_more = |shown: &IndexMap<String, usize>| {
        let tail = tail(answer, shown, full, max_bytes, salt);
        build(answer, shown, Some(&tail))
    };
    while with_more(&shown).size() > max_bytes {
        // cut the plain lists first; unknowns and next steps go only when nothing else is left to cut
        // the premises of a verdict (`must_show`) go last, down to one line and then to none, and the
        // answer then says so
        let tiers: [&Tier; 6] = [
            &|l: &Listing, n: usize| n > 0 && l.optional,
            &|l: &Listing, n: usize| n > 0 && l.cut_first && l.keep == 0,
            &|l: &Listing, n: usize| n > 0 && l.keep == 0,
            &|l: &Listing, n: usize| n > l.keep,
            &|l: &Listing, n: usize| n > 1 && l.must_show.is_some(),
            &|l: &Listing, n: usize| n > 0 && l.must_show.is_some(),
        ];
        let mut candidates: Vec<&String> = Vec::new();
        for tier in tiers {
            candidates = answer
                .lists
                .iter()
                .filter(|(name, listing)| tier(listing, shown[*name]))
                .map(|(name, _)| name)
                .collect();
            if !candidates.is_empty() {
                break;
            }
        }
        let Some(name) = candidates
            .into_iter()
            .max_by_key(|name| {
                (
                    list_size(&answer.lists[*name].items[..shown[*name]]),
                    (*name).clone(),
                )
            })
            .cloned()
        else {
            break;
        };
        if let Some(count) = shown.get_mut(&name) {
            *count -= 1;
        }
    }
    let mut out = with_more(&shown);
    if out.size() > max_bytes {
        out = clip_strings(&out, 100);
    }
    mark_shortened(answer, &mut out, full, max_bytes, salt);
    if out.size() > max_bytes {
        let kept: IndexMap<String, J> = match &out {
            J::Map(map) => map
                .iter()
                .filter(|(k, _)| {
                    matches!(
                        k.as_str(),
                        "answer"
                            | "counts"
                            | "unknown"
                            | "next"
                            | "more"
                            | "truncated"
                            | "cursor"
                            | "incomplete"
                    ) || k.ends_with("_shown")
                        || (k.as_str() == "assumptions"
                            && answer.lists.get("assumptions").is_some_and(|l| l.keep > 0))
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            _ => IndexMap::new(),
        };
        out = clip_strings(&J::Map(kept), 60);
        mark_shortened(answer, &mut out, full, max_bytes, salt);
    }
    out
}

/// The answer as one `serde_json::Value` object of at most about `max_bytes` bytes, saying what
/// it left out.
pub fn render(answer: &Answer, max_bytes: usize) -> Value {
    render_j(answer, max_bytes).to_value()
}

/// A premise list (`must_show`) that the answer does not carry whole, because of a cut or because
/// a line of it was shortened, is named in `incomplete`, and `more` says which `max_bytes` shows
/// it whole. Runs after every step that can lose text, so nothing is lost without a word.
fn mark_shortened(answer: &Answer, out: &mut J, full: usize, max_bytes: usize, salt: &str) {
    let mut lines: Vec<String> = Vec::new();
    for (name, listing) in &answer.lists {
        if listing.must_show.is_none() || listing.items.is_empty() {
            continue;
        }
        let carried = out.get(name).and_then(J::as_list);
        if carried != Some(listing.items.as_slice()) {
            lines.push(incomplete_line(
                name,
                listing,
                carried.map_or(0, |c| c.len()),
            ));
        }
    }
    if lines.is_empty() {
        return;
    }
    out.insert("incomplete", lines.join("; "));
    let bytes = MAX_BYTES.min((full + 100).max(max_bytes + 1));
    out.insert("truncated", true);
    if out.get("cursor").is_none() {
        if let Some(token) = bytes_cursor(salt, bytes, max_bytes) {
            out.insert("cursor", token);
        }
    }
    let ask = format!("Ask again with max_bytes={bytes} for everything on this page.");
    let has = out
        .get("more")
        .and_then(J::as_str)
        .is_some_and(|m| m.contains("max_bytes="));
    if !has {
        let text = match out.get("more").and_then(J::as_str) {
            Some(m) if !m.is_empty() => format!("{m} {ask}"),
            _ => ask,
        };
        out.insert("more", text);
    }
}

/// The answer within the hard bound `max_bytes`, whatever the tool built.
pub fn hard_cap(body: J, max_bytes: usize) -> J {
    if body.size() <= max_bytes {
        return body;
    }
    let J::Map(map) = &body else {
        return body;
    };
    let kept: IndexMap<String, J> = map
        .iter()
        .filter(|(k, _)| {
            matches!(
                k.as_str(),
                "answer" | "error" | "truncated" | "cursor" | "more" | "next"
            )
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut out = clip_strings(&J::Map(kept), 120);
    if out.size() > max_bytes {
        out = clip_strings(&out, 40);
    }
    out.insert("truncated", true);
    out
}

/// Opaque, deterministic cursors: `c1.<kind><hex>.<check>`. `o` is the offset of the next item of
/// the main list, `b` a larger `max_bytes`. The check ties a cursor to the tool that issued it.
pub mod cursor {
    fn check(salt: &str, payload: &str) -> u32 {
        let mut hash: u32 = 0x811c_9dc5;
        for byte in salt.bytes().chain(*b"|").chain(payload.bytes()) {
            hash ^= u32::from(byte);
            hash = hash.wrapping_mul(0x0100_0193);
        }
        hash
    }

    pub fn encode(salt: &str, kind: char, value: usize) -> String {
        let payload = format!("{kind}{value:x}");
        format!("c1.{payload}.{:08x}", check(salt, &payload))
    }

    /// `(kind, value)` of a cursor issued by tool `salt`, or `None` when it is not one.
    pub fn decode(salt: &str, token: &str) -> Option<(char, usize)> {
        let rest = token.strip_prefix("c1.")?;
        let (payload, sum) = rest.rsplit_once('.')?;
        if format!("{:08x}", check(salt, payload)) != sum {
            return None;
        }
        let mut chars = payload.chars();
        let kind = chars.next().filter(|k| matches!(k, 'o' | 'b'))?;
        let value = usize::from_str_radix(chars.as_str(), 16).ok()?;
        Some((kind, value))
    }
}

/// A bound asked for by a caller, kept between [`MIN_BYTES`] and [`MAX_BYTES`].
pub fn bytes_wanted(asked: Option<usize>) -> usize {
    asked.unwrap_or(DEFAULT_BYTES).clamp(MIN_BYTES, MAX_BYTES)
}

/// `"s"` unless `n == 1`.
pub fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn long_answer(n: usize) -> Answer {
        let mut answer = Answer::new("summary");
        let items: Vec<String> = (0..n)
            .map(|i| format!("column_{i:03} = something long enough"))
            .collect();
        answer.list("columns", Listing::page(&items, 0, 200).primary());
        answer.unknown("grain", "unknown because");
        answer.next("describe_table table=x");
        answer
    }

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

    #[test]
    fn fits_the_bound_and_says_what_it_cut() {
        let answer = long_answer(150);
        let out = render_j(&answer, DEFAULT_BYTES);
        assert!(out.size() <= DEFAULT_BYTES, "{}", out.size());
        let shown = out.get("columns_shown").and_then(J::as_str).unwrap();
        assert!(
            shown.starts_with("1-") && shown.ends_with("of 150"),
            "{shown}"
        );
        let more = out.get("more").and_then(J::as_str).unwrap();
        assert!(
            more.contains("offset=") && more.contains("max_bytes="),
            "{more}"
        );
        assert!(out.get("unknown").is_some() && out.get("next").is_some());
    }

    #[test]
    fn a_small_answer_is_whole() {
        let answer = long_answer(3);
        let out = render_j(&answer, DEFAULT_BYTES);
        assert!(out.get("columns_shown").is_none());
        assert!(out.get("more").is_none());
        assert_eq!(out.dump().find("\"answer\""), Some(1));
    }

    #[test]
    fn offset_pages_say_where_they_start() {
        let items: Vec<String> = (0..10).map(|i| format!("t{i}")).collect();
        let mut answer = Answer::new("x");
        answer.list("tables", Listing::page(&items, 4, 3).primary());
        let out = render_j(&answer, DEFAULT_BYTES);
        assert_eq!(
            out.get("tables_shown").and_then(J::as_str),
            Some("5-7 of 10")
        );
        assert!(out
            .get("more")
            .and_then(J::as_str)
            .unwrap()
            .contains("offset=7"));
    }

    #[test]
    fn optional_lists_go_first_and_silently() {
        let mut answer = Answer::new("x");
        let facts: Vec<String> = (0..60)
            .map(|i| format!("never NULL: column_{i} (inferred)"))
            .collect();
        answer.list("facts", Listing::new(facts).optional());
        let findings: Vec<String> = (0..20)
            .map(|i| format!("finding {i} with some text"))
            .collect();
        answer.list("findings", Listing::new(findings).primary().keep(1));
        let out = render_j(&answer, 1000);
        assert!(out.size() <= 1000);
        // the optional list gives way first: every finding stays
        assert!(out.get("findings_shown").is_none(), "{}", out.dump());
        assert_eq!(
            out.get("findings").and_then(J::as_list).map(|l| l.len()),
            Some(20)
        );
        // cut to nothing, an optional list leaves no trace
        let mut small = Answer::new("x");
        small.list("facts", Listing::new(vec!["a".repeat(1200)]).optional());
        let out = render_j(&small, 1000);
        assert!(
            out.get("facts").is_none()
                && out.get("facts_shown").is_none()
                && out.get("more").is_none(),
            "{}",
            out.dump()
        );
    }

    #[test]
    fn reserved_assumption_survives_the_last_field_cut() {
        let mut answer = Answer::new("Equivalent under an assumption.");
        answer.field("refs_read_as", vec!["a long table name"; 100]);
        answer.list(
            "assumptions",
            Listing::new(vec!["same_tie_breaking"]).keep(1),
        );
        let out = render_j(&answer, MIN_BYTES);
        assert!(out.size() <= MIN_BYTES);
        assert_eq!(out.to_value()["assumptions"][0], "same_tie_breaking");
    }

    #[test]
    fn clip_collapses_and_cuts() {
        assert_eq!(clip("a   b\n c", 10), "a b c");
        assert_eq!(clip("abcdefghijkl", 8), "abcde...");
    }

    #[test]
    fn bytes_are_bounded_usize() {
        assert_eq!(bytes_wanted(None), 2000);
        assert_eq!(bytes_wanted(Some(5)), 1000);
        assert_eq!(bytes_wanted(Some(99_999)), 20000);
    }
}
