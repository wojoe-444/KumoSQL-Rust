//! Dataform expressions the loader could not evaluate.
//!
//! Each stands in a model's SQL as a placeholder, `__sqlx_token_N__`. `N` is a digest of the
//! exact expression (and of what else decides its value in the file that holds it), so one
//! placeholder means one expression in every model of a project, and two different expressions
//! never look like the same table or value. The placeholder is internal:
//! a report puts the expression back with [`Pipeline::restore_masked`].

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::OnceLock;

use regex::Regex;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::pipeline::Pipeline;
use crate::sqlutil::digest16;

/// The placeholder for `expression`. `scope` is whatever else decides what it expands to in the
/// file that holds it (empty when the text alone does).
pub(crate) fn placeholder(expression: &str, scope: &str) -> String {
    // Whitespace can sit inside a string, so the text is hashed as written. Only line endings are
    // unified: JavaScript reads CRLF as LF, and a checkout may rewrite them.
    let digest = digest16(&format!("{expression}\0{scope}").replace("\r\n", "\n"));
    let number = u64::from_str_radix(&digest[..12], 16).unwrap_or_default();
    // At least four digits, so it never looks like a positional placeholder of the masker.
    format!("__sqlx_token_{}__", number + 1000)
}

fn placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // A printer can quote a placeholder standing alone; the quotes go with it.
    RE.get_or_init(|| {
        Regex::new(r"(?i)`(__sqlx_token_\d+__)`|(__sqlx_token_\d+__)").expect("valid regex")
    })
}

fn placeholders_in(text: &str) -> impl Iterator<Item = String> + '_ {
    placeholder_re().captures_iter(text).filter_map(|c| {
        c.get(1)
            .or_else(|| c.get(2))
            .map(|m| m.as_str().to_ascii_lowercase())
    })
}

/// Every string and object key of `value`.
fn visit_strings(value: &Value, visit: &mut dyn FnMut(&str)) {
    match value {
        Value::String(text) => visit(text),
        Value::Array(items) => items.iter().for_each(|v| visit_strings(v, visit)),
        Value::Object(map) => {
            for (key, v) in map {
                visit(key);
                visit_strings(v, visit);
            }
        }
        _ => {}
    }
}

impl Pipeline {
    /// `text` with each placeholder of this project replaced by the expression it stands for,
    /// as written. Other text, including placeholder-like text of the project's own, is kept.
    pub fn restore_masked_text<'t>(&self, text: &'t str) -> Cow<'t, str> {
        if self.masked_names.is_empty() || !text.to_ascii_lowercase().contains("__sqlx_token_") {
            return Cow::Borrowed(text);
        }
        placeholder_re().replace_all(text, |caps: &regex::Captures<'_>| {
            caps.get(1)
                .or_else(|| caps.get(2))
                .and_then(|m| self.masked_names.get(&m.as_str().to_ascii_lowercase()))
                .cloned()
                .unwrap_or_else(|| caps[0].to_string())
        })
    }

    /// `report` with [`Pipeline::restore_masked_text`] applied to every string and object key.
    pub fn restore_masked<T: Serialize + DeserializeOwned>(&self, report: T) -> T {
        if self.masked_names.is_empty() {
            return report;
        }
        let Ok(mut value) = serde_json::to_value(&report) else {
            return report;
        };
        self.restore_value(&mut value);
        serde_json::from_value(value).unwrap_or(report)
    }

    fn restore_value(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                if let Cow::Owned(restored) = self.restore_masked_text(text) {
                    *text = restored;
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.restore_value(v)),
            Value::Object(map) => {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, mut v)| {
                        self.restore_value(&mut v);
                        (self.restore_masked_text(&key).into_owned(), v)
                    })
                    .collect();
            }
            _ => {}
        }
    }

    /// Restore a finding of a report that has no unknown list of its own: when it names a masked
    /// expression, the finding also lists them under `unresolved_expressions`.
    pub fn restore_masked_finding(&self, mut finding: Value) -> Value {
        let mut found = BTreeSet::new();
        visit_strings(&finding, &mut |text| {
            found.extend(
                placeholders_in(text).filter_map(|token| self.masked_names.get(&token).cloned()),
            );
        });
        if found.is_empty() {
            return finding;
        }
        self.restore_value(&mut finding);
        if let Value::Object(map) = &mut finding {
            map.insert(
                "unresolved_expressions".into(),
                found.into_iter().map(Value::String).collect(),
            );
        }
        finding
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn restores_keys_nested_texts_and_rendered_sql_in_any_case() {
        let expression = "${helpers.source(\"Orders\")}";
        let token = placeholder(expression, "");
        let mut pipeline = Pipeline::default();
        pipeline
            .masked_names
            .insert(token.clone(), expression.to_string());
        let upper = token.to_uppercase();
        let mut report = json!({
            "by_table": { token.clone(): { "notes": [format!("reads {upper}.id")] } },
            "sql": format!("SELECT * FROM `{token}` JOIN `p.{token}` USING (id)"),
            "own": "__sqlx_token_000__",
        });
        report = pipeline.restore_masked(report);
        assert_eq!(
            report,
            json!({
                "by_table": { expression: { "notes": [format!("reads {expression}.id")] } },
                "sql": format!("SELECT * FROM {expression} JOIN `p.{expression}` USING (id)"),
                "own": "__sqlx_token_000__",
            })
        );
    }

    #[test]
    fn a_placeholder_follows_the_expression_and_its_scope() {
        let orders = placeholder("${f(\"orders\")}", "");
        assert_eq!(orders, placeholder("${f(\"orders\")}", ""));
        assert_ne!(orders, placeholder("${f(\"users\")}", ""));
        assert_ne!(orders, placeholder("${f(\"Orders\")}", ""));
        assert_ne!(orders, placeholder("${f(\"orders\")}", "const f = x;"));
        let digits = orders
            .trim_start_matches("__sqlx_token_")
            .trim_end_matches("__");
        assert!(digits.parse::<u64>().unwrap() >= 1000);
    }

    /// The pipeline of a project that holds the given files under `definitions/`.
    fn load(files: &[(&str, &str)]) -> Pipeline {
        let files = files
            .iter()
            .map(|(name, text)| (format!("definitions/{name}"), text.to_string()))
            .chain([(
                "workflow_settings.yaml".to_string(),
                "defaultProject: p\ndefaultDataset: d\n".to_string(),
            )])
            .collect();
        crate::loader::load_from_files_with(&files, &crate::LoadOptions::default()).unwrap()
    }

    /// The one masked expression of each of two models has its own placeholder, and each is
    /// restored as written.
    fn assert_apart(pipeline: &Pipeline, one: &str, other: &str) {
        let tokens = |model: &str| pipeline.models[model].masked_tokens.clone();
        assert_eq!(tokens(one).len(), 1, "{:?}", pipeline.models[one]);
        assert_eq!(tokens(other).len(), 1, "{:?}", pipeline.models[other]);
        assert_ne!(tokens(one), tokens(other), "{one} and {other} read as one");
        for model in [one, other] {
            assert_eq!(
                pipeline.restore_masked_text(&tokens(model)[0]),
                pipeline.models[model].masked_expressions[0]
            );
        }
    }

    #[test]
    fn whitespace_inside_an_expression_tells_tables_apart() {
        let pipeline = load(&[
            ("one.sqlx", "SELECT id FROM ${helpers.source(\"a b\")}\n"),
            ("two.sqlx", "SELECT id FROM ${helpers.source(\"a  b\")}\n"),
        ]);
        assert_apart(&pipeline, "p.d.one", "p.d.two");
    }

    #[test]
    fn line_endings_do_not_change_a_placeholder() {
        let text = "SELECT id FROM ${helpers.source(\n  \"orders\"\n)}\n";
        let windows = text.replace('\n', "\r\n");
        let tokens = |text: &str| {
            load(&[("one.sqlx", text)]).models["p.d.one"]
                .masked_tokens
                .clone()
        };
        assert_eq!(tokens(text), tokens(&windows));
    }

    #[test]
    fn javascript_actions_of_different_files_do_not_share_a_name() {
        let action = |name: &str| {
            format!(
                "const table = helpers.pick(\"{name}\");\n\
                 publish(\"{name}\").query(ctx => `SELECT id FROM ${{table}}`);\n"
            )
        };
        let pipeline = load(&[("one.js", &action("one")), ("two.js", &action("two"))]);
        assert_apart(&pipeline, "p.d.one", "p.d.two");
    }

    #[test]
    fn javascript_actions_of_one_file_do_not_share_a_name() {
        let text = "{\n  const table = helpers.pick(\"a\");\n  \
                    publish(\"one\").query(ctx => `SELECT id FROM ${table}`);\n}\n\
                    {\n  const table = helpers.pick(\"b\");\n  \
                    publish(\"two\").query(ctx => `SELECT id FROM ${table}`);\n}\n";
        let pipeline = load(&[("both.js", text)]);
        assert_apart(&pipeline, "p.d.one", "p.d.two");
    }

    #[test]
    fn an_unchanged_javascript_action_keeps_its_placeholder_in_an_edited_project() {
        let built = (
            "built.js",
            "const table = helpers.pick(\"a\");\n\
             publish(\"built\").query(ctx => `SELECT id FROM ${table}`);\n",
        );
        let base = load(&[built, ("other.sqlx", "SELECT 1 AS id\n")]);
        let head = load(&[built, ("other.sqlx", "SELECT 2 AS id\n")]);
        assert!(!base.models["p.d.built"].masked_tokens.is_empty());
        assert_eq!(base.models["p.d.built"].sql, head.models["p.d.built"].sql);
        assert_eq!(
            base.models["p.d.built"].masked_tokens,
            head.models["p.d.built"].masked_tokens
        );
    }

    #[test]
    fn a_name_bound_by_any_statement_of_a_js_block_is_the_files_own() {
        for binding in [
            "const { table } = helpers.pick(\"NAME\");",
            "const [table] = helpers.pick(\"NAME\");",
            "const first = 1, table = helpers.pick(\"NAME\");",
            "let other;\n  table = helpers.pick(\"NAME\");",
        ] {
            let action = |name: &str| {
                format!(
                    "js {{\n  {}\n}}\nSELECT id FROM ${{table}}\n",
                    binding.replace("NAME", name)
                )
            };
            let pipeline = load(&[("one.sqlx", &action("a")), ("two.sqlx", &action("b"))]);
            assert_apart(&pipeline, "p.d.one", "p.d.two");
        }
    }

    #[test]
    fn a_js_block_that_only_calls_an_include_leaves_its_tables_shared() {
        let pipeline = load(&[
            (
                "one.sqlx",
                "js {\n  const day = helpers.today();\n}\n\
                 SELECT id FROM ${helpers.source(\"orders\")}\n",
            ),
            ("two.sqlx", "SELECT id FROM ${helpers.source(\"orders\")}\n"),
        ]);
        assert_eq!(
            pipeline.models["p.d.one"].masked_tokens,
            pipeline.models["p.d.two"].masked_tokens
        );
    }
}
