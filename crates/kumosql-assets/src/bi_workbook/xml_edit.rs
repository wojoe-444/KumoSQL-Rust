//! Edit an XML document in place: change a few attribute values or texts and leave every other
//! byte alone.
//!
//! A BI workbook can be 17,000 lines of XML. Parsing it and writing it back rewrites quoting,
//! entities, empty tags and whitespace across the whole file, so a review diff of a one-word change
//! becomes thousands of lines. This module instead scans the text once and records where every
//! start tag, attribute value and text sits. A patch is then a short list of [`Edit`] spans on the
//! original text.
//!
//! The scanner is deliberately small: elements, attributes, text, comments, CDATA, processing
//! instructions and a DOCTYPE without an internal subset. It decodes values the way an XML parser
//! does (the five predefined entities, character references, line-end and attribute whitespace
//! normalization), and [`scan`] checks the result against an independent XML parser
//! ([`XmlTree`], built with `roxmltree`) element by element, so a document this scanner misreads is
//! refused instead of being edited.
//!
//! Offsets are byte offsets into the document text; positions inside a decoded value are counted
//! in characters.

use std::collections::BTreeMap;

use super::tree::XmlTree;

/// The document cannot be edited in place safely; the message says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct XmlEditError(pub String);

fn err<T>(message: impl Into<String>) -> Result<T, XmlEditError> {
    Err(XmlEditError(message.into()))
}

/// Replace `text[start..end]` with `new` (`start == end` inserts).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub new: String,
}

impl Edit {
    pub fn new(start: usize, end: usize, new: impl Into<String>) -> Self {
        Edit {
            start,
            end,
            new: new.into(),
        }
    }
}

/// One attribute of a start tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    pub name: String,
    /// Decoded, as an XML parser reports it.
    pub value: String,
    /// First byte of the raw value, inside the quotes.
    pub start: usize,
    /// The closing quote.
    pub end: usize,
    pub quote: char,
    /// First byte of the attribute's name.
    pub name_start: usize,
}

/// Where one element sits in the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub tag: String,
    /// Position in document order (the same as in [`XmlTree`]).
    pub index: usize,
    /// The `<` of the start tag.
    pub start: usize,
    /// Just after the `>` of the start tag.
    pub tag_end: usize,
    /// Attributes in document order.
    pub attrs: Vec<Attr>,
    /// Just after the last attribute, where a new attribute is inserted.
    pub attrs_end: usize,
    pub self_closing: bool,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    /// Equal to `tag_end`.
    pub content_start: usize,
    /// The `<` of the end tag (equal to `tag_end` when self-closing).
    pub content_end: usize,
    /// Just after the whole element.
    pub end: usize,
    /// The content is text only: no child element, comment, CDATA or instruction.
    pub plain_text: bool,
    /// The tag with its namespace, `{uri}local`.
    pub expanded: String,
    pub expanded_attrs: BTreeMap<String, String>,
}

impl Node {
    pub fn attr(&self, name: &str) -> Option<&Attr> {
        self.attrs.iter().find(|a| a.name == name)
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.attr(name).is_some()
    }
}

const NAMED: &[(&str, char)] = &[
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
];

/// Read `&...;` at `raw[i..]` (which starts with `&`): the decoded character and the entity's length.
fn entity(raw: &str, i: usize) -> Option<(char, usize)> {
    let rest = &raw[i + 1..];
    let semi = rest.find(';')?;
    let name = &rest[..semi];
    let value = if let Some(hex) = name.strip_prefix("#x") {
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        char::from_u32(u32::from_str_radix(hex, 16).ok()?)?
    } else if let Some(dec) = name.strip_prefix('#') {
        if dec.is_empty() || !dec.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        char::from_u32(dec.parse::<u32>().ok()?)?
    } else {
        NAMED.iter().find(|(n, _)| *n == name)?.1
    };
    Some((value, semi + 2))
}

/// Decode `raw` and give, for every decoded character, the byte span of raw text it came from
/// (absolute offsets: `offset` is where `raw` starts in the document).
fn units(
    raw: &str,
    offset: usize,
    attribute: bool,
) -> Result<(String, Vec<(usize, usize)>), XmlEditError> {
    let mut out = String::with_capacity(raw.len());
    let mut spans = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < raw.len() {
        let ch = raw[i..].chars().next().expect("in bounds");
        if ch == '&' {
            match entity(raw, i) {
                Some((value, width)) => {
                    out.push(value);
                    spans.push((offset + i, offset + i + width));
                    i += width;
                    continue;
                }
                None => {
                    return err(format!(
                        "an entity at offset {} is not one of XML's predefined ones",
                        offset + i
                    ))
                }
            }
        }
        if ch == '\r' {
            // a line end is one "\n" to a parser, whether written \r\n or \r
            let width = if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            };
            out.push(if attribute { ' ' } else { '\n' });
            spans.push((offset + i, offset + i + width));
            i += width;
            continue;
        }
        let shown = if attribute && (ch == '\n' || ch == '\t') {
            ' '
        } else {
            ch
        };
        out.push(shown);
        spans.push((offset + i, offset + i + ch.len_utf8()));
        i += ch.len_utf8();
    }
    Ok((out, spans))
}

/// `units(...).0` without the spans; most values hold no entity or line end and come back as they are.
fn decode(raw: &str, attribute: bool) -> Result<String, XmlEditError> {
    let special = if attribute {
        raw.contains(['&', '\r', '\n', '\t'])
    } else {
        raw.contains(['&', '\r'])
    };
    if !special {
        return Ok(raw.to_string());
    }
    Ok(units(raw, 0, attribute)?.0)
}

/// The text of an XML document with the location of every element, plus the independent parser's
/// tree of the same text.
#[derive(Debug, Clone)]
pub struct Document {
    pub text: String,
    pub nodes: Vec<Node>,
    pub tree: XmlTree,
}

impl Document {
    pub fn node(&self, element: usize) -> &Node {
        &self.nodes[element]
    }

    fn value_spans(&self, node: &Node, key: &str) -> Result<Vec<(usize, usize)>, XmlEditError> {
        if key == "#text" {
            Ok(units(
                &self.text[node.content_start..node.content_end],
                node.content_start,
                false,
            )?
            .1)
        } else {
            let attr = node
                .attr(key)
                .ok_or_else(|| XmlEditError(format!("<{}> has no attribute {key:?}", node.tag)))?;
            Ok(units(&self.text[attr.start..attr.end], attr.start, true)?.1)
        }
    }

    /// The decoded value of attribute `key` (as written in the document) or of the text (`#text`).
    pub fn decoded(&self, element: usize, key: &str) -> Result<String, XmlEditError> {
        let node = self.node(element);
        if key == "#text" {
            return decode(&self.text[node.content_start..node.content_end], false);
        }
        node.attr(key)
            .map(|a| a.value.clone())
            .ok_or_else(|| XmlEditError(format!("<{}> has no attribute {key:?}", node.tag)))
    }

    /// Edits that replace decoded `value[start..end]` (character positions) with `new` for each
    /// replacement, keeping all other raw bytes.
    ///
    /// `key` is an attribute name as written in the document (`caption`, `user:ui-domain`) or
    /// `#text` for the text of an element whose content is text only.
    pub fn replace_in_value(
        &self,
        element: usize,
        key: &str,
        replacements: &[(usize, usize, String)],
    ) -> Result<Vec<Edit>, XmlEditError> {
        let node = self.node(element);
        let (quote, limit_end) = if key == "#text" {
            if !node.plain_text {
                return err(format!(
                    "<{}> holds more than text; its text cannot be edited in place",
                    node.tag
                ));
            }
            if node.self_closing {
                return err(format!(
                    "<{}/> is empty; adding text to it is not supported",
                    node.tag
                ));
            }
            (None, node.content_end)
        } else {
            let attr = node
                .attr(key)
                .ok_or_else(|| XmlEditError(format!("<{}> has no attribute {key:?}", node.tag)))?;
            (Some(attr.quote), attr.end)
        };
        let spans = self.value_spans(node, key)?;
        let mut ordered: Vec<&(usize, usize, String)> = replacements.iter().collect();
        ordered.sort();
        let mut edits = Vec::new();
        for (start, end, new) in ordered {
            let (start, end) = (*start, *end);
            if !(start <= end && end <= spans.len()) {
                return err(format!(
                    "replacement {start}:{end} is outside the value of {key:?}"
                ));
            }
            let raw_start = if start < spans.len() {
                spans[start].0
            } else {
                limit_end
            };
            let raw_end = if end > start {
                spans[end - 1].1
            } else {
                raw_start
            };
            let text = match quote {
                None => escape_text(new),
                Some(q) => escape_attr(new, q),
            };
            edits.push(Edit::new(raw_start, raw_end, text));
        }
        Ok(edits)
    }

    /// Edits that make the decoded value `value`, touching only the characters that differ.
    ///
    /// The characters both values share keep their raw form (an entity, a CRLF line end), so a
    /// value changed in two places is two edits, not one that rewrites everything between them.
    pub fn set_value(
        &self,
        element: usize,
        key: &str,
        value: &str,
    ) -> Result<Vec<Edit>, XmlEditError> {
        let old = if key == "#text" {
            self.tree.text(element).unwrap_or("").to_string()
        } else {
            self.decoded(element, key)?
        };
        if old == value {
            return Ok(Vec::new());
        }
        let old: Vec<char> = old.chars().collect();
        let new: Vec<char> = value.chars().collect();
        let mut prefix = 0;
        while prefix < old.len().min(new.len()) && old[prefix] == new[prefix] {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < old.len().min(new.len()) - prefix
            && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let old_mid = &old[prefix..old.len() - suffix];
        let new_mid = &new[prefix..new.len() - suffix];
        let mut replacements = Vec::new();
        for op in similar::capture_diff_slices(similar::Algorithm::Myers, old_mid, new_mid) {
            let (_, old_range, new_range) = op.as_tag_tuple();
            if matches!(op.tag(), similar::DiffTag::Equal) {
                continue;
            }
            replacements.push((
                prefix + old_range.start,
                prefix + old_range.end,
                new_mid[new_range].iter().collect::<String>(),
            ));
        }
        // adjacent delete + insert at one place are one replacement
        replacements.sort();
        let mut merged: Vec<(usize, usize, String)> = Vec::new();
        for (start, end, text) in replacements {
            if let Some(last) = merged.last_mut() {
                if last.1 == start {
                    last.1 = end;
                    last.2.push_str(&text);
                    continue;
                }
            }
            merged.push((start, end, text));
        }
        self.replace_in_value(element, key, &merged)
    }

    /// An edit that adds `key='value'` to the start tag: before attribute `before` when given, else
    /// after the last one. Tableau writes attributes in alphabetical order; keeping that order
    /// keeps the file as Tableau would save it.
    pub fn insert_attr(
        &self,
        element: usize,
        key: &str,
        value: &str,
        before: Option<&str>,
    ) -> Result<Vec<Edit>, XmlEditError> {
        let node = self.node(element);
        if node.has_attr(key) {
            return err(format!("<{}> already has attribute {key:?}", node.tag));
        }
        let quote = node.attrs.first().map(|a| a.quote).unwrap_or('\'');
        let text = format!("{key}={quote}{}{quote}", escape_attr(value, quote));
        if let Some(head) = before.and_then(|b| node.attr(b)).map(|a| a.name_start) {
            return Ok(vec![Edit::new(head, head, format!("{text} "))]);
        }
        Ok(vec![Edit::new(
            node.attrs_end,
            node.attrs_end,
            format!(" {text}"),
        )])
    }
}

pub fn escape_attr(value: &str, quote: char) -> String {
    let mut out = value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    if quote == '\'' {
        out = out.replace('\'', "&apos;");
    }
    out.replace('\r', "&#13;")
        .replace('\n', "&#10;")
        .replace('\t', "&#9;")
}

pub fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\r', "&#13;")
}

/// Apply non-overlapping edits; two edits at the same place or overlapping spans are refused.
pub fn apply_edits(text: &str, edits: &[Edit]) -> Result<String, XmlEditError> {
    let mut ordered: Vec<&Edit> = edits.iter().collect();
    ordered.sort_by_key(|e| (e.start, e.end));
    for pair in ordered.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        if after.start < before.end
            || (after.start == before.start
                && before.start == before.end
                && before.end == after.end)
        {
            return err(format!("edits overlap at offset {}", after.start));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for edit in ordered {
        if edit.start > text.len()
            || edit.end > text.len()
            || !text.is_char_boundary(edit.start)
            || !text.is_char_boundary(edit.end)
        {
            return err(format!(
                "edit {}:{} is outside the text",
                edit.start, edit.end
            ));
        }
        out.push_str(&text[cursor..edit.start]);
        out.push_str(&edit.new);
        cursor = edit.end;
    }
    out.push_str(&text[cursor..]);
    Ok(out)
}

fn expand(
    name: &str,
    namespaces: &BTreeMap<String, String>,
    attribute: bool,
) -> Result<String, XmlEditError> {
    if !name.contains(':') && (attribute || !namespaces.contains_key("")) {
        return Ok(name.to_string());
    }
    if let Some((prefix, local)) = name.split_once(':') {
        if prefix == "xml" {
            return Ok(format!("{{http://www.w3.org/XML/1998/namespace}}{local}"));
        }
        return match namespaces.get(prefix) {
            Some(uri) => Ok(format!("{{{uri}}}{local}")),
            None => err(format!("prefix {prefix:?} is not declared")),
        };
    }
    match namespaces.get("") {
        Some(uri) if !attribute && !uri.is_empty() => Ok(format!("{{{uri}}}{name}")),
        _ => Ok(name.to_string()),
    }
}

fn is_name_char(c: char) -> bool {
    !(c.is_whitespace() || matches!(c, '/' | '>' | '=' | '<' | '"' | '\''))
}

/// The length in bytes of the name at the start of `s` (0 when there is none).
fn name_len(s: &str) -> usize {
    s.char_indices()
        .find(|(_, c)| !is_name_char(*c))
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

fn whitespace_len(s: &str) -> usize {
    s.char_indices()
        .find(|(_, c)| !c.is_whitespace())
        .map(|(i, _)| i)
        .unwrap_or(s.len())
}

struct RawAttr {
    name: String,
    name_start: usize,
    value_start: usize,
    value_end: usize,
    quote: char,
    end: usize,
}

/// `\s+NAME\s*=\s*('...'|"...")` at `pos`, or `None`.
fn read_attr(text: &str, pos: usize) -> Option<RawAttr> {
    let rest = &text[pos..];
    let ws = whitespace_len(rest);
    if ws == 0 {
        return None;
    }
    let name_start = pos + ws;
    let len = name_len(&text[name_start..]);
    if len == 0 {
        return None;
    }
    let mut at = name_start + len;
    at += whitespace_len(&text[at..]);
    if !text[at..].starts_with('=') {
        return None;
    }
    at += 1;
    at += whitespace_len(&text[at..]);
    let quote = text[at..].chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let value_start = at + 1;
    let close = text[value_start..].find([quote, '<'])?;
    if !text[value_start + close..].starts_with(quote) {
        return None;
    }
    let value_end = value_start + close;
    Some(RawAttr {
        name: text[name_start..name_start + len].to_string(),
        name_start,
        value_start,
        value_end,
        quote,
        end: value_end + 1,
    })
}

/// Locate every element of `text` and check the reading against an independent XML parser.
///
/// Refused with [`XmlEditError`] when the text is not XML this module can edit in place, or when its
/// reading of any element, attribute or text differs from the parser's.
pub fn scan(text: &str) -> Result<Document, XmlEditError> {
    let tree =
        XmlTree::parse(text).map_err(|e| XmlEditError(format!("not well-formed XML: {e}")))?;
    let mut nodes: Vec<Node> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut scopes: Vec<BTreeMap<String, String>> = vec![BTreeMap::new()];
    let mut i = 0;
    let n = text.len();
    while i < n {
        let Some(found) = text[i..].find('<') else {
            break;
        };
        let lt = i + found;
        let rest = &text[lt..];
        if rest.starts_with("<!--") {
            let Some(close) = text[lt + 4..].find("-->") else {
                return err("a comment never closes");
            };
            if let Some(&top) = stack.last() {
                nodes[top].plain_text = false;
            }
            i = lt + 4 + close + 3;
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            let Some(close) = text[lt..].find("]]>") else {
                return err("a CDATA section never closes");
            };
            if let Some(&top) = stack.last() {
                nodes[top].plain_text = false;
            }
            i = lt + close + 3;
            continue;
        }
        if rest.starts_with("<?") {
            let Some(close) = text[lt..].find("?>") else {
                return err("a processing instruction never closes");
            };
            if let Some(&top) = stack.last() {
                nodes[top].plain_text = false;
            }
            i = lt + close + 2;
            continue;
        }
        if rest.starts_with("<!") {
            match text[lt..].find('>') {
                Some(close) if !text[lt..lt + close].contains('[') => {
                    i = lt + close + 1;
                    continue;
                }
                _ => return err("a DOCTYPE with an internal subset is not supported"),
            }
        }
        if let Some(after) = rest.strip_prefix("</") {
            let len = name_len(after);
            let name = &after[..len];
            let mut at = lt + 2 + len;
            at += whitespace_len(&text[at..]);
            let matches = len > 0
                && text[at..].starts_with('>')
                && stack.last().is_some_and(|&top| nodes[top].tag == name);
            if !matches {
                return err(format!("unexpected end tag at offset {lt}"));
            }
            let top = stack.pop().expect("checked");
            scopes.pop();
            nodes[top].content_end = lt;
            nodes[top].end = at + 1;
            i = at + 1;
            continue;
        }
        let len = name_len(&text[lt + 1..]);
        if len == 0 {
            return err(format!("cannot read the tag at offset {lt}"));
        }
        let tag = text[lt + 1..lt + 1 + len].to_string();
        let mut pos = lt + 1 + len;
        let mut attrs: Vec<Attr> = Vec::new();
        while let Some(raw) = read_attr(text, pos) {
            let value = decode(&text[raw.value_start..raw.value_end], true)?;
            if attrs.iter().any(|a| a.name == raw.name) {
                return err(format!("attribute {:?} repeats at offset {lt}", raw.name));
            }
            attrs.push(Attr {
                name: raw.name,
                value,
                start: raw.value_start,
                end: raw.value_end,
                quote: raw.quote,
                name_start: raw.name_start,
            });
            pos = raw.end;
        }
        let mut close = pos + whitespace_len(&text[pos..]);
        let self_closing = text[close..].starts_with('/');
        if self_closing {
            close += 1;
        }
        if !text[close..].starts_with('>') {
            return err(format!("cannot read the start tag at offset {lt}"));
        }
        let tag_end = close + 1;
        let mut namespaces = scopes.last().cloned().unwrap_or_default();
        for attr in &attrs {
            if attr.name == "xmlns" {
                namespaces.insert(String::new(), attr.value.clone());
            } else if let Some(prefix) = attr.name.strip_prefix("xmlns:") {
                namespaces.insert(prefix.to_string(), attr.value.clone());
            }
        }
        let parent = stack.last().copied();
        let index = nodes.len();
        let expanded = expand(&tag, &namespaces, false)?;
        let mut expanded_attrs = BTreeMap::new();
        for attr in &attrs {
            if attr.name == "xmlns" || attr.name.starts_with("xmlns:") {
                continue;
            }
            expanded_attrs.insert(expand(&attr.name, &namespaces, true)?, attr.value.clone());
        }
        if let Some(p) = parent {
            nodes[p].children.push(index);
            nodes[p].plain_text = false;
        }
        nodes.push(Node {
            tag,
            index,
            start: lt,
            tag_end,
            attrs,
            attrs_end: pos,
            self_closing,
            parent,
            children: Vec::new(),
            content_start: tag_end,
            content_end: tag_end,
            end: tag_end,
            plain_text: true,
            expanded,
            expanded_attrs,
        });
        if !self_closing {
            stack.push(index);
            scopes.push(namespaces);
        }
        i = tag_end;
    }
    if !stack.is_empty() {
        return err("an element never closes");
    }
    if tree.len() != nodes.len() {
        return err(format!(
            "found {} elements where the XML parser found {}",
            nodes.len(),
            tree.len()
        ));
    }
    for (node, element) in nodes.iter().zip(&tree.elements) {
        let attrs: BTreeMap<String, String> = element.attrs.iter().cloned().collect();
        if node.expanded != element.tag || node.expanded_attrs != attrs {
            return err(format!(
                "element {} <{}> reads differently than the XML parser reads it",
                node.index, node.tag
            ));
        }
        if node.plain_text && !node.self_closing {
            let decoded = decode(&text[node.content_start..node.content_end], false)?;
            if decoded != element.text.as_deref().unwrap_or("") {
                return err(format!(
                    "the text of element {} <{}> reads differently than the XML parser reads it",
                    node.index, node.tag
                ));
            }
        }
    }
    Ok(Document {
        text: text.to_string(),
        nodes,
        tree,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_entities_and_line_ends_with_spans() {
        let (value, spans) = units("a&amp;b\r\nc", 10, false).unwrap();
        assert_eq!(value, "a&b\nc");
        assert_eq!(spans[1], (11, 16));
        assert_eq!(spans[3], (17, 19));
        let (value, _) = units("x&#10;y\tz", 0, true).unwrap();
        assert_eq!(value, "x\ny z");
        assert!(units("&nbsp;", 0, false).is_err());
    }

    #[test]
    fn overlapping_edits_are_refused() {
        assert!(apply_edits("abcdef", &[Edit::new(1, 3, "x"), Edit::new(2, 4, "y")]).is_err());
        assert!(apply_edits("abcdef", &[Edit::new(2, 2, "x"), Edit::new(2, 2, "y")]).is_err());
        assert_eq!(
            apply_edits("abcdef", &[Edit::new(4, 6, "Z"), Edit::new(0, 1, "A")]).unwrap(),
            "AbcdZ"
        );
    }
}
