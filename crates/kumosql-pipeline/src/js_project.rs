//! Actions and declarations written in Dataform JavaScript, read without running it.
//!
//! Mirrors `js_declared_targets` and `js_published_assets` of `kumosql.pipeline_loading`. A file
//! under `definitions/` may call:
//!
//! * `declare({database, schema, name, ...})`: a source the project reads;
//! * `publish("name", {config}).query(ctx => \`...\`)`: a table, view or incremental table;
//! * `assert("name", query)` / `assert("name").query(...)`: an assertion;
//! * `operate("name", queries)` / `operate("name").queries(...)`: an operation.
//!
//! Chained `.config({...})`, `.type(...)`, `.schema(...)`, `.database(...)`, `.tags(...)`,
//! `.dependencies(...)`, `.preOps(...)`, `.postOps(...)`, `.disabled()` and `.columns({...})` are
//! read. A call inside `[..].forEach(x => ...)` or `for (const x of [..])` over a literal (or a
//! constant, or an `includes/` module member) is read once per item. Anything computed — a name
//! from a variable, a config from a call — makes the reading incomplete, never guessed.

use std::collections::BTreeSet;
use std::sync::OnceLock;

use indexmap::IndexMap;
use kumosql_sql::js::{
    local_constants, parse_lenient, required_bindings, source_items, strip_comments, substitute,
    JsValue,
};
use regex::Regex;

use crate::templates::{group_end, split_args, string_literal};

/// One JS call that defines something.
#[derive(Debug, Clone, PartialEq)]
pub struct JsAction {
    /// `declare`, `publish`, `assert` or `operate`.
    pub function: String,
    /// The action name (a `declare` has it in its config).
    pub name: String,
    /// The config object, merged with what chained calls set.
    pub config: IndexMap<String, JsValue>,
    /// The SQL text (template literals kept as written, `${...}` included).
    pub query: String,
    pub pre_ops: Vec<String>,
    pub post_ops: Vec<String>,
}

/// Everything read from one JS file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JsReading {
    pub actions: Vec<JsAction>,
    /// False when some call could not be read without running the code.
    pub complete: bool,
    /// Actions kept under a name that the file uses again, so more may be set on them than the
    /// call shows, or that have no query at the call.
    pub detached: BTreeSet<String>,
}

fn call_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(declare|publish|assert|operate)\s*\(").expect("valid regex"))
}

fn loop_res() -> &'static [Regex; 2] {
    static RE: OnceLock<[Regex; 2]> = OnceLock::new();
    RE.get_or_init(|| {
        [
            Regex::new(r"([A-Za-z_$][\w$.]*|\[[^\]]*\])\s*\.forEach\s*\(\s*(?:\(\s*([A-Za-z_$][\w$]*)[^)]*\)\s*=>|([A-Za-z_$][\w$]*)\s*=>|function\s*[\w$]*\s*\(\s*([A-Za-z_$][\w$]*)[^)]*\))").expect("valid regex"),
            Regex::new(r"\bfor\s*\(\s*(?:const|let|var)\s+([A-Za-z_$][\w$]*)\s+of\s+([^)]+)\)").expect("valid regex"),
        ]
    })
}

/// The text a query argument stands for: a string/template, an arrow function or a function
/// returning one. `None` when computed.
pub fn query_text(argument: &str) -> Option<String> {
    let arg = argument.trim();
    if let Some((value, _)) = string_literal(arg) {
        return Some(value);
    }
    static ARROW: OnceLock<Regex> = OnceLock::new();
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static FUNCTION: OnceLock<Regex> = OnceLock::new();
    let arrow = ARROW.get_or_init(|| {
        Regex::new(r"(?s)^(?:async\s+)?(?:\(\s*[\w$]*\s*\)|[\w$]+)\s*=>\s*(.*)$")
            .expect("valid regex")
    });
    let block =
        BLOCK.get_or_init(|| Regex::new(r"(?s)^\{\s*return\s+(.*?);?\s*\}$").expect("valid regex"));
    let function = FUNCTION.get_or_init(|| {
        Regex::new(r"(?s)^function\s*[\w$]*\s*\(\s*[\w$]*\s*\)\s*\{\s*return\s+(.*?);?\s*\}$")
            .expect("valid regex")
    });
    if let Some(caps) = arrow.captures(arg) {
        let body = caps[1].trim();
        if let Some(inner) = block.captures(body) {
            return string_literal(inner[1].trim()).map(|(v, _)| v);
        }
        return string_literal(body).map(|(v, _)| v);
    }
    if let Some(caps) = function.captures(arg) {
        return string_literal(caps[1].trim()).map(|(v, _)| v);
    }
    None
}

/// Statements of an `operate`/`preOps`/`postOps` argument: a string, an array of strings or a
/// function returning one of those.
fn statements(argument: &str) -> Option<Vec<String>> {
    let arg = argument.trim();
    if arg.starts_with('[') {
        let inner = &arg[1..arg.len().saturating_sub(1)];
        return split_args(inner).iter().map(|s| query_text(s)).collect();
    }
    static ARROW: OnceLock<Regex> = OnceLock::new();
    let arrow = ARROW.get_or_init(|| {
        Regex::new(r"(?s)^(?:\(\s*[\w$]*\s*\)|[\w$]+)\s*=>\s*(\[.*\])$").expect("valid regex")
    });
    if let Some(caps) = arrow.captures(arg) {
        return statements(&caps[1]);
    }
    query_text(arg).map(|q| vec![q])
}

fn preceded_by_member(text: &str, at: usize) -> bool {
    text[..at]
        .chars()
        .next_back()
        .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$' || c == '.')
}

struct Call {
    function: String,
    start: usize,
    args: Vec<String>,
    chain: Vec<(String, Vec<String>)>,
}

fn read_calls(text: &str) -> Vec<Call> {
    let mut calls = Vec::new();
    for caps in call_re().captures_iter(text) {
        let whole = caps.get(0).expect("match");
        if preceded_by_member(text, whole.start()) {
            continue;
        }
        let open = whole.end() - 1;
        let Some(end) = group_end(text, open) else {
            continue;
        };
        let args = split_args(&text[open + 1..end - 1]);
        let mut chain = Vec::new();
        let mut cursor = end;
        loop {
            let rest = &text[cursor..];
            let trimmed = rest.trim_start();
            let skipped = rest.len() - trimmed.len();
            let Some(after_dot) = trimmed.strip_prefix('.') else {
                break;
            };
            let name_len = after_dot
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                .unwrap_or(after_dot.len());
            if name_len == 0 {
                break;
            }
            let method = &after_dot[..name_len];
            let after_name = &after_dot[name_len..];
            let ws = after_name.len() - after_name.trim_start().len();
            let open_at = cursor + skipped + 1 + name_len + ws;
            if !text[open_at..].starts_with('(') {
                break;
            }
            let Some(close) = group_end(text, open_at) else {
                break;
            };
            chain.push((
                method.to_string(),
                split_args(&text[open_at + 1..close - 1]),
            ));
            cursor = close;
        }
        calls.push(Call {
            function: caps[1].to_string(),
            start: whole.start(),
            args,
            chain,
        });
    }
    calls
}

fn object(text: &str) -> Option<IndexMap<String, JsValue>> {
    match parse_lenient(text.trim(), 0) {
        Some((JsValue::Object(map), end)) if text.trim()[end..].trim().is_empty() => Some(map),
        _ => None,
    }
}

fn to_action(call: &Call) -> Option<JsAction> {
    let mut action = JsAction {
        function: call.function.clone(),
        name: String::new(),
        config: IndexMap::new(),
        query: String::new(),
        pre_ops: Vec::new(),
        post_ops: Vec::new(),
    };
    match call.function.as_str() {
        "declare" => {
            action.config = object(call.args.first()?)?;
            action.name = action.config.get("name")?.as_str()?.to_string();
        }
        _ => {
            action.name = crate::templates::plain_string(call.args.first()?)?;
            if let Some(second) = call.args.get(1) {
                if second.trim_start().starts_with('{') {
                    action.config = object(second)?;
                } else if call.function == "operate" {
                    action.query = statements(second)?.join(";\n");
                } else {
                    action.query = query_text(second)?;
                }
            }
        }
    }
    for (method, args) in &call.chain {
        let first = args.first().map(String::as_str).unwrap_or("");
        match method.as_str() {
            "query" => action.query = query_text(first)?,
            "queries" => action.query = statements(first)?.join(";\n"),
            "config" => {
                for (k, v) in object(first)? {
                    action.config.insert(k, v);
                }
            }
            "preOps" => action.pre_ops.extend(statements(first)?),
            "postOps" => action.post_ops.extend(statements(first)?),
            "type" | "schema" | "database" | "description" => {
                let value = crate::templates::plain_string(first)?;
                action.config.insert(method.clone(), JsValue::String(value));
            }
            "tags" | "dependencies" | "uniqueKey" | "assertions" | "bigquery" => {
                let (value, _) = parse_lenient(first.trim(), 0)?;
                action.config.insert(method.clone(), value);
            }
            "disabled" => {
                let value = if first.trim().is_empty() {
                    JsValue::Bool(true)
                } else {
                    parse_lenient(first.trim(), 0)?.0
                };
                action.config.insert("disabled".into(), value);
            }
            "columns" => {
                let (value, _) = parse_lenient(first.trim(), 0)?;
                action.config.insert("columns".into(), value);
            }
            "hasOutput" => {
                action
                    .config
                    .insert("hasOutput".into(), JsValue::Bool(true));
            }
            _ => {}
        }
    }
    Some(action)
}

/// Read the actions one JS file defines. `scope` holds what loops may range over (local
/// constants, required modules and `includes/` modules by name).
pub fn read_js(
    text: &str,
    path: &str,
    modules: &IndexMap<String, IndexMap<String, JsValue>>,
) -> JsReading {
    let stripped = strip_comments(text);
    let mut scope: IndexMap<String, JsValue> = local_constants(&stripped);
    for (k, v) in required_bindings(&stripped, path, modules) {
        scope.insert(k, v);
    }
    for (name, members) in modules {
        let stem = name.rsplit('/').next().unwrap_or(name).to_string();
        scope.entry(stem).or_insert_with(|| {
            JsValue::Object(
                members
                    .iter()
                    .filter(|(k, _)| !k.is_empty())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            )
        });
    }
    // loops: (region start, region end, variable, items)
    let mut loops: Vec<(usize, usize, String, Option<Vec<JsValue>>)> = Vec::new();
    let [for_each, for_of] = loop_res();
    for caps in for_each.captures_iter(&stripped) {
        let whole = caps.get(0).expect("match");
        let variable = caps
            .get(2)
            .or(caps.get(3))
            .or(caps.get(4))
            .map_or("", |m| m.as_str())
            .to_string();
        let open = stripped[..whole.end()]
            .rfind("forEach")
            .map(|i| i + "forEach".len())
            .unwrap_or(whole.end());
        let open = open + stripped[open..].find('(').unwrap_or(0);
        let end = group_end(&stripped, open).unwrap_or(stripped.len());
        loops.push((whole.end(), end, variable, source_items(&caps[1], &scope)));
    }
    for caps in for_of.captures_iter(&stripped) {
        let whole = caps.get(0).expect("match");
        let after = &stripped[whole.end()..];
        let skip = after.len() - after.trim_start().len();
        let body_start = whole.end() + skip;
        let end = if stripped[body_start..].starts_with('{') {
            group_end(&stripped, body_start).unwrap_or(stripped.len())
        } else {
            body_start
                + stripped[body_start..]
                    .find(';')
                    .map_or(stripped.len() - body_start, |i| i + 1)
        };
        loops.push((
            whole.end(),
            end,
            caps[1].to_string(),
            source_items(&caps[2], &scope),
        ));
    }
    let mut reading = JsReading {
        actions: Vec::new(),
        complete: true,
        detached: BTreeSet::new(),
    };
    for call in read_calls(&stripped) {
        let inside: Vec<&(usize, usize, String, Option<Vec<JsValue>>)> = loops
            .iter()
            .filter(|(s, e, _, _)| call.start >= *s && call.start < *e)
            .collect();
        let first = reading.actions.len();
        let kept = kept_for_later(&stripped, call.start);
        match inside.last() {
            None => match to_action(&call) {
                Some(action) => reading.actions.push(action),
                None => reading.complete = false,
            },
            Some((_, _, variable, items)) => {
                let Some(items) = items else {
                    reading.complete = false;
                    continue;
                };
                let call_end = call_text_end(&stripped, &call);
                let call_text = &stripped[call.start..call_end];
                for item in items {
                    let templated = substitute_template_variable(call_text, variable, item);
                    let substituted = if templated.contains(variable.as_str()) {
                        match substitute(&templated, variable, item) {
                            Some(s) => s,
                            None => {
                                reading.complete = false;
                                continue;
                            }
                        }
                    } else {
                        templated
                    };
                    match read_calls(&substituted).first().and_then(to_action) {
                        Some(action) => reading.actions.push(action),
                        None => reading.complete = false,
                    }
                }
            }
        }
        for action in &reading.actions[first..] {
            if action.function != "declare" && (kept || action.query.is_empty()) {
                reading.detached.insert(action.name.clone());
            }
        }
    }
    reading
}

/// Whether the call that starts at `start` is assigned to a name the file mentions again.
fn kept_for_later(text: &str, start: usize) -> bool {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let Some(target) = text[..start].trim_end().strip_suffix('=') else {
        return false;
    };
    let target = target.trim_end();
    let name = &target[target.trim_end_matches(word).len()..];
    // a member (`tables.a = publish(...)`) can be reached in too many ways to follow
    name.is_empty()
        || target[..target.len() - name.len()].ends_with('.')
        || text.split(|c| !word(c)).filter(|w| *w == name).count() > 1
}

/// `${variable}` inside template literals of a substituted call (`substitute` leaves templates).
fn substitute_template_variable(text: &str, variable: &str, item: &JsValue) -> String {
    match item.as_str() {
        Some(value) => text.replace(&format!("${{{variable}}}"), value),
        None => text.to_string(),
    }
}

fn call_text_end(text: &str, call: &Call) -> usize {
    let open = text[call.start..]
        .find('(')
        .map_or(call.start, |i| call.start + i);
    let mut end = group_end(text, open).unwrap_or(text.len());
    for _ in &call.chain {
        let rest = &text[end..];
        let Some(dot) = rest.find('.') else { break };
        let Some(paren) = rest[dot..].find('(') else {
            break;
        };
        end = group_end(text, end + dot + paren).unwrap_or(text.len());
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_declare_publish_assert_operate() {
        let text = r#"
            // a comment with publish("nope")
            declare({ database: "raw", schema: "shop", name: "orders" });
            publish("daily", { type: "incremental", schema: "core", tags: ["d"] })
              .query(ctx => `SELECT * FROM ${ctx.ref("orders")}`)
              .preOps(["DELETE FROM x WHERE TRUE"]);
            assert("no_nulls").query("SELECT * FROM t WHERE id IS NULL");
            operate("cleanup", ["DROP TABLE IF EXISTS a", "DROP TABLE IF EXISTS b"]);
            obj.publish("member_call");
        "#;
        let reading = read_js(text, "definitions/x.js", &IndexMap::new());
        assert!(reading.complete);
        let names: Vec<&str> = reading.actions.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["orders", "daily", "no_nulls", "cleanup"]);
        let daily = &reading.actions[1];
        assert_eq!(daily.config["type"], JsValue::String("incremental".into()));
        assert!(daily.query.contains("${ctx.ref(\"orders\")}"));
        assert_eq!(daily.pre_ops.len(), 1);
        assert!(reading.actions[3].query.contains(";\n"));
    }

    #[test]
    fn expands_literal_loops_and_flags_computed() {
        let text = r#"
            const countries = ["us", "de"];
            countries.forEach(country => {
              publish(`sales_${country}`, { schema: "geo" }).query(`SELECT * FROM t WHERE c = '${country}'`);
            });
            publish(someName).query("SELECT 1");
        "#;
        let reading = read_js(text, "definitions/x.js", &IndexMap::new());
        let names: Vec<&str> = reading.actions.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["sales_us", "sales_de"]);
        assert!(reading.actions[1].query.contains("'de'"));
        assert!(!reading.complete);
    }

    #[test]
    fn query_text_forms() {
        assert_eq!(query_text("`SELECT 1`").unwrap(), "SELECT 1");
        assert_eq!(query_text("(ctx) => \"SELECT 2\"").unwrap(), "SELECT 2");
        assert_eq!(
            query_text("ctx => { return `SELECT 3`; }").unwrap(),
            "SELECT 3"
        );
        assert_eq!(
            query_text("function (ctx) { return 'SELECT 4'; }").unwrap(),
            "SELECT 4"
        );
        assert!(query_text("build()").is_none());
    }
}
