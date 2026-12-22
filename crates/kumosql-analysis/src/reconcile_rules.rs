//! Known-difference rules: named SQL predicates for rows two tables are expected to disagree on.
//!
//! A reconciliation ([`crate::reconcile`]) joins two tables on a key and sorts every row that
//! disagrees under the first rule whose predicate holds for it, or leaves it unexplained. A rules
//! file is YAML or JSON, a list of rules or a mapping with a `rules` list:
//!
//! ```yaml
//! rules:
//!   - name: refunds_dropped
//!     predicate: "l.status = 'refunded' AND r.order_id IS NULL"
//!     verified_at: 2026-11-02
//!     verified_count: 41
//!     description: The new table leaves out refunded orders.
//! ```
//!
//! `predicate` (also `sql` or `where`) is one SQL condition over the joined row: `l.col` is the
//! left table's value, `r.col` the right table's, and a bare `col` matches when the left row or the
//! right row satisfies it. It must be one read-only condition: no semicolon, no subquery, no
//! aggregate or window function, no query parameter. [`rule_from_difference_surface`] turns the
//! prover's "equivalent except when P" predicate into a rule.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use kumosql_sql::ast::*;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as Json};

use crate::sqlutil;

pub const MAX_PREDICATE_CHARS: usize = 4000;
pub const MAX_NAME_CHARS: usize = 120;
pub const MAX_RULES: usize = 500;
pub const MAX_FILE_BYTES: u64 = 2_000_000;
pub const SIDES: [&str; 2] = ["l", "r"];

/// A rule or rules file that cannot be used; the message names the rule and the problem.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RuleError(pub String);

fn err(text: impl Into<String>) -> RuleError {
    RuleError(text.into())
}

/// One named, dated predicate for rows that are expected to differ.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownDiffRule {
    pub name: String,
    pub predicate: String,
    pub verified_at: String,
    pub description: String,
    pub verified_count: Option<u64>,
    pub max_growth_ratio: Option<f64>,
    pub columns: Vec<String>,
}

impl KnownDiffRule {
    pub fn to_json(&self) -> Json {
        let mut data = json!({"name": self.name, "predicate": self.predicate, "verified_at": self.verified_at});
        if !self.description.is_empty() {
            data["description"] = json!(self.description);
        }
        if let Some(c) = self.verified_count {
            data["verified_count"] = json!(c);
        }
        if let Some(r) = self.max_growth_ratio {
            data["max_growth_ratio"] = json!(r);
        }
        if !self.columns.is_empty() {
            data["columns"] = json!(self.columns);
        }
        data
    }

    /// The predicate's parse tree (checked again, so a rule built by hand is held to the same rules).
    pub fn tree(&self) -> Result<Expr, RuleError> {
        check_predicate(&self.predicate, &self.name)
    }
}

/// Parse `text` as one read-only SQL condition; columns are `l.col`, `r.col` or a bare `col`.
pub fn check_predicate(text: &str, rule: &str) -> Result<Expr, RuleError> {
    let where_ = if rule.is_empty() {
        String::new()
    } else {
        format!("rule '{rule}': ")
    };
    if text.trim().is_empty() {
        return Err(err(format!("{where_}the predicate must be a SQL condition such as `l.status IS DISTINCT FROM r.status`")));
    }
    if text.chars().count() > MAX_PREDICATE_CHARS {
        return Err(err(format!(
            "{where_}the predicate is longer than 4,000 characters"
        )));
    }
    let tokens = kumosql_sql::tokenize(text)
        .map_err(|_| err(format!("{where_}the predicate is not a SQL condition")))?;
    if tokens.iter().any(|t| {
        matches!(
            t.kind,
            kumosql_sql::TokenKind::Punct(kumosql_sql::token::Punct::Semicolon)
        )
    }) {
        return Err(err(format!(
            "{where_}the predicate must be one condition, with no semicolon"
        )));
    }
    let tree = kumosql_sql::parse_expr(text)
        .map_err(|_| err(format!("{where_}the predicate is not a SQL condition")))?;
    if matches!(
        tree.unnested(),
        Expr::Literal(_) | Expr::Tuple(_) | Expr::Array { .. }
    ) {
        return Err(err(format!(
            "{where_}the predicate must be a condition, not a value"
        )));
    }
    if sqlutil::has_subquery(&tree) {
        return Err(err(format!("{where_}the predicate cannot contain a subquery or statement; it is evaluated on one joined row")));
    }
    if sqlutil::has_aggregate(&tree) || sqlutil::has_window(&tree) {
        return Err(err(format!("{where_}the predicate cannot contain an aggregate or window function; it is evaluated on one joined row")));
    }
    let mut problem = None;
    sqlutil::walk(&tree, &mut |n| {
        if problem.is_some() {
            return;
        }
        match n {
            Expr::Parameter(_) => problem = Some(format!("{where_}the predicate cannot contain a query parameter; it is evaluated on one joined row")),
            Expr::Function(f) if f.args.iter().any(|a| matches!(a, FunctionArg::Wildcard)) => {
                problem = Some(format!("{where_}the predicate cannot contain a subquery or statement; it is evaluated on one joined row"))
            }
            _ => {}
        }
    });
    sqlutil::visit_columns(&tree, &mut |c| {
        if problem.is_some() {
            return;
        }
        let Some(parts) = sqlutil::column_parts(c) else {
            return;
        };
        let shown = kumosql_sql::expr_to_sql(c);
        if parts.len() > 2 || matches!(c, Expr::FieldAccess { .. }) {
            problem = Some(format!(
                "{where_}`{shown}` names a nested field; write l.col, r.col or col"
            ));
        } else if parts.len() == 2 && !SIDES.contains(&parts[0].to_lowercase().as_str()) {
            problem = Some(format!(
                "{where_}`{shown}` is qualified by '{}'; use l.col for the left table, r.col for the right, or a bare col",
                parts[0]
            ));
        }
    });
    match problem {
        Some(p) => Err(err(p)),
        None => Ok(tree),
    }
}

/// `(side, column)` for each column the predicate reads, in order; side is `l`, `r` or `""`.
pub fn predicate_columns(tree: &Expr) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    sqlutil::visit_columns(tree, &mut |c| {
        if let Some(parts) = sqlutil::column_parts(c) {
            let item = if parts.len() == 2 {
                (parts[0].to_lowercase(), parts[1].clone())
            } else {
                (String::new(), parts[0].clone())
            };
            if !found.contains(&item) {
                found.push(item);
            }
        }
    });
    found
}

fn key_target(key: &str) -> Option<&'static str> {
    Some(match key.trim().to_lowercase().as_str() {
        "name" => "name",
        "predicate" | "sql" | "where" => "predicate",
        "verified_at" | "verified" | "verified_date" => "verified_at",
        "description" => "description",
        "verified_count" => "verified_count",
        "max_growth_ratio" => "max_growth_ratio",
        "columns" => "columns",
        _ => return None,
    })
}

fn date_of(value: &Json, where_: &str) -> Result<String, RuleError> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("regex"));
    let text = match value {
        Json::String(s) => s.trim().to_string(),
        _ => String::new(),
    };
    let head: String = text.chars().take(10).collect();
    if !re.is_match(&head) || chrono::NaiveDate::parse_from_str(&head, "%Y-%m-%d").is_err() {
        return Err(err(format!(
            "{where_}: verified_at must be a date written YYYY-MM-DD"
        )));
    }
    Ok(head)
}

/// One rule from a mapping.
pub fn parse_rule(item: &Json, index: Option<usize>) -> Result<KnownDiffRule, RuleError> {
    let mut where_ = index
        .map(|i| format!("rule {i}"))
        .unwrap_or_else(|| "a rule".into());
    let Json::Object(map) = item else {
        return Err(err(format!(
            "{where_} must be a mapping with name, predicate and verified_at"
        )));
    };
    let mut fields: std::collections::BTreeMap<&'static str, &Json> =
        std::collections::BTreeMap::new();
    for (key, value) in map {
        let Some(target) = key_target(key) else {
            return Err(err(format!(
                "{where_} has an unknown field '{key}'; the fields are name, predicate (or sql, where), verified_at (or verified, verified_date), description, verified_count, max_growth_ratio, columns"
            )));
        };
        if fields.insert(target, value).is_some() {
            return Err(err(format!(
                "{where_} gives {target} twice (under two of its names)"
            )));
        }
    }
    let name = match fields.get("name") {
        Some(Json::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return Err(err(format!("{where_} needs a name"))),
    };
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(err(format!(
            "{where_}: the name is longer than {MAX_NAME_CHARS} characters"
        )));
    }
    where_ = format!("rule '{name}'");
    let predicate = match fields.get("predicate") {
        Some(Json::String(s)) => s.clone(),
        Some(_) => return Err(err(format!("{where_}: the predicate must be SQL text"))),
        None => return Err(err(format!("{where_} needs a predicate"))),
    };
    check_predicate(&predicate, &name)?;
    let Some(verified) = fields.get("verified_at") else {
        return Err(err(format!(
            "{where_} needs verified_at, the date it was checked (YYYY-MM-DD)"
        )));
    };
    let description = match fields.get("description") {
        None | Some(Json::Null) => String::new(),
        Some(Json::String(s)) => s.trim().to_string(),
        Some(_) => return Err(err(format!("{where_}: description must be text"))),
    };
    let verified_count = match fields.get("verified_count") {
        None | Some(Json::Null) => None,
        Some(Json::Number(n)) if n.as_u64().is_some() => n.as_u64(),
        Some(_) => {
            return Err(err(format!(
                "{where_}: verified_count must be a whole number of rows (0 or more)"
            )))
        }
    };
    let max_growth_ratio = match fields.get("max_growth_ratio") {
        None | Some(Json::Null) => None,
        Some(Json::Number(n)) if n.as_f64().is_some_and(|f| f.is_finite() && f >= 1.0) => {
            n.as_f64()
        }
        Some(_) => {
            return Err(err(format!(
                "{where_}: max_growth_ratio must be a number of at least 1"
            )))
        }
    };
    let columns = match fields.get("columns") {
        None | Some(Json::Null) => Vec::new(),
        Some(Json::Array(items)) => items
            .iter()
            .map(|c| {
                c.as_str()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| err(format!("{where_}: columns must be a list of column names")))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(err(format!(
                "{where_}: columns must be a list of column names"
            )))
        }
    };
    Ok(KnownDiffRule {
        name,
        predicate: predicate.trim().to_string(),
        verified_at: date_of(verified, &where_)?,
        description,
        verified_count,
        max_growth_ratio,
        columns,
    })
}

/// Rules from a list, or from a mapping with a `rules` list. Names must be unique (case ignored).
pub fn parse_rules(data: &Json) -> Result<Vec<KnownDiffRule>, RuleError> {
    let list = match data {
        Json::Object(map) => {
            let extra: Vec<&String> = map.keys().filter(|k| *k != "rules").collect();
            if !map.contains_key("rules") || !extra.is_empty() {
                let found = if extra.is_empty() {
                    String::new()
                } else {
                    format!(
                        " (found {})",
                        extra
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                return Err(err(format!(
                    "a rules file is a list of rules or a mapping with one key, `rules`{found}"
                )));
            }
            &map["rules"]
        }
        other => other,
    };
    let items = match list {
        Json::Null => return Ok(Vec::new()),
        Json::Array(items) => items,
        _ => return Err(err("the rules must be a list")),
    };
    if items.len() > MAX_RULES {
        return Err(err(format!(
            "at most {MAX_RULES} rules can be checked at once"
        )));
    }
    let mut rules = Vec::new();
    let mut seen = BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let rule = parse_rule(item, Some(index + 1))?;
        if !seen.insert(rule.name.to_lowercase()) {
            return Err(err(format!(
                "two rules are named '{}'; a name identifies one rule",
                rule.name
            )));
        }
        rules.push(rule);
    }
    Ok(rules)
}

pub(crate) fn yaml_to_json(v: serde_yaml::Value) -> Json {
    match v {
        serde_yaml::Value::Null => Json::Null,
        serde_yaml::Value::Bool(b) => json!(b),
        serde_yaml::Value::Number(n) => {
            if let Some(i) = n.as_u64() {
                json!(i)
            } else if let Some(i) = n.as_i64() {
                json!(i)
            } else {
                n.as_f64().map(|f| json!(f)).unwrap_or(Json::Null)
            }
        }
        serde_yaml::Value::String(s) => json!(s),
        serde_yaml::Value::Sequence(items) => {
            Json::Array(items.into_iter().map(yaml_to_json).collect())
        }
        serde_yaml::Value::Mapping(m) => Json::Object(
            m.into_iter()
                .map(|(k, v)| {
                    let key = match k {
                        serde_yaml::Value::String(s) => s,
                        other => serde_yaml::to_string(&other)
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                    };
                    (key, yaml_to_json(v))
                })
                .collect(),
        ),
        serde_yaml::Value::Tagged(t) => yaml_to_json(t.value),
    }
}

/// Rules from a `.yml`/`.yaml` or `.json` file.
pub fn load_rules(path: &Path) -> Result<Vec<KnownDiffRule>, RuleError> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let suffix = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if !matches!(suffix.as_str(), "yml" | "yaml" | "json") {
        return Err(err(format!(
            "the rules file {name} must end in .yml, .yaml or .json"
        )));
    }
    let meta = kumosql_core::fs_paths::metadata(path).map_err(|_| {
        err(format!(
            "the rules file {} does not exist",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    if !meta.is_file() {
        return Err(err(format!(
            "the rules file {} does not exist",
            kumosql_core::fs_paths::display_path(path)
        )));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(err(format!("the rules file {name} is larger than 2 MB")));
    }
    let bytes = kumosql_core::fs_paths::read(path)
        .map_err(|e| err(format!("the rules file {name} cannot be read ({e})")))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| err(format!("the rules file {name} is not UTF-8 text")))?;
    let text = text.trim_start_matches('\u{feff}');
    let data: Json = if suffix == "json" {
        serde_json::from_str(text)
            .map_err(|_| err(format!("the rules file {name} is not valid JSON")))?
    } else {
        let value: serde_yaml::Value = serde_yaml::from_str(text)
            .map_err(|_| err(format!("the rules file {name} is not valid YAML")))?;
        yaml_to_json(value)
    };
    parse_rules(&data)
}

fn yaml_scalar(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}

/// Rules as YAML (`fmt = "yaml"`) or JSON text.
pub fn dump_rules(rules: &[KnownDiffRule], fmt: &str) -> String {
    if fmt == "json" {
        return serde_json::to_string_pretty(
            &json!({"rules": rules.iter().map(KnownDiffRule::to_json).collect::<Vec<_>>()}),
        )
        .unwrap_or_default()
            + "\n";
    }
    let mut lines = vec!["rules:".to_string()];
    for rule in rules {
        lines.push(format!("  - name: {}", yaml_scalar(&rule.name)));
        lines.push(format!("    predicate: {}", yaml_scalar(&rule.predicate)));
        lines.push(format!(
            "    verified_at: {}",
            yaml_scalar(&rule.verified_at)
        ));
        if !rule.description.is_empty() {
            lines.push(format!(
                "    description: {}",
                yaml_scalar(&rule.description)
            ));
        }
        if let Some(c) = rule.verified_count {
            lines.push(format!("    verified_count: {c}"));
        }
        if let Some(r) = rule.max_growth_ratio {
            lines.push(format!("    max_growth_ratio: {r}"));
        }
        if !rule.columns.is_empty() {
            lines.push(format!(
                "    columns: [{}]",
                rule.columns
                    .iter()
                    .map(|c| yaml_scalar(c))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    lines.join("\n") + "\n"
}

/// Write rules to a `.yml`/`.yaml`/`.json` file (the format follows the extension).
pub fn save_rules(rules: &[KnownDiffRule], path: &Path) -> Result<PathBuf, RuleError> {
    let suffix = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let fmt = match suffix.as_str() {
        "json" => "json",
        "yml" | "yaml" => "yaml",
        _ => return Err(err("the rules file must end in .yml, .yaml or .json")),
    };
    kumosql_core::fs_paths::write(path, dump_rules(rules, fmt)).map_err(|e| {
        err(format!(
            "cannot write {}: {e}",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    Ok(path.to_path_buf())
}

/// A rule from the prover's "equivalent except when P" predicate
/// (`kumosql_prover::find_difference_surface`).
///
/// The predicate reads one table's columns; qualifiers naming that table are dropped, so its
/// columns become bare names: in a reconciliation the rule matches a row when either side's row
/// satisfies P. `verified_count` stays empty: the prover checked the predicate on query text, not
/// on rows.
pub fn rule_from_except_when(
    predicate_sql: &str,
    tables: &[String],
    exact: bool,
    name: Option<&str>,
    verified_at: Option<&str>,
) -> Result<KnownDiffRule, RuleError> {
    if predicate_sql.trim().is_empty() {
        return Err(err("the difference explanation has no predicate (`sql`)"));
    }
    let names: BTreeSet<String> = tables
        .iter()
        .map(|t| t.trim_matches('`').to_lowercase())
        .filter(|t| !t.is_empty())
        .flat_map(|t| {
            let last = t.rsplit('.').next().unwrap_or(&t).to_string();
            [t, last]
        })
        .collect();
    let mut tree = kumosql_sql::parse_expr(predicate_sql)
        .map_err(|_| err("the difference predicate is not a SQL condition"))?;
    let _ = sqlutil::replace_columns(&mut tree, &mut |c: &Expr| -> Result<Expr, ()> {
        if let Some(parts) = sqlutil::column_parts(c) {
            if parts.len() >= 2 {
                let qualifier = parts[..parts.len() - 1].join(".").to_lowercase();
                let last = qualifier
                    .rsplit('.')
                    .next()
                    .unwrap_or(&qualifier)
                    .to_string();
                if names.contains(&qualifier) || names.contains(&last) {
                    return Ok(Expr::ident(parts.last().expect("column")));
                }
            }
        }
        Ok(c.clone())
    });
    let text = kumosql_sql::expr_to_sql(&tree);
    let checked = check_predicate(&text, name.unwrap_or("except_when"))?;
    let mut described: Vec<String> = tables
        .iter()
        .map(|t| t.trim_matches('`').to_lowercase())
        .collect();
    described.sort();
    described.dedup();
    let description = format!(
        "From kumosql difference: the queries are equivalent except when this holds ({}){}",
        if exact {
            "exactly where it holds"
        } else {
            "it covers every difference, and may cover more"
        },
        if described.is_empty() {
            String::new()
        } else {
            format!("; tables read: {}", described.join(", "))
        }
    );
    let stamp = verified_at.map(str::to_string).unwrap_or_else(|| {
        chrono::Utc::now()
            .date_naive()
            .format("%Y-%m-%d")
            .to_string()
    });
    let columns: Vec<String> = predicate_columns(&checked)
        .into_iter()
        .filter(|(s, _)| s.is_empty())
        .map(|(_, c)| c)
        .collect();
    let mut item = json!({
        "name": name.map(str::to_string).unwrap_or_else(|| format!("except_when_{}", sqlutil::digest(&text, 8))),
        "predicate": text,
        "verified_at": stamp,
        "description": description,
    });
    if !columns.is_empty() {
        item["columns"] = json!(columns);
    }
    parse_rule(&item, None)
}

/// A rule from a verified difference surface the prover found between two queries.
pub fn rule_from_difference_surface(
    surface: &kumosql_prover::DifferenceSurface,
    name: Option<&str>,
    verified_at: Option<&str>,
) -> Result<KnownDiffRule, RuleError> {
    if !surface.verified {
        return Err(err(
            "the difference surface was not verified, so it cannot become a rule",
        ));
    }
    rule_from_except_when(
        &surface.predicate_sql,
        &surface.tables,
        surface.exact,
        name,
        verified_at,
    )
}
