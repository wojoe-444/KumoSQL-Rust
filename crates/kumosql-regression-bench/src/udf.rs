//! The BigQuery Utils UDF family. Each `generate_udf_test` case in `test_cases.js` gives inputs and the
//! output BigQuery computes; the UDF's SQL body is inlined with the inputs and run by the evaluator.
//!
//! Adaptation (recorded in the manifest): the body of `CREATE OR REPLACE FUNCTION ${self()}(...) AS (body)`
//! has each parameter replaced by `CAST(input AS declared type)` (the input itself for `ANY TYPE`), a
//! `${ref("other")}(args)` call to another vendored UDF is inlined the same way, and the result is cast to
//! the `RETURNS` type when there is one: `SELECT <inlined> AS v`. A `${self()}` left in the body (an
//! `ERROR()` message) becomes `fn.<name>`, as compiling would name the function. The expected output becomes
//! `SELECT (<expected>) AS v`. JavaScript UDFs have no SQL body and are excluded.

use std::collections::BTreeMap;
use std::path::Path;

use kumosql_eval::Database;

use crate::checks::{
    first_line, parse_check, rewrite_executed_check, run_eval, variants, Provenance, Verdict,
};
use crate::report::{Evidence, Family, Outcome};
use crate::run::Sink;

/// A UDF read from its `.sqlx` file.
#[derive(Debug, Clone, PartialEq)]
pub struct Udf {
    pub name: String,
    /// (name, declared type text; `ANY TYPE` kept as written).
    pub params: Vec<(String, String)>,
    pub returns: Option<String>,
    /// `None` for a JavaScript UDF.
    pub body: Option<String>,
}

/// One test call.
#[derive(Debug, Clone, PartialEq)]
pub struct TestCase {
    pub udf: String,
    pub inputs: Vec<String>,
    pub expected: String,
}

// ------------------------------------------------------------------------ a small SQL scanner

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Text,
    Template,
    Punct(u8),
}

#[derive(Debug, Clone, Copy)]
struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
}

/// Tokens of GoogleSQL text: identifiers, strings (quoted, triple-quoted, raw, bytes), backticked
/// names, `${...}` Dataform expressions and punctuation; comments are dropped.
fn scan(text: &str) -> Result<Vec<Tok>, String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'#' || (c == b'-' && b.get(i + 1) == Some(&b'-')) {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let end = text[i + 2..].find("*/").ok_or("unterminated comment")?;
            i += end + 4;
        } else if c == b'$' && b.get(i + 1) == Some(&b'{') {
            let start = i;
            let mut depth = 0;
            while i < b.len() {
                match b[i] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            i += 1;
            out.push(Tok {
                kind: Kind::Template,
                start,
                end: i.min(b.len()),
            });
        } else if c == b'`' {
            let start = i;
            let end = text[i + 1..].find('`').ok_or("unterminated name")?;
            i += end + 2;
            out.push(Tok {
                kind: Kind::Ident,
                start,
                end: i,
            });
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let word = &text[start..i];
            let prefix = word.len() <= 2 && word.chars().all(|c| "rRbB".contains(c));
            if prefix && matches!(b.get(i), Some(b'\'' | b'"')) {
                let raw = word.contains(['r', 'R']);
                i = string_end(b, i, raw)?;
                out.push(Tok {
                    kind: Kind::Text,
                    start,
                    end: i,
                });
            } else {
                out.push(Tok {
                    kind: Kind::Ident,
                    start,
                    end: i,
                });
            }
        } else if c == b'\'' || c == b'"' {
            let start = i;
            i = string_end(b, i, false)?;
            out.push(Tok {
                kind: Kind::Text,
                start,
                end: i,
            });
        } else if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.') {
                i += 1;
            }
            out.push(Tok {
                kind: Kind::Text,
                start,
                end: i,
            });
        } else {
            out.push(Tok {
                kind: Kind::Punct(c),
                start: i,
                end: i + 1,
            });
            i += 1;
        }
    }
    Ok(out)
}

/// The end of a string literal starting at the quote `b[i]`.
fn string_end(b: &[u8], i: usize, raw: bool) -> Result<usize, String> {
    let q = b[i];
    let triple = b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q);
    let mut j = if triple { i + 3 } else { i + 1 };
    while j < b.len() {
        if b[j] == b'\\' && !raw {
            j += 2;
            continue;
        }
        if b[j] == q {
            if !triple {
                return Ok(j + 1);
            }
            if b.get(j + 1) == Some(&q) && b.get(j + 2) == Some(&q) {
                return Ok(j + 3);
            }
        }
        j += 1;
    }
    Err("unterminated string".into())
}

fn word<'t>(text: &'t str, t: &Tok) -> &'t str {
    &text[t.start..t.end]
}

fn is_kw(text: &str, t: &Tok, kw: &str) -> bool {
    t.kind == Kind::Ident && word(text, t).eq_ignore_ascii_case(kw)
}

/// The index of the token closing the bracket opened at `toks[open]`.
fn closing(toks: &[Tok], open: usize) -> Result<usize, String> {
    let mut depth = 0i32;
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t.kind {
            Kind::Punct(b'(') => depth += 1,
            Kind::Punct(b')') => {
                depth -= 1;
                if depth == 0 {
                    return Ok(i);
                }
            }
            _ => {}
        }
    }
    Err("unbalanced parentheses".into())
}

/// Split `toks[from..to]` at top-level commas (parentheses and angle brackets nest).
fn split_commas(toks: &[Tok], from: usize, to: usize) -> Vec<(usize, usize)> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = from;
    for (i, t) in toks.iter().enumerate().take(to).skip(from) {
        match t.kind {
            Kind::Punct(b'(' | b'<' | b'[') => depth += 1,
            Kind::Punct(b')' | b'>' | b']') => depth -= 1,
            Kind::Punct(b',') if depth == 0 => {
                parts.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < to {
        parts.push((start, to));
    }
    parts
}

fn span(text: &str, toks: &[Tok], from: usize, to: usize) -> String {
    if from >= to {
        return String::new();
    }
    text[toks[from].start..toks[to - 1].end].to_string()
}

// ------------------------------------------------------------------------ UDF files

/// Read `CREATE OR REPLACE FUNCTION ${self()}(params) [RETURNS t] [LANGUAGE js] [OPTIONS(...)] AS ...`.
pub fn read_udf(name: &str, text: &str) -> Result<Udf, String> {
    let toks = scan(text)?;
    let f = toks
        .iter()
        .position(|t| is_kw(text, t, "FUNCTION"))
        .ok_or("no CREATE FUNCTION")?;
    let open = f + 2;
    if toks.get(f + 1).map(|t| t.kind) != Some(Kind::Template)
        || toks.get(open).map(|t| t.kind) != Some(Kind::Punct(b'('))
    {
        return Err("FUNCTION is not followed by ${self()}(".into());
    }
    let close = closing(&toks, open)?;
    let mut params = Vec::new();
    for (a, b) in split_commas(&toks, open + 1, close) {
        let pname = word(text, &toks[a]).to_string();
        params.push((pname, span(text, &toks, a + 1, b)));
    }
    let mut returns = None;
    let mut javascript = false;
    let mut i = close + 1;
    while i < toks.len() {
        let t = &toks[i];
        if is_kw(text, t, "RETURNS") {
            let start = i + 1;
            let mut j = start;
            while j < toks.len()
                && !["AS", "OPTIONS", "LANGUAGE"]
                    .iter()
                    .any(|k| is_kw(text, &toks[j], k))
            {
                j += 1;
            }
            returns = Some(span(text, &toks, start, j));
            i = j;
        } else if is_kw(text, t, "LANGUAGE") {
            javascript = true;
            i += 2;
        } else if is_kw(text, t, "OPTIONS") {
            i = closing(&toks, i + 1)? + 1;
        } else if is_kw(text, t, "AS") {
            if javascript {
                return Ok(Udf {
                    name: name.into(),
                    params,
                    returns,
                    body: None,
                });
            }
            if toks.get(i + 1).map(|t| t.kind) != Some(Kind::Punct(b'(')) {
                return Err("AS is not followed by (".into());
            }
            let end = closing(&toks, i + 1)?;
            let body = text[toks[i + 1].end..toks[end].start].trim().to_string();
            return Ok(Udf {
                name: name.into(),
                params,
                returns,
                body: Some(body),
            });
        } else {
            i += 1;
        }
    }
    Err("no AS".into())
}

/// `udf` applied to `args` as one SQL expression, other vendored UDFs inlined through `${ref(...)}`.
pub fn inline(udf: &Udf, args: &[String], udfs: &BTreeMap<String, Udf>) -> Result<String, String> {
    inline_depth(udf, args, udfs, 0)
}

fn inline_depth(
    udf: &Udf,
    args: &[String],
    udfs: &BTreeMap<String, Udf>,
    depth: usize,
) -> Result<String, String> {
    if depth > 8 {
        return Err("UDFs call each other too deeply".into());
    }
    // Dataform compiles ${self()} to the function's own name; only ERROR() messages use it here.
    let body = udf
        .body
        .as_ref()
        .ok_or("JavaScript UDF")?
        .replace("${self()}", &format!("fn.{}", udf.name));
    let body = body.as_str();
    if args.len() != udf.params.len() {
        return Err(format!(
            "{} inputs for {} parameters",
            args.len(),
            udf.params.len()
        ));
    }
    let values: BTreeMap<String, String> = udf
        .params
        .iter()
        .zip(args)
        .map(|((name, ty), arg)| {
            let v = if ty.eq_ignore_ascii_case("ANY TYPE") {
                format!("({arg})")
            } else {
                format!("CAST({arg} AS {ty})")
            };
            (name.to_ascii_lowercase(), v)
        })
        .collect();
    let toks = scan(body)?;
    let mut out = String::new();
    let mut copied = 0;
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        let after_dot = i > 0 && toks[i - 1].kind == Kind::Punct(b'.');
        if t.kind == Kind::Ident && !after_dot {
            if let Some(v) = values.get(&word(body, &t).to_ascii_lowercase()) {
                out.push_str(&body[copied..t.start]);
                out.push_str(v);
                copied = t.end;
            }
        } else if t.kind == Kind::Template
            && toks.get(i + 1).map(|t| t.kind) == Some(Kind::Punct(b'('))
        {
            let callee = ref_name(word(body, &t))
                .and_then(|n| udfs.get(&n))
                .ok_or_else(|| format!("call to {} is not a vendored UDF", word(body, &t)))?;
            let close = closing(&toks, i + 1)?;
            let mut call_args = Vec::new();
            for (a, b) in split_commas(&toks, i + 2, close) {
                let arg = span(body, &toks, a, b);
                // The argument may name this UDF's parameters.
                let holder = Udf {
                    name: String::new(),
                    params: udf.params.clone(),
                    returns: None,
                    body: Some(arg),
                };
                call_args.push(inline_depth(&holder, args, udfs, depth + 1)?);
            }
            out.push_str(&body[copied..t.start]);
            out.push_str(&inline_depth(callee, &call_args, udfs, depth + 1)?);
            copied = toks[close].end;
            i = close + 1;
            continue;
        }
        i += 1;
    }
    out.push_str(&body[copied..]);
    // A line break before the closing parenthesis, so a trailing -- comment cannot swallow it.
    Ok(match &udf.returns {
        Some(t) => format!("CAST(({out}\n) AS {t})"),
        None => format!("({out}\n)"),
    })
}

/// `${ref("name")}` -> `name`.
fn ref_name(template: &str) -> Option<String> {
    let inner = template.strip_prefix("${")?.strip_suffix('}')?.trim();
    let arg = inner.strip_prefix("ref(")?.strip_suffix(')')?.trim();
    let name = arg.trim_matches(|c| c == '"' || c == '\'');
    (name.len() + 2 == arg.len()).then(|| name.to_string())
}

// ------------------------------------------------------------------------ test_cases.js

/// Every `generate_udf_test("name", [{inputs: [`...`], expected_output: `...`}, ...])` call of a
/// `wanted` UDF, in file order.
/// Inputs and outputs are JavaScript template literals; any other form of a value is an error, so a
/// case is never silently dropped.
pub fn read_test_cases(js: &str, wanted: &dyn Fn(&str) -> bool) -> Result<Vec<TestCase>, String> {
    const CALL: &str = "generate_udf_test(";
    let mut out = Vec::new();
    let mut rest = js;
    while let Some(at) = rest.find(CALL) {
        let after = &rest[at + CALL.len()..];
        let q = after.trim_start();
        let quote = q.chars().next().ok_or("truncated call")?;
        let name_end = q[1..].find(quote).ok_or("unterminated UDF name")?;
        let udf = q[1..1 + name_end].to_string();
        let body = &q[name_end + 2..];
        if !wanted(&udf) {
            rest = body;
            continue;
        }
        let (cases, used) = read_case_array(body).map_err(|e| format!("{udf}: {e}"))?;
        for (inputs, expected) in cases {
            out.push(TestCase {
                udf: udf.clone(),
                inputs,
                expected,
            });
        }
        rest = &body[used..];
    }
    Ok(out)
}

type RawCase = (Vec<String>, String);

fn read_case_array(text: &str) -> Result<(Vec<RawCase>, usize), String> {
    let b = text.as_bytes();
    let mut i = 0;
    let mut depth = 0i32;
    let mut field = String::new();
    let mut inputs = Vec::new();
    let mut expected: Option<String> = None;
    let mut cases = Vec::new();
    let mut started = false;
    while i < b.len() {
        let c = b[i];
        match c {
            b'[' | b'{' | b'(' => {
                depth += 1;
                started = true;
                i += 1;
            }
            b']' | b'}' | b')' => {
                depth -= 1;
                if c == b'}' && depth == 1 {
                    let e = expected.take().ok_or("a case without expected_output")?;
                    cases.push((std::mem::take(&mut inputs), e));
                }
                i += 1;
                if started && depth <= 0 {
                    return Ok((cases, i));
                }
            }
            b'`' => {
                let (value, end) = template_literal(text, i)?;
                match field.as_str() {
                    "inputs" => inputs.push(value),
                    "expected_output" => expected = Some(value),
                    other => {
                        return Err(format!(
                            "a value outside inputs and expected_output ({other})"
                        ))
                    }
                }
                i = end;
            }
            b'"' | b'\'' => return Err("a value that is not a template literal".into()),
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                field = text[start..i].to_string();
            }
            _ => i += 1,
        }
    }
    Err("unterminated test array".into())
}

/// A JavaScript template literal starting at the backtick `text[at]`: its value and the end index.
fn template_literal(text: &str, at: usize) -> Result<(String, usize), String> {
    let mut value = String::new();
    let mut chars = text[at + 1..].char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '`' => return Ok((value, at + 1 + i + 1)),
            '\\' => match chars.next() {
                Some((_, 'n')) => value.push('\n'),
                Some((_, 't')) => value.push('\t'),
                Some((_, e)) => value.push(e),
                None => break,
            },
            '$' if text[at + 1 + i..].starts_with("${") => {
                return Err("a template literal with a substitution".into())
            }
            _ => value.push(c),
        }
    }
    Err("unterminated template literal".into())
}

// ------------------------------------------------------------------------ the family

/// Run every test case of the UDFs vendored in `dir/udfs`.
pub fn run(source: &str, dir: &Path, sink: &mut Sink) -> Result<(), String> {
    let mut udfs = BTreeMap::new();
    let mut udf_errors = BTreeMap::new();
    for file in crate::manifest::list_files(&dir.join("udfs")) {
        let Some(name) = file.strip_suffix(".sqlx") else {
            continue;
        };
        let text = std::fs::read_to_string(dir.join("udfs").join(&file))
            .map_err(|e| format!("{file}: {e}"))?;
        match read_udf(name, &text) {
            Ok(u) => {
                udfs.insert(name.to_string(), u);
            }
            Err(e) => {
                udf_errors.insert(name.to_string(), e);
            }
        }
    }
    let js = std::fs::read_to_string(dir.join("test_cases.js"))
        .map_err(|e| format!("test_cases.js: {e}"))?;
    let cases = read_test_cases(&js, &|name| {
        udfs.contains_key(name) || udf_errors.contains_key(name)
    })?;
    let mut ordinal: BTreeMap<&str, usize> = BTreeMap::new();
    let db = Database::new();
    for case in &cases {
        if !udfs.contains_key(&case.udf) && !udf_errors.contains_key(&case.udf) {
            continue;
        }
        let n = ordinal.entry(&case.udf).or_default();
        *n += 1;
        let id = format!("bq_udf:{source}/{}#{n}", case.udf);
        let split = crate::split::assign(&format!("bq_udf:{source}/{}", case.udf));
        if !sink.wants(Family::BqUdf, &id, split) {
            continue;
        }
        let verdicts = match (udfs.get(&case.udf), udf_errors.get(&case.udf)) {
            (_, Some(e)) => vec![Verdict::new(
                "expected",
                Evidence::Executed,
                Outcome::Excluded,
                format!("UDF file not read by the harness: {e}"),
            )],
            (Some(udf), _) if udf.body.is_none() => vec![Verdict::new(
                "expected",
                Evidence::Executed,
                Outcome::Excluded,
                "JavaScript UDF: no SQL body",
            )],
            (Some(udf), _) => case_checks(udf, case, &udfs, &db),
            (None, None) => unreachable!(),
        };
        sink.emit(Family::BqUdf, &id, split, verdicts);
    }
    Ok(())
}

/// The case's query (the UDF inlined with the inputs) and expected-output query.
pub fn case_sql(
    udf: &Udf,
    case: &TestCase,
    udfs: &BTreeMap<String, Udf>,
) -> Result<(String, String), String> {
    let call = inline(udf, &case.inputs, udfs)?;
    Ok((
        format!("SELECT {call} AS v"),
        format!("SELECT ({}) AS v", case.expected),
    ))
}

fn case_checks(
    udf: &Udf,
    case: &TestCase,
    udfs: &BTreeMap<String, Udf>,
    db: &Database,
) -> Vec<Verdict> {
    let (sql, expected_sql) = match case_sql(udf, case, udfs) {
        Ok(pair) => pair,
        Err(e) => {
            return vec![Verdict::new(
                "expected",
                Evidence::Executed,
                Outcome::Excluded,
                format!("not inlined: {e}"),
            )]
        }
    };
    let parse = parse_check(&sql, Provenance::GoogleSql);
    if parse.outcome != Outcome::Pass {
        return vec![parse];
    }
    let mut out = vec![parse];
    let v = |outcome, detail: String| Verdict::new("expected", Evidence::Executed, outcome, detail);
    let expected = match run_eval(&expected_sql, db) {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            out.push(v(
                Outcome::Unsupported,
                format!(
                    "expected output does not evaluate: {}",
                    first_line(&e.to_string())
                ),
            ));
            return out;
        }
        Err(p) => {
            out.push(v(
                Outcome::Crash,
                format!("evaluator panic: {}", first_line(&p)),
            ));
            return out;
        }
    };
    let actual = run_eval(&sql, db);
    out.push(match &actual {
        Err(p) => v(
            Outcome::Crash,
            format!("evaluator panic: {}", first_line(p)),
        ),
        Ok(Err(e)) if e.is_unsupported() => v(Outcome::Unsupported, first_line(&e.to_string())),
        Ok(Err(e)) => v(
            Outcome::Wrong,
            format!(
                "BigQuery returns a value; got: {}",
                first_line(&e.to_string())
            ),
        ),
        Ok(Ok(r)) => {
            let same = r.rows.len() == 1
                && expected.rows.len() == 1
                && crate::values::values_close(&r.rows[0][0], &expected.rows[0][0]);
            if same {
                v(Outcome::Pass, "same value".into())
            } else {
                v(
                    Outcome::Wrong,
                    format!(
                        "value differs from BigQuery's ({} vs {})",
                        crate::values::shape(r),
                        crate::values::shape(&expected)
                    ),
                )
            }
        }
    });
    if let Ok(Ok(control)) = &actual {
        for (variant, text) in variants(&sql) {
            if let Some(text) = text {
                out.push(rewrite_executed_check(variant, &text, db, control));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_inlines_a_udf_that_calls_another() {
        let inner = read_udf(
            "double_it",
            "config { hasOutput: true }\n/* (c) */\nCREATE OR REPLACE FUNCTION ${self()}(x INT64)\nOPTIONS (description=\"\"\"AS (x)\"\"\")\nAS (\n  x * 2\n);",
        )
        .unwrap();
        assert_eq!(inner.params, vec![("x".into(), "INT64".into())]);
        let outer = read_udf(
            "plus_double",
            "CREATE OR REPLACE FUNCTION ${self()}(y ANY TYPE, s STRUCT<x INT64, y FLOAT64>) RETURNS FLOAT64 AS (\n  ${ref(\"double_it\")}(y) + s.y -- y\n);",
        )
        .unwrap();
        assert_eq!(outer.returns.as_deref(), Some("FLOAT64"));
        let udfs = BTreeMap::from([("double_it".to_string(), inner)]);
        let sql = inline(
            &outer,
            &["3".into(), "STRUCT(1 AS x, 0.5 AS y)".into()],
            &udfs,
        )
        .unwrap();
        assert!(sql.contains("CAST(((3)\n) AS INT64) * 2"), "{sql}");
        assert!(sql.contains("-- y\n) AS FLOAT64)"), "{sql}");
        assert!(sql.contains(".y"), "{sql}");
        assert!(sql.starts_with("CAST(("), "{sql}");
    }

    #[test]
    fn reads_template_literal_test_cases() {
        let js = "generate_udf_test(\"f\", [\n  {\n    inputs: [`CAST(1 AS INT64)`, `\"a\"`],\n    expected_output: `2`,\n  },\n]);\ngenerate_udf_test(\"g\", [{ inputs: [`x`], expected_output: `y` }]);";
        let cases = read_test_cases(js, &|_| true).unwrap();
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0].inputs, vec!["CAST(1 AS INT64)", "\"a\""]);
        assert_eq!(cases[1].expected, "y");
        let bad = "generate_udf_test(\"f\", [{inputs: [\"x\"]}]);";
        assert!(read_test_cases(bad, &|_| true).is_err());
        assert!(read_test_cases(bad, &|n| n != "f").unwrap().is_empty());
    }

    #[test]
    fn a_javascript_udf_has_no_body() {
        let u = read_udf(
            "j",
            "CREATE OR REPLACE FUNCTION ${self()}(a STRING)\nRETURNS FLOAT64\nLANGUAGE js AS r\"\"\"\n return 1;\n\"\"\";",
        )
        .unwrap();
        assert_eq!(u.body, None);
    }
}
