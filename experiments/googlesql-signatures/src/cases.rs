//! The three case sets, all given to both systems with identical inputs.
//!
//! * **Analyzer** (#310): every call to a sample function in the recorded GoogleSQL 2026.12.2
//!   resolved ASTs, with its arguments reconstructed from the child nodes, and every recorded
//!   "No matching signature" error for a sample function. Truth: the signature GoogleSQL chose, or
//!   the rejection.
//! * **Fixtures** (#305): development-split compliance cases whose whole query is one call to a
//!   sample function over literals, `NULL`, `[]`, explicit casts of literals or typed literals.
//!   Truth: the result header type, or a "No matching signature" error.
//! * **Spec probes**: hand-written calls that cover the issue's categories. No truth; they show
//!   where the two systems agree.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_googlesql_fixtures::classify::classify_file;
use kumosql_googlesql_fixtures::{load_checkout, Expected, Reason, Scheme, Split};
use serde::{Deserialize, Serialize};

use crate::pin::crate_dir;
use crate::resolve::{Input, Ty};

pub const FIXTURE_CALLS: &str = "corpus/fixture-calls.json";
pub const SPEC_PROBES: &str = "corpus/spec-probes.json";
pub const ANALYZER_RECORDING: &str = "../googlesql-analyzer/recorded/googlesql-2026.12.2.json";
pub const ANALYZER_PIN: &str = "../googlesql-analyzer/pin.json";

/// What a case's source says the call does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Truth {
    /// The result type, BigQuery spelling. `args` are the signature's concrete argument types when
    /// the source states them (the analyzer does; fixtures do not).
    Type {
        result: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Vec<String>>,
    },
    /// "No matching signature".
    Rejected,
    /// No ground truth (spec probes).
    None,
}

/// One call, as both systems receive it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Call {
    pub id: String,
    pub set: String,
    /// Upstream function name: `$add`, `round`, `$make_array`.
    pub function: String,
    pub inputs: Vec<Input>,
    pub truth: Truth,
    /// The GoogleSQL profile the truth was produced under (`bigquery` for fixtures by convention).
    pub profile: String,
    /// How the inputs were obtained, for triage.
    pub note: String,
    /// Category tags (spec probes) or the source SQL (fixtures).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// The output column the call is (fixtures with several columns).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
}

// ------------------------------------------------------------------------------- analyzer (#310)

#[derive(Deserialize)]
struct Recording {
    analyzer: RecordingAnalyzer,
    profiles: BTreeMap<String, RecordingProfile>,
}

#[derive(Deserialize)]
struct RecordingAnalyzer {
    release: String,
    commit: String,
}

#[derive(Deserialize)]
struct RecordingProfile {
    flags: Vec<String>,
    cases: BTreeMap<String, RecordingCase>,
}

#[derive(Deserialize)]
struct RecordingCase {
    output: String,
}

/// Profile flags from the #310 recording.
pub fn analyzer_profiles() -> Result<BTreeMap<String, Vec<String>>, String> {
    let r = read_recording()?;
    Ok(r.profiles.into_iter().map(|(k, v)| (k, v.flags)).collect())
}

fn read_recording() -> Result<Recording, String> {
    let path = crate_dir().join(ANALYZER_RECORDING);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let r: Recording =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if r.analyzer.release != "2026.12.2"
        || r.analyzer.commit != "2222014a4f44d99f2e2029f7fc315329ba451efd"
    {
        return Err("the #310 recording is not from the primary pin".to_string());
    }
    Ok(r)
}

struct Line<'a> {
    depth: usize,
    text: &'a str,
}

fn tree_lines(output: &str) -> Vec<Line<'_>> {
    output
        .lines()
        .filter_map(|l| {
            let at = l.find("+-")?;
            Some(Line {
                depth: at,
                text: l[at + 2..].trim_end(),
            })
        })
        .collect()
}

/// `name(ARG, repeated(2) ARG, optional(0) ARG) -> RET` to (name, expanded args, ret).
fn parse_signature(text: &str) -> Option<(String, Vec<String>, String)> {
    let (call, ret) = text.rsplit_once(" -> ")?;
    let open = call.find('(')?;
    let name = call[..open].to_string();
    let inner = call[open + 1..].strip_suffix(')')?;
    let mut args = Vec::new();
    for part in crate::extract::split_top(inner) {
        let (count, ty) = if let Some(rest) = part
            .strip_prefix("repeated(")
            .or_else(|| part.strip_prefix("optional("))
        {
            let (n, ty) = rest.split_once(") ")?;
            (n.parse::<usize>().ok()?, ty.to_string())
        } else {
            (1, part.to_string())
        };
        args.extend(std::iter::repeat_n(ty, count));
    }
    Some((name, args, ret.trim().to_string()))
}

fn attr(node: &str, key: &str) -> Option<String> {
    let inner = node.split_once('(')?.1.strip_suffix(')')?;
    let prefix = format!("{key}=");
    crate::extract::split_top(inner)
        .into_iter()
        .find_map(|p| p.strip_prefix(&prefix).map(str::to_string))
}

/// The input a child node stands for, or why it cannot be read.
fn reconstruct(lines: &[Line], at: usize) -> Result<(Input, &'static str), String> {
    let node = lines[at].text;
    if let Some(rest) = node.strip_prefix("Cast(") {
        let (from, _) = rest.split_once(" -> ").ok_or("unreadable Cast")?;
        let child = lines.get(at + 1).filter(|l| l.depth > lines[at].depth);
        if child.is_some_and(|c| c.text.starts_with("Literal(")) {
            return Err("Cast over a literal".to_string());
        }
        let ty = Ty::parse(from).ok_or_else(|| format!("type {from} not modelled"))?;
        return Ok((Input::Typed(ty), "cast input"));
    }
    if node.starts_with("Literal(") {
        let ty_text = attr(node, "type").ok_or("Literal without type")?;
        let value = attr(node, "value").ok_or("Literal without value")?;
        let ty = Ty::parse(&ty_text).ok_or_else(|| format!("type {ty_text} not modelled"))?;
        if attr(node, "has_explicit_type").as_deref() == Some("TRUE") {
            return Ok((Input::Typed(ty), "explicitly typed literal"));
        }
        if value == "NULL" {
            return Ok((Input::Null, "untyped NULL"));
        }
        if value == "[]" {
            return Ok((Input::EmptyArray, "untyped []"));
        }
        if attr(node, "float_literal_id").is_some() {
            return Ok((Input::Literal(Ty::simple("DOUBLE")), "float literal"));
        }
        let lexical = match ty.kind() {
            "STRING" => "STRING",
            "BYTES" => "BYTES",
            "BOOL" => "BOOL",
            "DATE" | "DATETIME" | "TIME" | "TIMESTAMP" => "STRING",
            _ if value
                .trim_start_matches('-')
                .chars()
                .all(|c| c.is_ascii_digit()) =>
            {
                "INT64"
            }
            "NUMERIC" | "BIGNUMERIC" | "DOUBLE" | "FLOAT" => "DOUBLE",
            other => return Err(format!("literal of type {other} not reconstructed")),
        };
        return Ok((
            Input::Literal(Ty::simple(lexical)),
            "literal, lexical type from its value",
        ));
    }
    for prefix in [
        "FunctionCall(",
        "AggregateFunctionCall(",
        "AnalyticFunctionCall(",
    ] {
        if let Some(rest) = node.strip_prefix(prefix) {
            let sig = rest.strip_suffix(')').ok_or("unreadable call")?;
            let sig = sig.trim_start_matches("{SAFE_ERROR_MODE} ");
            let (_, _, ret) = parse_signature(sig.trim_start_matches("GoogleSQL:"))
                .ok_or("unreadable signature")?;
            let ty = Ty::parse(&ret).ok_or_else(|| format!("type {ret} not modelled"))?;
            return Ok((Input::Typed(ty), "call result"));
        }
    }
    if let Some(ty_text) = attr(node, "type") {
        let ty = Ty::parse(&ty_text).ok_or_else(|| format!("type {ty_text} not modelled"))?;
        return Ok((Input::Typed(ty), "typed expression"));
    }
    Err(format!(
        "node {} not reconstructed",
        node.split('(').next().unwrap_or(node)
    ))
}

fn bq(text: &str) -> String {
    Ty::parse(text)
        .map(|t| t.bigquery())
        .unwrap_or_else(|| text.to_string())
}

/// Calls to sample functions in the #310 recording, and the rejections it recorded.
pub fn analyzer_calls(sample: &[String]) -> Result<(Vec<Call>, BTreeMap<String, usize>), String> {
    let recording = read_recording()?;
    let mut out = Vec::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    for (profile, p) in &recording.profiles {
        for (case, c) in &p.cases {
            if c.output.starts_with("ERROR") {
                if let Some(call) = rejection(case, profile, &c.output, sample) {
                    out.push(call);
                }
                continue;
            }
            let lines = tree_lines(&c.output);
            let mut ordinal = 0;
            for (i, line) in lines.iter().enumerate() {
                let Some(rest) = [
                    "FunctionCall(",
                    "AggregateFunctionCall(",
                    "AnalyticFunctionCall(",
                ]
                .iter()
                .find_map(|p| line.text.strip_prefix(p)) else {
                    continue;
                };
                let Some(sig) = rest.strip_suffix(')') else {
                    continue;
                };
                if sig.starts_with('{') {
                    *skipped.entry("SAFE error mode".into()).or_default() += 1;
                    continue;
                }
                let Some((name, args, ret)) = parse_signature(sig.trim_start_matches("GoogleSQL:"))
                else {
                    *skipped.entry("unreadable signature".into()).or_default() += 1;
                    continue;
                };
                if !sample.contains(&name) {
                    continue;
                }
                ordinal += 1;
                let children: Vec<usize> = (i + 1..lines.len())
                    .take_while(|&j| lines[j].depth > line.depth)
                    .filter(|&j| lines[j].depth == line.depth + 2)
                    .collect();
                if children.iter().any(|&j| lines[j].text.ends_with('=')) {
                    *skipped
                        .entry("call with field children".into())
                        .or_default() += 1;
                    continue;
                }
                let mut inputs = Vec::new();
                let mut how = Vec::new();
                let mut failed = None;
                for &j in &children {
                    match reconstruct(&lines, j) {
                        Ok((input, note)) => {
                            inputs.push(input);
                            how.push(note);
                        }
                        Err(e) => failed = failed.or(Some(e)),
                    }
                }
                if let Some(e) = failed {
                    *skipped
                        .entry(format!("argument not reconstructed: {e}"))
                        .or_default() += 1;
                    continue;
                }
                how.sort();
                how.dedup();
                out.push(Call {
                    id: format!("{profile}:{case}#{ordinal}"),
                    set: "analyzer".to_string(),
                    function: name,
                    inputs,
                    truth: Truth::Type {
                        result: bq(&ret),
                        args: Some(args.iter().map(|a| bq(a)).collect()),
                    },
                    profile: profile.clone(),
                    note: how.join("; "),
                    detail: String::new(),
                    column: None,
                });
            }
        }
    }
    Ok((out, skipped))
}

/// A recorded "No matching signature" for a sample function. The message lists argument types
/// but not which were literals, so every input is taken as a typed value.
fn rejection(case: &str, profile: &str, output: &str, sample: &[String]) -> Option<Call> {
    let rest = output.split_once("No matching signature for ")?.1;
    let (function, types) = if let Some(op) = rest.strip_prefix("operator ") {
        let symbol = op.split_whitespace().next()?;
        let name = match symbol {
            "+" => "$add",
            "-" => "$subtract",
            "*" => "$multiply",
            "/" => "$divide",
            _ => return None,
        };
        (name.to_string(), op.split_once("rgument types: ")?.1)
    } else {
        let after = rest
            .strip_prefix("aggregate function ")
            .or_else(|| rest.strip_prefix("function "))?;
        let name = after.split_whitespace().next()?.to_ascii_lowercase();
        (name, after.split_once("rgument types: ")?.1)
    };
    if !sample.contains(&function) {
        return None;
    }
    let list = types.lines().next()?.trim();
    let mut inputs = Vec::new();
    for t in list.split(", ") {
        let g = match t.trim() {
            "FLOAT64" => "DOUBLE",
            "FLOAT32" => "FLOAT",
            other => other,
        };
        inputs.push(Input::Typed(Ty::parse(g)?));
    }
    Some(Call {
        id: format!("{profile}:{case}#error"),
        set: "analyzer".to_string(),
        function,
        inputs,
        truth: Truth::Rejected,
        profile: profile.to_string(),
        note: "types from the error message; literalness not recorded".to_string(),
        detail: String::new(),
        column: None,
    })
}

// ------------------------------------------------------------------------------- fixtures (#305)

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixtureSet {
    pub note: String,
    pub revision: String,
    pub scheme: String,
    pub split: String,
    /// Every development file scanned, with its SHA-256.
    pub files: BTreeMap<String, String>,
    pub calls: Vec<Call>,
    /// Candidates left out, by reason.
    pub skipped: BTreeMap<String, usize>,
}

pub fn fixture_bytes(set: &FixtureSet) -> Vec<u8> {
    let mut s = serde_json::to_string_pretty(set).expect("serializable");
    s.push('\n');
    s.into_bytes()
}

pub fn load_fixture_calls() -> Result<FixtureSet, String> {
    let path = crate_dir().join(FIXTURE_CALLS);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// SQL function or operator spelling to the upstream name, for the sample.
fn upstream_name(sql_name: &str) -> Option<&'static str> {
    Some(match sql_name.to_ascii_lowercase().as_str() {
        "div" => "div",
        "mod" => "mod",
        "pow" | "power" => "pow",
        "sqrt" => "sqrt",
        "abs" => "abs",
        "sign" => "sign",
        "round" => "round",
        "ieee_divide" => "ieee_divide",
        "safe_divide" => "safe_divide",
        "sum" => "sum",
        "avg" => "avg",
        "coalesce" => "coalesce",
        "ifnull" => "ifnull",
        "if" => "if",
        "greatest" => "greatest",
        "least" => "least",
        "array_length" => "array_length",
        "array_reverse" => "array_reverse",
        "array_concat" => "array_concat",
        _ => return None,
    })
}

fn gsql_type_name(bigquery: &str) -> Option<Ty> {
    let t = bigquery.trim().to_ascii_uppercase();
    if let Some(inner) = t.strip_prefix("ARRAY<").and_then(|r| r.strip_suffix('>')) {
        return gsql_type_name(inner).map(Ty::array);
    }
    let kind = match t.as_str() {
        "FLOAT64" | "DOUBLE" => "DOUBLE",
        "FLOAT32" | "FLOAT" => "FLOAT",
        "INT64" | "INT32" | "UINT32" | "UINT64" | "NUMERIC" | "BIGNUMERIC" | "BOOL" | "STRING"
        | "BYTES" | "DATE" | "DATETIME" | "TIME" | "TIMESTAMP" | "INTERVAL" | "JSON"
        | "GEOGRAPHY" => t.as_str(),
        "DECIMAL" => "NUMERIC",
        "BIGDECIMAL" => "BIGNUMERIC",
        _ => return None,
    };
    Some(Ty::simple(kind))
}

fn is_int(s: &str) -> bool {
    let d = s.strip_prefix('-').unwrap_or(s);
    if let Some(hex) = d.strip_prefix("0x").or_else(|| d.strip_prefix("0X")) {
        return !hex.is_empty()
            && hex.chars().all(|c| c.is_ascii_hexdigit())
            && i64::from_str_radix(hex, 16).is_ok();
    }
    !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()) && s.parse::<i64>().is_ok()
}

fn is_float(s: &str) -> bool {
    let d = s.strip_prefix('-').unwrap_or(s);
    let lower = d.to_ascii_lowercase();
    let (mantissa, exponent) = match lower.split_once('e') {
        Some((m, e)) => (
            m.to_string(),
            Some(e.trim_start_matches(['+', '-']).to_string()),
        ),
        None => (lower.clone(), None),
    };
    let digits_ok = |x: &str| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit());
    let mantissa_ok = match mantissa.split_once('.') {
        Some((a, b)) => {
            (a.is_empty() || digits_ok(a))
                && (b.is_empty() || digits_ok(b))
                && !(a.is_empty() && b.is_empty())
        }
        None => digits_ok(&mantissa),
    };
    mantissa_ok
        && (mantissa.contains('.') || exponent.is_some())
        && exponent.as_deref().is_none_or(digits_ok)
        && d.parse::<f64>().is_ok_and(f64::is_finite)
}

fn quoted(s: &str) -> bool {
    let body = s.strip_prefix(['r', 'R']).unwrap_or(s);
    for q in ['\'', '"'] {
        if body.len() >= 2 && body.starts_with(q) && body.ends_with(q) {
            let inner = &body[1..body.len() - 1];
            if !inner.contains(q)
                && !inner.contains('\\')
                && !body.starts_with("'''")
                && !body.starts_with("\"\"\"")
            {
                return true;
            }
        }
    }
    false
}

/// A simple argument's input, or `None` when the argument is anything else.
pub fn simple_input(arg: &str) -> Option<Input> {
    let a = arg.trim();
    let upper = a.to_ascii_uppercase();
    if upper == "NULL" {
        return Some(Input::Null);
    }
    if a == "[]" {
        return Some(Input::EmptyArray);
    }
    if upper == "TRUE" || upper == "FALSE" {
        return Some(Input::Literal(Ty::simple("BOOL")));
    }
    if is_int(a) {
        return Some(Input::Literal(Ty::simple("INT64")));
    }
    if is_float(a) {
        return Some(Input::Literal(Ty::simple("DOUBLE")));
    }
    if quoted(a) {
        return Some(Input::Literal(Ty::simple("STRING")));
    }
    if (a.starts_with("b'") || a.starts_with("B'") || a.starts_with("b\"") || a.starts_with("B\""))
        && quoted(&a[1..])
    {
        return Some(Input::Literal(Ty::simple("BYTES")));
    }
    // Typed literals have an explicit type: NUMERIC '1', DATE '2000-01-01'.
    for keyword in [
        "NUMERIC",
        "BIGNUMERIC",
        "DATE",
        "DATETIME",
        "TIME",
        "TIMESTAMP",
        "JSON",
    ] {
        if let Some(rest) = upper.strip_prefix(keyword) {
            if rest.starts_with([' ', '\'', '"']) && quoted(a[keyword.len()..].trim()) {
                return Some(Input::Typed(Ty::simple(keyword)));
            }
        }
    }
    // CAST(<simple literal> AS <type>) folds to a literal with an explicit type.
    if upper.starts_with("CAST(") && a.ends_with(')') {
        let inner = &a[5..a.len() - 1];
        let pos = inner.to_ascii_uppercase().rfind(" AS ")?;
        let (value, ty) = (&inner[..pos], &inner[pos + 4..]);
        let v = simple_input(value)?;
        if !matches!(v, Input::Literal(_) | Input::Null) {
            return None;
        }
        return gsql_type_name(ty).map(Input::Typed);
    }
    None
}

/// `f(args)`, `a OP b` or `[a, b]` with simple arguments, to (upstream name, inputs).
pub fn simple_call(expr: &str) -> Result<(String, Vec<Input>), &'static str> {
    let e = expr.trim();
    if e.starts_with('[')
        && e.ends_with(']')
        && crate::extract::matching(e, 0).ok() == Some(e.len())
    {
        let args = crate::extract::split_top(&e[1..e.len() - 1]);
        if args.is_empty() {
            return Err("not a call");
        }
        let inputs = args
            .iter()
            .map(|a| simple_input(a))
            .collect::<Option<Vec<_>>>()
            .ok_or("complex argument")?;
        return Ok(("$make_array".to_string(), inputs));
    }
    if let Some(open) = e.find('(') {
        let name = e[..open].trim();
        if name.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
            && !name.is_empty()
            && crate::extract::matching(e, open).ok() == Some(e.len())
        {
            let Some(upstream) = upstream_name(name) else {
                return Err("function not in the sample");
            };
            let args = crate::extract::split_top(&e[open + 1..e.len() - 1]);
            let inputs = args
                .iter()
                .map(|a| simple_input(a))
                .collect::<Option<Vec<_>>>()
                .ok_or("complex argument")?;
            return Ok((upstream.to_string(), inputs));
        }
    }
    // One binary operator at the top level: split at the last + - * / outside brackets and quotes
    // whose left side is a whole simple operand.
    let bytes = e.as_bytes();
    let mut depth = 0i32;
    let mut quote = None;
    let mut candidates = Vec::new();
    for (i, &b) in bytes.iter().enumerate() {
        match (quote, b) {
            (Some(q), _) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(b),
            (None, b'(' | b'[') => depth += 1,
            (None, b')' | b']') => depth -= 1,
            (None, b'+' | b'-' | b'*' | b'/') if depth == 0 && i > 0 => candidates.push(i),
            _ => {}
        }
    }
    for &i in &candidates {
        let (left, right) = (&e[..i], &e[i + 1..]);
        let prev = left.trim_end();
        if prev.ends_with(['e', 'E']) && is_int(right.split_whitespace().next().unwrap_or("x")) {
            continue; // an exponent sign
        }
        if let (Some(l), Some(r)) = (simple_input(left), simple_input(right)) {
            let name = match bytes[i] {
                b'+' => "$add",
                b'-' => "$subtract",
                b'*' => "$multiply",
                _ => "$divide",
            };
            return Ok((name.to_string(), vec![l, r]));
        }
    }
    if !candidates.is_empty() {
        return Err("complex operator expression");
    }
    Err("not a call")
}

/// The items of `SELECT a [AS x], b [AS y]` with nothing after the select list.
fn select_list(sql: &str) -> Option<Vec<String>> {
    let s = sql.trim().trim_end_matches(';').trim();
    let head = s.get(..7)?;
    if !head.eq_ignore_ascii_case("SELECT ") && !head.eq_ignore_ascii_case("SELECT\n") {
        return None;
    }
    let body = s[7..].trim();
    let upper = body.to_ascii_uppercase();
    for word in [
        "FROM",
        "WHERE",
        "UNION",
        "GROUP",
        "ORDER",
        "LIMIT",
        "WITH",
        "AS STRUCT",
        "AS VALUE",
        "DISTINCT",
    ] {
        if upper
            .split(|c: char| !(c == '_' || c.is_ascii_alphanumeric()))
            .any(|w| w == word)
            || (word.contains(' ') && upper.contains(word))
        {
            return None;
        }
    }
    let mut out = Vec::new();
    for item in crate::extract::split_top(body) {
        let up = item.to_ascii_uppercase();
        let expr = match up.rfind(" AS ") {
            Some(pos)
                if item[pos + 4..]
                    .trim()
                    .chars()
                    .all(|c| c == '_' || c.is_ascii_alphanumeric()) =>
            {
                item[..pos].trim().to_string()
            }
            _ => item.trim().to_string(),
        };
        out.push(expr);
    }
    Some(out)
}

/// Scans the development split of a verified checkout. Held-out files are skipped before any of
/// their cases is read.
pub fn extract_fixture_calls(dir: &Path) -> Result<FixtureSet, String> {
    let corpus = load_checkout(dir).map_err(|e| format!("{}: {e:?}", dir.display()))?;
    let mut files = BTreeMap::new();
    let mut calls = Vec::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut skip = |why: &str| *skipped.entry(why.to_string()).or_default() += 1;
    for file in &corpus.files {
        if Scheme::Types.assign(&file.stem) != Split::Dev {
            continue;
        }
        let text = std::fs::read(corpus.testdata.join(&file.name)).map_err(|e| e.to_string())?;
        files.insert(file.name.clone(), crate::pin::sha256_hex(&text));
        let classes = classify_file(file);
        for (case, class) in file.cases.iter().zip(classes) {
            let Some(items) = select_list(&case.sql) else {
                continue;
            };
            let mut found = Vec::new();
            for (column, expr) in items.iter().enumerate() {
                match simple_call(expr) {
                    Ok((function, inputs)) => found.push((column, function, inputs)),
                    Err("not a call") | Err("function not in the sample") => {}
                    Err(why) => skip(why),
                }
            }
            if found.is_empty() {
                continue;
            }
            for (column, function, inputs) in found {
                let truth = match class.reason {
                    Reason::EligibleRows
                    | Reason::Nondeterministic
                    | Reason::UnsupportedEncoding => {
                        let Some(rows) = case.expected.parsed().and_then(Expected::rows) else {
                            skip("no readable rows");
                            continue;
                        };
                        if rows.columns.len() != items.len() || rows.value_table {
                            skip("result width differs from the select list");
                            continue;
                        }
                        let label = rows.columns[column].resolved_type.to_string();
                        let Some(ty) = Ty::parse(&label) else {
                            skip("label type not modelled (STRUCT or partial ARRAY)");
                            continue;
                        };
                        Truth::Type {
                            result: ty.bigquery(),
                            args: None,
                        }
                    }
                    Reason::EligibleError if items.len() == 1 => match case.expected.parsed() {
                        Some(Expected::Error { message, .. })
                            if message.contains("No matching signature") =>
                        {
                            Truth::Rejected
                        }
                        _ => {
                            skip("an error that is not a signature mismatch");
                            continue;
                        }
                    },
                    Reason::EligibleError => {
                        skip("an error in a query with several columns");
                        continue;
                    }
                    other => {
                        skip(&format!("case reason {}", other.as_str()));
                        continue;
                    }
                };
                calls.push(Call {
                    id: if items.len() == 1 {
                        case.id.0.clone()
                    } else {
                        format!("{}#{}", case.id.0, column + 1)
                    },
                    set: "fixtures".to_string(),
                    function,
                    inputs,
                    truth,
                    profile: "bigquery".to_string(),
                    note: "inputs from the SQL text".to_string(),
                    detail: case.sql.trim().to_string(),
                    column: Some(column),
                });
            }
        }
    }
    let revision = format!("{:?}", corpus.revision);
    Ok(FixtureSet {
        note: "Development-split (Scheme::Types) GoogleSQL compliance cases whose query is one call to a sample function over simple arguments. Extracted by `extract-fixtures`; held-out files are never opened. SQL and labels are from google/googlesql (Apache-2.0).".to_string(),
        revision,
        scheme: "types".to_string(),
        split: "dev".to_string(),
        files,
        calls,
        skipped,
    })
}

// ----------------------------------------------------------------------------------- spec probes

#[derive(Debug, Clone, Deserialize)]
struct Probe {
    id: String,
    tags: Vec<String>,
    function: String,
    args: Vec<String>,
}

/// `INT64` typed, `lit:INT64` untyped literal, `NULL`, `[]`, `ARRAY<INT64>`.
pub fn parse_probe_arg(text: &str) -> Option<Input> {
    match text {
        "NULL" => Some(Input::Null),
        "[]" => Some(Input::EmptyArray),
        _ => match text.strip_prefix("lit:") {
            Some(t) => Ty::parse(t).map(Input::Literal),
            None => Ty::parse(text).map(Input::Typed),
        },
    }
}

pub fn spec_probes() -> Result<Vec<Call>, String> {
    let path = crate_dir().join(SPEC_PROBES);
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let probes: Vec<Probe> =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    probes
        .into_iter()
        .map(|p| {
            let inputs = p
                .args
                .iter()
                .map(|a| {
                    parse_probe_arg(a).ok_or_else(|| format!("probe {}: bad argument {a}", p.id))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Call {
                id: p.id,
                set: "spec".to_string(),
                function: p.function,
                inputs,
                truth: Truth::None,
                profile: "bigquery".to_string(),
                note: "hand-written probe".to_string(),
                detail: p.tags.join(","),
                column: None,
            })
        })
        .collect()
}
