//! Reading the pinned GoogleSQL `execute_query --mode=analyze` output.
//!
//! The tool prints one block per statement: a resolved AST debug string (`QueryStmt`, ...), the
//! line `Table created` after a `CREATE TEMP TABLE`, or an `ERROR:` line. Blocks are read in
//! order. Each case is preceded by a marker query, so a block can be tied to its case even when
//! the analyzer recovers differently from a syntax error.

use std::collections::{BTreeMap, BTreeSet};

use crate::facts::{Call, Facts, RejectStage, Verdict};
use crate::types::normalize_type;

/// The literal a marker query selects; the case index follows it.
pub const MARKER_PREFIX: &str = "kumosql-case-marker:";

/// One node of a resolved AST debug string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub label: String,
    pub children: Vec<Node>,
}

impl Node {
    fn walk<'a>(&'a self, out: &mut Vec<&'a Node>) {
        out.push(self);
        for c in &self.children {
            c.walk(out);
        }
    }

    /// Every node of the subtree, in pre-order.
    pub fn descendants(&self) -> Vec<&Node> {
        let mut out = Vec::new();
        self.walk(&mut out);
        out
    }

    /// The child whose label starts with `key=` (a field of this node).
    pub fn field(&self, key: &str) -> Option<&Node> {
        let prefix = format!("{key}=");
        self.children.iter().find(|c| c.label.starts_with(&prefix))
    }

    /// The inline value of a field: `key=value` either as an attribute inside the node's
    /// parentheses or as a child line.
    pub fn attr(&self, key: &str) -> Option<String> {
        if let Some(inner) = paren_body(&self.label) {
            for part in split_top(inner, ',') {
                let part = part.trim();
                if let Some(v) = part.strip_prefix(&format!("{key}=")) {
                    return Some(v.to_string());
                }
            }
        }
        let prefix = format!("{key}=");
        self.children
            .iter()
            .find_map(|c| c.label.strip_prefix(&prefix).map(str::to_string))
            .filter(|v| !v.is_empty())
    }
}

/// One statement's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Tree(Node),
    TableCreated,
    Error {
        message: String,
        location: Option<(u32, u32)>,
    },
}

/// Split the tool's stdout into blocks.
pub fn parse_blocks(stdout: &str) -> Vec<Block> {
    parse_blocks_raw(stdout)
        .into_iter()
        .map(|(b, _)| b)
        .collect()
}

/// Split the tool's stdout into blocks, each with its raw text.
pub fn parse_blocks_raw(stdout: &str) -> Vec<(Block, String)> {
    let lines: Vec<&str> = stdout.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0;
    let raw = |from: usize, to: usize| -> String {
        lines[from..to].iter().map(|l| format!("{l}\n")).collect()
    };
    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }
        let start = i;
        if line.starts_with("ERROR: ") {
            // A message can span lines ("No matching signature ..." lists the signatures); the
            // location payload or `[at l:c]` ends it.
            let ends = |l: &str| l.contains("[type.googleapis.com/") || l.contains(" [at ");
            let mut end = i;
            while !ends(lines[end]) && end + 1 < lines.len() && lines[end + 1].starts_with("  ") {
                end += 1;
            }
            let text = lines[i..=end].join("\n");
            let rest = text.strip_prefix("ERROR: ").unwrap_or(&text).to_string();
            let (message, location) = read_error(&rest);
            i = end + 1;
            // A syntax error echoes the source line and a caret line.
            if rest.contains(" [at ") {
                let mut j = i;
                while j < lines.len() && j < i + 3 {
                    if lines[j].trim() == "^" {
                        i = j + 1;
                        break;
                    }
                    j += 1;
                }
            }
            blocks.push((Block::Error { message, location }, raw(start, i)));
            continue;
        }
        if line == "Table created" {
            i += 1;
            blocks.push((Block::TableCreated, raw(start, i)));
            continue;
        }
        // A tree: the root at column 0, then indented `+-` lines.
        i += 1;
        while i < lines.len() {
            let l = lines[i];
            if l.starts_with("+-") || l.starts_with("| ") || l.starts_with("  ") {
                i += 1;
            } else {
                break;
            }
        }
        blocks.push((Block::Tree(parse_tree(&lines[start..i])), raw(start, i)));
    }
    blocks
}

/// Build a tree from `+-` indented lines.
pub fn parse_tree(lines: &[&str]) -> Node {
    let mut root = Node {
        label: lines[0].trim_end().to_string(),
        children: Vec::new(),
    };
    // Stack of child-index paths from the root.
    let mut path: Vec<usize> = Vec::new();
    for raw in &lines[1..] {
        let Some(pos) = raw.find("+-") else {
            // A continuation line of a multi-line value: append it to the last node.
            if let Some(node) = node_at(&mut root, &path) {
                node.label.push('\n');
                node.label.push_str(raw.trim());
            }
            continue;
        };
        let depth = pos / 2 + 1;
        let label = raw[pos + 2..].trim_end().to_string();
        path.truncate(depth.saturating_sub(1));
        let parent = node_at(&mut root, &path).expect("tree path");
        parent.children.push(Node {
            label,
            children: Vec::new(),
        });
        path.push(parent.children.len() - 1);
    }
    root
}

fn node_at<'a>(root: &'a mut Node, path: &[usize]) -> Option<&'a mut Node> {
    let mut node = root;
    for &i in path {
        node = node.children.get_mut(i)?;
    }
    Some(node)
}

/// The message and, when present, the 1-based line and column of an error line.
pub fn read_error(rest: &str) -> (String, Option<(u32, u32)>) {
    let rest = rest.trim();
    if let Some(start) = rest.find(" [type.googleapis.com/googlesql.ErrorLocation='") {
        let payload_start = start + " [type.googleapis.com/googlesql.ErrorLocation='".len();
        let payload_end = rest.rfind("']").unwrap_or(rest.len());
        let bytes = c_unescape(&rest[payload_start..payload_end]);
        let location = error_location(&bytes);
        return (rest[..start].to_string(), location);
    }
    if let Some(start) = rest.rfind(" [at ") {
        let inner = rest[start + 5..].trim_end_matches(']');
        let mut parts = inner.split(':');
        let line = parts.next().and_then(|p| p.parse().ok());
        let col = parts.next().and_then(|p| p.parse().ok());
        return (rest[..start].to_string(), line.zip(col));
    }
    (rest.to_string(), None)
}

/// Undo the C escaping absl uses for the ErrorLocation payload.
pub fn c_unescape(text: &str) -> Vec<u8> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 >= b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let c = b[i + 1];
        i += 2;
        match c {
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'\\' | b'\'' | b'"' | b'?' => out.push(c),
            b'x' => {
                let mut v = 0u32;
                let mut n = 0;
                while n < 2 && i < b.len() && (b[i] as char).is_ascii_hexdigit() {
                    v = v * 16 + (b[i] as char).to_digit(16).unwrap();
                    i += 1;
                    n += 1;
                }
                out.push(v as u8);
            }
            b'0'..=b'7' => {
                let mut v = (c - b'0') as u32;
                let mut n = 1;
                while n < 3 && i < b.len() && (b'0'..=b'7').contains(&b[i]) {
                    v = v * 8 + (b[i] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
                out.push(v as u8);
            }
            other => out.push(other),
        }
    }
    out
}

/// Fields 1 (line) and 2 (column) of a serialized `googlesql.ErrorLocation`.
pub fn error_location(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut i = 0;
    let (mut line, mut col) = (None, None);
    while i < bytes.len() {
        let (key, n) = varint(&bytes[i..])?;
        i += n;
        let (field, wire) = (key >> 3, key & 7);
        match wire {
            0 => {
                let (v, n) = varint(&bytes[i..])?;
                i += n;
                match field {
                    1 => line = Some(v as u32),
                    2 => col = Some(v as u32),
                    _ => {}
                }
            }
            2 => {
                let (len, n) = varint(&bytes[i..])?;
                i += n + len as usize;
            }
            _ => return None,
        }
    }
    line.zip(col)
}

fn varint(b: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for (i, byte) in b.iter().enumerate().take(10) {
        v |= ((byte & 0x7f) as u64) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// The text inside the outermost parentheses of a label like `TableScan(a=1, b=[x, y])`.
fn paren_body(label: &str) -> Option<&str> {
    let open = label.find('(')?;
    let close = label.rfind(')')?;
    (close > open).then(|| &label[open + 1..close])
}

/// Split at `sep` outside (), [], <> and double quotes.
pub fn split_top(text: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quoted = false;
    let mut start = 0;
    let mut prev = '\0';
    for (i, ch) in text.char_indices() {
        match ch {
            '"' if prev != '\\' => quoted = !quoted,
            '(' | '[' | '<' if !quoted => depth += 1,
            ')' | ']' | '>' if !quoted && prev != '-' => depth -= 1,
            c if c == sep && depth == 0 && !quoted => {
                parts.push(&text[start..i]);
                start = i + ch.len_utf8();
            }
            _ => {}
        }
        prev = ch;
    }
    parts.push(&text[start..]);
    parts
}

/// A column of the resolved AST: `table.name#id`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ColumnItem {
    prefix: String,
    name: String,
    id: u32,
}

fn parse_column_item(text: &str) -> Option<ColumnItem> {
    let text = text.trim();
    let (head, id) = text.rsplit_once('#')?;
    let id = id.parse().ok()?;
    let (prefix, name) = head.rsplit_once('.').unwrap_or(("", head));
    Some(ColumnItem {
        prefix: prefix.to_string(),
        name: name.to_string(),
        id,
    })
}

/// `[t.a#1, u.b#2]` or `t.[a#1, b#2]`.
fn parse_column_list(text: &str) -> Vec<ColumnItem> {
    let text = text.trim();
    let (prefix, body) = match text.find('[') {
        Some(0) => ("", &text[1..text.len().saturating_sub(1)]),
        Some(p) => (&text[..p], &text[p + 1..text.len().saturating_sub(1)]),
        None => return Vec::new(),
    };
    split_top(body, ',')
        .into_iter()
        .filter(|s| !s.trim().is_empty())
        .filter_map(|s| parse_column_item(&format!("{prefix}{}", s.trim())))
        .collect()
}

/// The ids a column list or a single column text mentions.
fn column_ids(text: &str) -> Vec<u32> {
    let mut ids = Vec::new();
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'#' {
            let mut j = i + 1;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 {
                ids.push(text[i + 1..j].parse().unwrap());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    ids
}

/// The facts of one analyzed query statement.
pub fn facts_from_tree(root: &Node) -> Facts {
    let mut facts = Facts {
        verdict: Verdict::Accepted,
        ..Facts::default()
    };
    if root.label != "QueryStmt" {
        facts.verdict = Verdict::Rejected {
            stage: RejectStage::Analysis,
            message: format!("not a query statement: {}", root.label),
            location: None,
        };
        return facts;
    }
    let all = root.descendants();

    // Base columns of table scans.
    let mut base: BTreeMap<u32, String> = BTreeMap::new();
    let mut tables = BTreeSet::new();
    for node in &all {
        if node.label.starts_with("TableScan") {
            let table = node.attr("table").unwrap_or_default();
            tables.insert(table.to_lowercase());
            if let Some(list) = node.attr("column_list") {
                for c in parse_column_list(&list) {
                    base.insert(
                        c.id,
                        format!("{}.{}", table.to_lowercase(), c.name.to_lowercase()),
                    );
                }
            }
        }
    }

    // Dependencies of computed columns.
    let mut deps: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for node in &all {
        if let Some((lhs, rhs)) = node.label.split_once(" :=") {
            if let Some(item) = parse_column_item(lhs) {
                let mut refs = BTreeSet::new();
                expression_refs(node, rhs, &mut refs);
                deps.entry(item.id).or_default().extend(refs);
            }
        }
        if node.label.starts_with("ArrayScan") {
            let mut refs = BTreeSet::new();
            if let Some(exprs) = node.field("array_expr_list") {
                for e in &exprs.children {
                    expression_refs(e, &e.label, &mut refs);
                }
            }
            for key in [
                "element_column_list",
                "element_column",
                "array_offset_column",
            ] {
                if let Some(text) = node.attr(key) {
                    for id in column_ids(&text) {
                        deps.entry(id).or_default().extend(refs.iter().copied());
                    }
                }
                if let Some(f) = node.field(key) {
                    for c in &f.children {
                        for id in column_ids(&c.label) {
                            deps.entry(id).or_default().extend(refs.iter().copied());
                        }
                    }
                }
            }
        }
        if node.label.starts_with("SetOperationScan") {
            let outputs = node
                .attr("column_list")
                .map(|t| column_ids(&t))
                .unwrap_or_default();
            if let Some(items) = node.field("input_item_list") {
                for item in &items.children {
                    let inputs = item
                        .attr("output_column_list")
                        .map(|t| column_ids(&t))
                        .unwrap_or_default();
                    for (o, i) in outputs.iter().zip(inputs) {
                        deps.entry(*o).or_default().insert(i);
                    }
                }
            }
        }
        if node.label.starts_with("WithRefScan") {
            let name = node.attr("with_query_name").unwrap_or_default();
            let outputs = node
                .attr("column_list")
                .map(|t| column_ids(&t))
                .unwrap_or_default();
            if let Some(inputs) = with_subquery_columns(&all, &name) {
                for (o, i) in outputs.iter().zip(inputs) {
                    deps.entry(*o).or_default().insert(i);
                }
            }
        }
    }

    // Output columns.
    let mut columns = Vec::new();
    let mut provenance = Vec::new();
    if let Some(list) = root.field("output_column_list") {
        for c in &list.children {
            let Some((col, name, ty)) = parse_output_column(&c.label) else {
                continue;
            };
            let anonymous = name.starts_with('$');
            columns.push((
                if anonymous { None } else { Some(name) },
                Some(normalize_type(&ty)),
            ));
            let mut seen = BTreeSet::new();
            let mut out = BTreeSet::new();
            if let Some(item) = parse_column_item(&col) {
                close(item.id, &base, &deps, &mut seen, &mut out);
            }
            provenance.push(out);
        }
    }
    facts.value_table = root
        .children
        .iter()
        .any(|c| c.label == "is_value_table=TRUE");

    // Calls and casts.
    for node in &all {
        for kind in [
            "FunctionCall(",
            "AggregateFunctionCall(",
            "AnalyticFunctionCall(",
        ] {
            if let Some(rest) = node.label.strip_prefix(kind) {
                if let Some(call) = parse_signature(rest.strip_suffix(')').unwrap_or(rest)) {
                    facts.calls.push(call);
                }
            }
        }
        if let Some(rest) = node.label.strip_prefix("Cast(") {
            if let Some((from, to)) = rest.trim_end_matches(')').split_once(" -> ") {
                facts.casts.push((normalize_type(from), normalize_type(to)));
            }
        }
    }

    facts.columns = Some(columns);
    facts.tables = Some(tables);
    facts.columns_read = Some(base.values().cloned().collect());
    facts.provenance = Some(provenance);
    facts
}

fn with_subquery_columns(all: &[&Node], name: &str) -> Option<Vec<u32>> {
    for node in all {
        if node.label.starts_with("WithEntry")
            && node.attr("with_query_name").as_deref() == Some(name)
        {
            let sub = node.field("with_subquery")?;
            let scan = sub.children.first()?;
            return scan.attr("column_list").map(|t| column_ids(&t));
        }
    }
    None
}

/// Column ids an expression reads. Subqueries contribute the columns they output, not the
/// columns their filters read; their correlated parameters are ignored.
fn expression_refs(node: &Node, inline: &str, out: &mut BTreeSet<u32>) {
    if inline.contains("ColumnRef(") {
        if let Some(col) = inline.split("column=").nth(1) {
            out.extend(column_ids(col.split([',', ')']).next().unwrap_or("")));
        }
    }
    for child in &node.children {
        if child.label.starts_with("SubqueryExpr") {
            if let Some(sub) = child.field("subquery") {
                if let Some(scan) = sub.children.first() {
                    if let Some(list) = scan.attr("column_list") {
                        out.extend(column_ids(&list));
                    }
                }
            }
            if let Some(in_expr) = child.field("in_expr") {
                for c in &in_expr.children {
                    expression_refs(c, &c.label, out);
                }
            }
            continue;
        }
        if child.label.starts_with("parameter_list=") {
            continue;
        }
        expression_refs(child, &child.label, out);
    }
}

fn close(
    id: u32,
    base: &BTreeMap<u32, String>,
    deps: &BTreeMap<u32, BTreeSet<u32>>,
    seen: &mut BTreeSet<u32>,
    out: &mut BTreeSet<String>,
) {
    if !seen.insert(id) {
        return;
    }
    if let Some(b) = base.get(&id) {
        out.insert(b.clone());
    }
    if let Some(ds) = deps.get(&id) {
        for d in ds {
            close(*d, base, deps, seen, out);
        }
    }
}

/// `orders.order_id#1 AS order_id [INT64]`.
fn parse_output_column(label: &str) -> Option<(String, String, String)> {
    let open = label.rfind(" [")?;
    let ty = label[open + 2..].strip_suffix(']')?.to_string();
    let (col, name) = label[..open].split_once(" AS ")?;
    Some((col.to_string(), name.trim_matches('`').to_string(), ty))
}

/// `GoogleSQL:$add(INT64, INT64) -> INT64`.
pub fn parse_signature(text: &str) -> Option<Call> {
    let text = text.trim();
    let text = text.split_once(':').map(|(_, r)| r).unwrap_or(text);
    let arrow = text.rfind(" -> ")?;
    let (head, ret) = (&text[..arrow], &text[arrow + 4..]);
    let open = head.find('(')?;
    let name = head[..open].to_string();
    let inner = head[open + 1..].strip_suffix(')')?;
    let args = split_top(inner, ',')
        .into_iter()
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(|a| {
            let a = a
                .strip_prefix("repeated(")
                .or_else(|| a.strip_prefix("optional("))
                .and_then(|r| r.split_once(") ").map(|(_, t)| t))
                .unwrap_or(a);
            normalize_type(a)
        })
        .collect();
    Some(Call {
        name,
        args,
        ret: normalize_type(ret),
    })
}

/// The verdict of an error block.
pub fn error_facts(message: &str, location: Option<(u32, u32)>) -> Facts {
    let stage = if message.contains("Syntax error") {
        RejectStage::Syntax
    } else {
        RejectStage::Analysis
    };
    Facts {
        verdict: Verdict::Rejected {
            stage,
            message: message.to_string(),
            location,
        },
        ..Facts::default()
    }
}

/// Whether a tree is the marker query for case `index`.
pub fn marker_index(node: &Node) -> Option<usize> {
    if node.label != "QueryStmt" {
        return None;
    }
    for n in node.descendants() {
        if let Some(pos) = n.label.find(MARKER_PREFIX) {
            let rest = &n.label[pos + MARKER_PREFIX.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            return digits.parse().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
QueryStmt
+-output_column_list=
| +-orders.order_id#1 AS order_id [INT64]
| +-$query.mixed#8 AS mixed [DOUBLE]
| +-$query.$col3#9 AS $col3 [STRUCT<a INT64, b STRING>]
+-query=
  +-ProjectScan
    +-column_list=[orders.order_id#1, $query.mixed#8, $query.$col3#9]
    +-expr_list=
    | +-mixed#8 :=
    | | +-FunctionCall(GoogleSQL:$add(DOUBLE, DOUBLE) -> DOUBLE)
    | |   +-ColumnRef(type=DOUBLE, column=orders.ratio#4)
    | |   +-Cast(INT64 -> DOUBLE)
    | |     +-ColumnRef(type=INT64, column=orders.order_id#1)
    | +-$col3#9 := Literal(type=STRUCT<a INT64, b STRING>, value={a:1, b:\"x\"})
    +-input_scan=
      +-TableScan(column_list=orders.[order_id#1, ratio#4], table=orders, column_index_list=[0, 3], alias=\"o\")

ERROR: INVALID_ARGUMENT: Unrecognized name: nope [type.googleapis.com/googlesql.ErrorLocation='\\x08\\x03\\x10\\x08(\\x00\\x30\\x00']
ERROR: INVALID_ARGUMENT: Syntax error: Unexpected identifier \"SELEC\" [at 5:1]
SELEC broken
^
Table created
";

    #[test]
    fn reads_blocks_and_facts() {
        let blocks = parse_blocks(SAMPLE);
        assert_eq!(blocks.len(), 4);
        let Block::Tree(tree) = &blocks[0] else {
            panic!()
        };
        let f = facts_from_tree(tree);
        assert_eq!(
            f.columns.as_ref().unwrap(),
            &vec![
                (Some("order_id".into()), Some("INT64".into())),
                (Some("mixed".into()), Some("FLOAT64".into())),
                (None, Some("STRUCT<a INT64, b STRING>".into())),
            ]
        );
        assert_eq!(
            f.tables.as_ref().unwrap().iter().collect::<Vec<_>>(),
            vec!["orders"]
        );
        let prov = f.provenance.as_ref().unwrap();
        assert_eq!(
            prov[1].iter().cloned().collect::<Vec<_>>(),
            vec!["orders.order_id", "orders.ratio"]
        );
        assert!(prov[2].is_empty());
        assert_eq!(f.casts, vec![("INT64".into(), "FLOAT64".into())]);
        assert_eq!(f.calls[0].name, "$add");
        assert_eq!(
            blocks[1],
            Block::Error {
                message: "INVALID_ARGUMENT: Unrecognized name: nope".into(),
                location: Some((3, 8))
            }
        );
        assert_eq!(
            blocks[2],
            Block::Error {
                message: "INVALID_ARGUMENT: Syntax error: Unexpected identifier \"SELEC\"".into(),
                location: Some((5, 1))
            }
        );
        assert_eq!(blocks[3], Block::TableCreated);
    }

    #[test]
    fn signature_with_repeated_and_nested_args() {
        let c = parse_signature("GoogleSQL:concat(STRING, repeated(1) STRING) -> STRING").unwrap();
        assert_eq!(c.args, vec!["STRING", "STRING"]);
        let c = parse_signature("GoogleSQL:array_agg(STRUCT<order_id INT64, amount NUMERIC>) -> ARRAY<STRUCT<order_id INT64, amount NUMERIC>>").unwrap();
        assert_eq!(c.args.len(), 1);
        assert_eq!(c.ret, "ARRAY<STRUCT<order_id INT64, amount NUMERIC>>");
    }

    #[test]
    fn multi_line_error() {
        let text = "ERROR: INVALID_ARGUMENT: No matching signature for function UPPER\n  Argument types: STRING, STRING\n  Signature: UPPER(STRING)\n    Signature accepts at most 1 argument, found 2 arguments [type.googleapis.com/googlesql.ErrorLocation='\\x08\\x05\\x10\\x08(\\x00\\x30\\x00']\nTable created\n";
        let blocks = parse_blocks(text);
        assert_eq!(blocks.len(), 2);
        let Block::Error { message, location } = &blocks[0] else {
            panic!()
        };
        assert!(message.ends_with("found 2 arguments"));
        assert_eq!(*location, Some((5, 8)));
    }

    #[test]
    fn location_varints() {
        assert_eq!(
            error_location(&c_unescape("\\x08\\x96\\x01\\x10\\n")),
            Some((150, 10))
        );
    }
}
