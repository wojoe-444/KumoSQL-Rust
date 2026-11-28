//! Dataform `${...}` interpolations: resolved where their value is known, masked otherwise.
//!
//! [`render`] walks the `${...}` of a SQLX body (never those inside `--` or `/* */` comments,
//! which Dataform leaves as text) and replaces:
//!
//! * `${ref("t")}`, `${ref("ds", "t")}`, `${ref("p", "ds", "t")}`, `${ref({schema, name})}` and
//!   `${resolve(...)}` with the table they name (see [`RefResolver`]); a `ref` is a dependency;
//! * `${self()}` with the action's own table;
//! * `${when(incremental(), "a", "b")}` and `${incremental() ? "a" : "b"}` with the branch of the
//!   run being rendered: the full-refresh variant takes `b` (or nothing), the incremental variant
//!   takes `a`, whose text is kept in [`Rendered::incremental_conditions`].
//!
//! Anything else is left as written; the loader masks it with [`kumosql_sql::mask_sqlx`] so the
//! SQL still parses, and keeps the original in the model's `masked_expressions`.

use std::collections::{BTreeMap, HashMap};

use kumosql_sql::js::{parse_lenient, JsValue};
use kumosql_sql::sqlx::sql_comment_spans;

use crate::types::Target;

/// What resolving one SQL body gave.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rendered {
    pub sql: String,
    /// Tables `ref()` named (dependencies), in order.
    pub refs: Vec<Target>,
    /// Tables `resolve()` named (not dependencies).
    pub resolved: Vec<Target>,
    /// Problems: `(code, message)` (`unsupported_ref`, `missing_ref`).
    pub problems: Vec<(String, String)>,
    /// Whether the body has an incremental branch.
    pub has_incremental: bool,
    /// The SQL of incremental branches, as rendered.
    pub incremental_conditions: Vec<String>,
}

/// How `ref()` arguments find their table.
#[derive(Debug, Clone, Default)]
pub struct RefResolver {
    /// Actions and declarations by name as the config wrote it.
    pub known: HashMap<String, Vec<Target>>,
    /// The coordinates a ref names an action by (before project prefixes/suffixes).
    pub logical: HashMap<Target, Target>,
    pub default_database: String,
    pub default_schema: String,
    /// JavaScript or computed names leave names that a ref may mean but no listing has.
    pub names_may_be_missing: bool,
    /// The project's `vars`.
    pub vars: BTreeMap<String, String>,
}

impl RefResolver {
    fn coordinates(&self, target: &Target) -> Target {
        self.logical
            .get(target)
            .cloned()
            .unwrap_or_else(|| target.clone())
    }

    fn candidates(&self, name: &str, schema: Option<&str>, database: Option<&str>) -> Vec<Target> {
        self.known
            .get(name)
            .into_iter()
            .flatten()
            .filter(|t| {
                let c = self.coordinates(t);
                schema.map_or(true, |s| c.schema == s) && database.map_or(true, |d| c.database == d)
            })
            .cloned()
            .collect()
    }

    /// Whether the project defines this target.
    pub fn is_known(&self, target: &Target) -> bool {
        self.known.values().any(|ts| ts.contains(target))
    }

    fn by_parts(
        &self,
        name: &str,
        schema: Option<&str>,
        database: Option<&str>,
    ) -> Result<Target, String> {
        let found = self.candidates(name, schema, database);
        if found.len() == 1 {
            return Ok(found[0].clone());
        }
        if found.len() > 1 {
            return Err("ref() names several tables; it was left unresolved".into());
        }
        if self.names_may_be_missing && schema.is_none() {
            return Err(
                "ref() names a table that a declaration may define; it was left unresolved".into(),
            );
        }
        Ok(Target::new(
            database.unwrap_or(&self.default_database),
            schema.unwrap_or(&self.default_schema),
            name,
        ))
    }

    /// The table a `ref()`/`resolve()` call's argument text names.
    pub fn resolve_args(&self, args: &str) -> Result<Target, String> {
        let trimmed = args.trim();
        if trimmed.starts_with('{') {
            let Some((JsValue::Object(map), _)) = parse_lenient(trimmed, 0) else {
                return Err("ref() has a computed argument, so the table it names is not known; it was left unresolved".into());
            };
            let field = |keys: &[&str]| -> Result<Option<String>, String> {
                for key in keys {
                    match map.get(*key) {
                        None => continue,
                        Some(JsValue::String(s)) => return Ok(Some(s.clone())),
                        Some(JsValue::Expression(e)) => {
                            if let Some(v) = self.project_value(e, key) {
                                return Ok(Some(v));
                            }
                            return Err(format!("ref() has a computed {key}, so the table it names is not known; it was left unresolved"));
                        }
                        Some(_) => {
                            return Err(format!(
                                "ref() has a computed {key}; it was left unresolved"
                            ))
                        }
                    }
                }
                Ok(None)
            };
            let name = field(&["name"])?.ok_or_else(|| "ref() names no table".to_string())?;
            let schema = field(&["schema", "dataset"])?;
            let database = field(&["database", "project"])?;
            return self.by_parts(&name, schema.as_deref(), database.as_deref());
        }
        let parts = split_args(trimmed);
        let mut values = Vec::new();
        for part in &parts {
            match plain_string(part) {
                Some(v) => values.push(v),
                None => {
                    return Err("ref() has a computed argument, so the table it names is not known; it was left unresolved".into())
                }
            }
        }
        match values.as_slice() {
            [name] => self.by_parts(name, None, None),
            [schema, name] => self.by_parts(name, Some(schema), None),
            [database, schema, name, ..] => {
                let found = self.candidates(name, Some(schema), Some(database));
                Ok(found
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| Target::new(database.clone(), schema.clone(), name.clone())))
            }
            [] => Err("unsupported ref() arguments".into()),
        }
    }

    /// `dataform.projectConfig.defaultSchema`, `...defaultDatabase` or `...vars.NAME`.
    pub fn project_value(&self, expression: &str, key: &str) -> Option<String> {
        let compact: String = expression.chars().filter(|c| !c.is_whitespace()).collect();
        let rest = compact.strip_prefix("dataform.projectConfig.")?;
        if let Some(var) = rest.strip_prefix("vars.") {
            return self.vars.get(var).cloned();
        }
        match (rest, key) {
            ("defaultSchema" | "defaultDataset", "schema" | "dataset")
                if !self.default_schema.is_empty() =>
            {
                Some(self.default_schema.clone())
            }
            ("defaultDatabase" | "defaultProject", "database" | "project")
                if !self.default_database.is_empty() =>
            {
                Some(self.default_database.clone())
            }
            _ => None,
        }
    }
}

/// A JS string literal (`'x'`, `"x"`, or a template without `${`).
pub fn plain_string(text: &str) -> Option<String> {
    let (value, quote) = string_literal(text)?;
    if quote == '`' && value.contains("${") {
        return None;
    }
    Some(value)
}

/// A JS string or template literal spanning all of `text`: `(content, quote)`. Escapes `\'`, `\"`,
/// `` \` ``, `\\`, `\n` and `\t` are decoded in quoted strings; a template keeps its text.
pub fn string_literal(text: &str) -> Option<(String, char)> {
    let text = text.trim();
    let quote = text.chars().next()?;
    if !matches!(quote, '\'' | '"' | '`') || text.len() < 2 || !text.ends_with(quote) {
        return None;
    }
    let end = skip_string(text, 0)?;
    if end != text.len() {
        return None;
    }
    let inner = &text[1..text.len() - 1];
    if quote == '`' {
        return Some((inner.to_string(), quote));
    }
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    Some((out, quote))
}

/// The end (exclusive) of the JS string starting at `start`; a template's `${...}` are skipped.
pub fn skip_string(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = *bytes.get(start)?;
    let mut i = start + 1;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'\\' {
            i += 2;
            continue;
        }
        if quote == b'`' && c == b'$' && bytes.get(i + 1) == Some(&b'{') {
            i = interpolation_end(text, i)? + 1;
            continue;
        }
        if c == quote {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// The index of the `}` closing the `${` at `start`.
pub fn interpolation_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i = skip_string(text, i)?;
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let close = text[i + 2..].find("*/")?;
                i += close + 4;
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The end (exclusive) of the bracketed group opening at `start` (`(`, `[` or `{`).
pub fn group_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i = skip_string(text, i)?;
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Arguments split on top-level commas, trimmed.
pub fn split_args(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i = skip_string(text, i).unwrap_or(bytes.len());
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                parts.push(text[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let last = text[start..].trim();
    if !last.is_empty() {
        parts.push(last.to_string());
    }
    parts
}

fn strip_ctx(body: &str) -> &str {
    let body = body.trim();
    body.strip_prefix("ctx.").unwrap_or(body)
}

/// `name(args)` spanning the whole body: `(name, args)`.
fn whole_call<'a>(body: &'a str, names: &[&'static str]) -> Option<(&'static str, &'a str)> {
    let body = strip_ctx(body);
    for name in names {
        let Some(rest) = body.strip_prefix(name) else {
            continue;
        };
        let open = rest.len() - rest.trim_start().len();
        if !rest[open..].starts_with('(') {
            continue;
        }
        let offset = name.len() + open;
        let end = group_end(body, offset)?;
        if end == body.len() {
            return Some((name, &body[offset + 1..end - 1]));
        }
    }
    None
}

fn is_incremental_call(text: &str) -> Option<bool> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    match compact.as_str() {
        "incremental()" | "ctx.incremental()" => Some(true),
        "!incremental()" | "!ctx.incremental()" => Some(false),
        _ => None,
    }
}

/// Resolve the interpolations of `sql` for one run (`incremental` or full refresh).
pub fn render(sql: &str, resolver: &RefResolver, own: &Target, incremental: bool) -> Rendered {
    let mut out = Rendered::default();
    out.sql = render_into(sql, resolver, own, incremental, &mut out, true);
    out
}

fn render_into(
    sql: &str,
    resolver: &RefResolver,
    own: &Target,
    incremental: bool,
    out: &mut Rendered,
    sql_text: bool,
) -> String {
    let comments = if sql_text {
        sql_comment_spans(sql)
    } else {
        Vec::new()
    };
    let in_comment = |at: usize| comments.iter().any(|(s, e)| at >= *s && at < *e);
    let mut result = String::with_capacity(sql.len());
    let mut cursor = 0;
    let mut search = 0;
    while let Some(found) = sql[search..].find("${") {
        let at = search + found;
        if in_comment(at) {
            search = at + 2;
            continue;
        }
        let Some(end) = interpolation_end(sql, at) else {
            break;
        };
        let original = &sql[at..=end];
        let body = &sql[at + 2..end];
        result.push_str(&sql[cursor..at]);
        result.push_str(&replace(body, original, resolver, own, incremental, out));
        cursor = end + 1;
        search = cursor;
    }
    result.push_str(&sql[cursor..]);
    result
}

fn branch_text(
    arg: Option<&String>,
    resolver: &RefResolver,
    own: &Target,
    incremental: bool,
    out: &mut Rendered,
) -> Option<String> {
    let Some(arg) = arg else {
        return Some(String::new());
    };
    let (value, quote) = string_literal(arg)?;
    Some(if quote == '`' {
        render_into(&value, resolver, own, incremental, out, false)
    } else {
        value
    })
}

fn replace(
    body: &str,
    original: &str,
    resolver: &RefResolver,
    own: &Target,
    incremental: bool,
    out: &mut Rendered,
) -> String {
    if let Some((name, args)) = whole_call(body, &["ref", "resolve", "self", "when"]) {
        match name {
            "self" if args.trim().is_empty() => return own.sql(),
            "ref" | "resolve" => match resolver.resolve_args(args) {
                Ok(target) => {
                    if !resolver.is_known(&target) && !resolver.known.is_empty() {
                        let spelled: Vec<&String> = resolver
                            .known
                            .keys()
                            .filter(|k| k.eq_ignore_ascii_case(&target.name) && **k != target.name)
                            .collect();
                        let hint = spelled
                            .first()
                            .map(|s| {
                                format!("; the action is named {s:?} (names are case-sensitive)")
                            })
                            .unwrap_or_default();
                        out.problems.push((
                            "missing_ref".into(),
                            format!(
                                "{name}() names {:?}, which no action or declaration of the project defines, so Dataform rejects the project{hint}",
                                target.name
                            ),
                        ));
                    }
                    let sql = target.sql();
                    if name == "ref" {
                        if !out.refs.contains(&target) {
                            out.refs.push(target);
                        }
                    } else if !out.resolved.contains(&target) {
                        out.resolved.push(target);
                    }
                    return sql;
                }
                Err(message) => {
                    out.problems.push(("unsupported_ref".into(), message));
                    return original.to_string();
                }
            },
            "when" => {
                let parts = split_args(args);
                if let Some(when_true) = parts.first().and_then(|c| is_incremental_call(c)) {
                    out.has_incremental = true;
                    let (on_incremental, on_full) = if when_true {
                        (parts.get(1), parts.get(2))
                    } else {
                        (parts.get(2), parts.get(1))
                    };
                    let chosen = if incremental { on_incremental } else { on_full };
                    if let Some(text) = branch_text(chosen, resolver, own, incremental, out) {
                        if incremental && !text.trim().is_empty() {
                            out.incremental_conditions.push(text.trim().to_string());
                        }
                        return text;
                    }
                }
            }
            _ => {}
        }
    }
    // `incremental() ? a : b`
    let trimmed = body.trim();
    if let Some(question) = top_level_find(trimmed, b'?') {
        if let Some(when_true) = is_incremental_call(&trimmed[..question]) {
            let rest = &trimmed[question + 1..];
            if let Some(colon) = top_level_find(rest, b':') {
                out.has_incremental = true;
                let a = rest[..colon].trim().to_string();
                let b = rest[colon + 1..].trim().to_string();
                let (on_incremental, on_full) = if when_true { (a, b) } else { (b, a) };
                let chosen = if incremental { on_incremental } else { on_full };
                if let Some(text) = branch_text(Some(&chosen), resolver, own, incremental, out) {
                    if incremental && !text.trim().is_empty() {
                        out.incremental_conditions.push(text.trim().to_string());
                    }
                    return text;
                }
            }
        }
    }
    original.to_string()
}

fn top_level_find(text: &str, wanted: u8) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i = skip_string(text, i)?;
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            c if c == wanted && depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// `sql` with each `${` inside a `--` or `/* */` comment written `$ {`: Dataform leaves those as text.
pub fn defuse_comment_templates(sql: &str) -> String {
    if !sql.contains("${") {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut cursor = 0;
    for (start, end) in sql_comment_spans(sql) {
        out.push_str(&sql[cursor..start]);
        out.push_str(&sql[start..end].replace("${", "$ {"));
        cursor = end;
    }
    out.push_str(&sql[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver() -> RefResolver {
        let mut known = HashMap::new();
        known.insert(
            "orders".to_string(),
            vec![Target::new("p", "staging", "orders")],
        );
        known.insert(
            "users".to_string(),
            vec![
                Target::new("p", "a", "users"),
                Target::new("p", "b", "users"),
            ],
        );
        RefResolver {
            known,
            default_database: "p".into(),
            default_schema: "core".into(),
            ..RefResolver::default()
        }
    }

    #[test]
    fn resolves_refs_in_every_form() {
        let r = resolver();
        assert_eq!(
            r.resolve_args("\"orders\"").unwrap(),
            Target::new("p", "staging", "orders")
        );
        assert_eq!(
            r.resolve_args("'b', 'users'").unwrap(),
            Target::new("p", "b", "users")
        );
        assert!(r.resolve_args("'users'").is_err());
        assert_eq!(
            r.resolve_args("'x', 'y', 'z'").unwrap(),
            Target::new("x", "y", "z")
        );
        assert_eq!(
            r.resolve_args("{schema: 'a', name: 'users'}").unwrap(),
            Target::new("p", "a", "users")
        );
        assert_eq!(
            r.resolve_args("'new_one'").unwrap(),
            Target::new("p", "core", "new_one")
        );
        assert!(r.resolve_args("name").is_err());
    }

    #[test]
    fn renders_self_ref_and_incremental() {
        let r = resolver();
        let own = Target::new("p", "core", "daily");
        let sql = "SELECT * FROM ${ref('orders')} -- ${ref('nope')}\n${when(incremental(), `WHERE ts > (SELECT MAX(ts) FROM ${self()})`)}";
        let full = render(sql, &r, &own, false);
        assert_eq!(
            full.sql,
            "SELECT * FROM `p.staging.orders` -- ${ref('nope')}\n"
        );
        assert_eq!(full.refs, vec![Target::new("p", "staging", "orders")]);
        assert!(full.has_incremental);
        let inc = render(sql, &r, &own, true);
        assert!(inc
            .sql
            .ends_with("WHERE ts > (SELECT MAX(ts) FROM `p.core.daily`)"));
        assert_eq!(inc.incremental_conditions.len(), 1);
        let ternary = render("${incremental() ? \"a\" : \"b\"}", &r, &own, false);
        assert_eq!(ternary.sql, "b");
        let other = render("SELECT ${constants.x} FROM t", &r, &own, false);
        assert_eq!(other.sql, "SELECT ${constants.x} FROM t");
    }

    #[test]
    fn missing_refs_are_problems() {
        let r = resolver();
        let rendered = render(
            "SELECT 1 FROM ${ref('Orders2')}",
            &r,
            &Target::default(),
            false,
        );
        assert_eq!(rendered.problems[0].0, "missing_ref");
        let rendered = render(
            "SELECT 1 FROM ${ref(someVar)}",
            &r,
            &Target::default(),
            false,
        );
        assert_eq!(rendered.problems[0].0, "unsupported_ref");
        assert_eq!(rendered.sql, "SELECT 1 FROM ${ref(someVar)}");
    }

    #[test]
    fn helpers() {
        assert_eq!(
            split_args("'a', f(1, 2), {x: [1, 2]}"),
            ["'a'", "f(1, 2)", "{x: [1, 2]}"]
        );
        assert_eq!(string_literal(r#""a\"b""#), Some(("a\"b".to_string(), '"')));
        assert_eq!(plain_string("`a${x}`"), None);
        assert_eq!(
            defuse_comment_templates("a -- ${x}\n${y}"),
            "a -- $ {x}\n${y}"
        );
    }
}
