//! Dataform expressions the loader could not evaluate.
//!
//! Each stands in a model's SQL as a placeholder, `__sqlx_token_N__`. `N` is a digest of the
//! expression, so one placeholder means one expression in every model of a project, and two
//! different expressions never look like the same table or value. The placeholder is internal:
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
    let words = expression.split_whitespace().collect::<Vec<_>>().join(" ");
    let digest = digest16(&format!("{words}\0{scope}"));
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
}
