//! The project's convention file: the rules a new model's config must follow.
//!
//! A convention file is a small YAML document, named by the `conventions` key of `kumosql.yaml`
//! (or `--conventions` of `shared-models`). Every key is optional:
//!
//! ```yaml
//! name_prefix: int_            # prepended to a proposed model name
//! naming_pattern: "^(stg|int|fct)_[a-z0-9_]+$"   # a regular expression every new name must match
//! required_tags: [reporting]   # tags every new model must carry
//! require_description: true    # a new model needs a description
//! schemas:                     # name prefix -> the schema a model with that prefix lives in
//!   int_: analytics_int
//! ```
//!
//! [`lint`] checks one model's identity against these rules and returns the violations; it reads
//! no file and runs no query. The file is read once, locally, and never written.

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// The most bytes read from a convention file.
pub const MAX_CONVENTION_BYTES: usize = 256 * 1024;

/// The rules of a convention file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conventions {
    /// Prepended to a proposed model name.
    #[serde(default)]
    pub name_prefix: Option<String>,
    /// A regular expression (unanchored unless it says so) every new model name must match.
    #[serde(default)]
    pub naming_pattern: Option<String>,
    /// Tags every new model must carry.
    #[serde(default)]
    pub required_tags: Vec<String>,
    /// Whether a new model needs a description.
    #[serde(default)]
    pub require_description: bool,
    /// Name prefix to the schema a model with that prefix must live in.
    #[serde(default)]
    pub schemas: BTreeMap<String, String>,
    /// The column (`column` or `table.column`) generated cubes are partitioned on, when their
    /// grain has it (`cube-plan --emit-sqlx`).
    #[serde(default)]
    pub partition_by: Option<String>,
    /// The columns (`column` or `table.column`) generated cubes are clustered on, in order, when
    /// their grain has them; at most four are used.
    #[serde(default)]
    pub cluster_by: Vec<String>,
}

/// One broken rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Violation {
    /// `naming_pattern`, `required_tag`, `description_required` or `schema_for_prefix`.
    pub rule: String,
    pub message: String,
}

/// What a model looks like to the rules.
#[derive(Debug, Clone, Copy)]
pub struct ModelShape<'a> {
    pub name: &'a str,
    pub schema: &'a str,
    pub tags: &'a [String],
    pub description: Option<&'a str>,
}

impl Conventions {
    /// Read a convention file's text. The error never repeats the file's text.
    pub fn parse(text: &str) -> Result<Conventions, String> {
        if text.len() > MAX_CONVENTION_BYTES {
            return Err("the convention file is larger than 256 KiB".into());
        }
        let value: serde_yaml::Value =
            serde_yaml::from_str(&text.replace("\r\n", "\n")).map_err(|e| match e.location() {
                Some(at) => format!("the convention file is not valid YAML (line {})", at.line()),
                None => "the convention file is not valid YAML".to_string(),
            })?;
        let conventions = if value.is_null() {
            Conventions::default()
        } else {
            serde_yaml::from_value(value).map_err(|e| {
                format!(
                    "the convention file is not valid: {}",
                    e.to_string().replace("unknown field", "unknown key")
                )
            })?
        };
        conventions.validate()?;
        Ok(conventions)
    }

    /// Whether the file says anything.
    pub fn is_empty(&self) -> bool {
        *self == Conventions::default()
    }

    fn validate(&self) -> Result<(), String> {
        if let Some(pattern) = &self.naming_pattern {
            Regex::new(pattern)
                .map_err(|_| "naming_pattern is not a valid regular expression".to_string())?;
        }
        let bad = |name: &str| {
            let ok = !name.is_empty()
                && name.len() <= 256
                && name.split('.').count() <= 2
                && name
                    .split('.')
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_alphanumeric() || c == '_'));
            !ok
        };
        if self.partition_by.as_deref().is_some_and(bad) {
            return Err("partition_by must be a column name or table.column".to_string());
        }
        if self.cluster_by.iter().any(|c| bad(c)) {
            return Err("cluster_by must hold column names or table.column".to_string());
        }
        Ok(())
    }

    /// The schema the rules require for a model named `name` (the longest matching prefix).
    pub fn schema_for(&self, name: &str) -> Option<&str> {
        self.schemas
            .iter()
            .filter(|(prefix, _)| name.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, schema)| schema.as_str())
    }

    /// Whether `name` matches `naming_pattern` (true when there is none).
    pub fn name_ok(&self, name: &str) -> bool {
        self.naming_pattern
            .as_ref()
            .and_then(|p| Regex::new(p).ok())
            .is_none_or(|re| re.is_match(name))
    }
}

/// The rules `shape` breaks, in a fixed order. Tags compare case-insensitively.
pub fn lint(conventions: &Conventions, shape: &ModelShape<'_>) -> Vec<Violation> {
    let mut out = Vec::new();
    if let Some(pattern) = &conventions.naming_pattern {
        if !conventions.name_ok(shape.name) {
            out.push(Violation {
                rule: "naming_pattern".into(),
                message: format!("the name {} does not match {pattern}", shape.name),
            });
        }
    }
    for tag in &conventions.required_tags {
        if !shape.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            out.push(Violation {
                rule: "required_tag".into(),
                message: format!("the tag {tag} is missing"),
            });
        }
    }
    if conventions.require_description && shape.description.is_none_or(|d| d.trim().is_empty()) {
        out.push(Violation {
            rule: "description_required".into(),
            message: "the model has no description".into(),
        });
    }
    if let Some(schema) = conventions.schema_for(shape.name) {
        if !shape.schema.eq_ignore_ascii_case(schema) {
            out.push(Violation {
                rule: "schema_for_prefix".into(),
                message: format!(
                    "a model named {} belongs in the schema {schema}, not {}",
                    shape.name, shape.schema
                ),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "name_prefix: int_\nnaming_pattern: \"^int_[a-z0-9_]+$\"\nrequired_tags: [reporting]\nrequire_description: true\nschemas: { int_: analytics_int }\n";

    #[test]
    fn parses_and_lints() {
        let c = Conventions::parse(FILE).unwrap();
        let tags = vec!["Reporting".to_string()];
        let good = ModelShape {
            name: "int_orders_paid",
            schema: "analytics_int",
            tags: &tags,
            description: Some("Paid orders."),
        };
        assert!(lint(&c, &good).is_empty());
        let bad = ModelShape {
            name: "Paid",
            schema: "x",
            tags: &[],
            description: None,
        };
        let rules: Vec<_> = lint(&c, &bad).into_iter().map(|v| v.rule).collect();
        assert_eq!(
            rules,
            ["naming_pattern", "required_tag", "description_required"]
        );
        let wrong_schema = ModelShape {
            schema: "other",
            ..good
        };
        assert_eq!(lint(&c, &wrong_schema)[0].rule, "schema_for_prefix");
    }

    #[test]
    fn bad_files_are_errors_without_the_text() {
        assert!(Conventions::parse("bogus: 1\n")
            .unwrap_err()
            .contains("unknown key"));
        assert!(Conventions::parse("naming_pattern: \"(\"\n").is_err());
        assert_eq!(Conventions::parse("").unwrap(), Conventions::default());
    }
}
