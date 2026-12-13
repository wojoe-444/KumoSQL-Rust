//! Source-preserving SQLFluff fixes for one GoogleSQL query or Dataform model.
use std::collections::BTreeMap;

use crate::RewriteRule;
use kumosql_sql::{mask_sqlx, parse_query, split_sqlx_sections, sqlx, tokenize, Span};
use kumosql_types::TypeCatalog;
use serde::Serialize;

mod schema;
mod style;

/// Replace each span with its text. `None` when there is nothing to do or two spans overlap.
fn splice(sql: &str, mut edits: Vec<(Span, String)>) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|(span, _)| (span.start, span.end));
    if edits.windows(2).any(|w| w[0].0.end > w[1].0.start) {
        return None;
    }
    let mut out = sql.to_string();
    for (span, text) in edits.into_iter().rev() {
        out.replace_range(span.start..span.end, &text);
    }
    (out != sql).then_some(out)
}

/// Table names mapped to candidate keys, each a list of columns.
pub type UniqueKeys = BTreeMap<String, Vec<Vec<String>>>;

// Resolve schemas and key assertions against the same table, including SQLX refs.
fn table_keys<'a>(
    catalog: &TypeCatalog,
    keys: &'a UniqueKeys,
    name: &str,
) -> Option<&'a Vec<Vec<String>>> {
    let resolved = catalog.resolve(name)?;
    let mut matching = keys
        .iter()
        .filter(|(table, _)| catalog.resolve(table) == Some(resolved));
    match (matching.next(), matching.next()) {
        (Some((_, keys)), None) => Some(keys),
        _ => None,
    }
}

/// Fixed execution order. Expand stars before resolving ordinals and qualify before pruning.
pub const FIX_RULES: [&str; 8] = [
    "AM04", "AM06", "RF02", "ST11", "ST03", "ST05", "ST09", "AM05",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FixOutput {
    pub sql: String,
    pub changed: bool,
    pub applied: Vec<&'static str>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FixError {
    #[error("unknown SQLFluff rule")]
    UnknownRule,
    #[error("expected one parseable SQL or SQLX query")]
    InvalidQuery,
}

/// Select SQLFluff codes (empty selects all). Only supply complete, ordered table schemas
/// and keys guaranteed unique by the caller. Unresolved edits leave the source untouched.
/// This is local source editing, separate from proof-verified optimization.
pub fn fix_sql(
    source: &str,
    rules: &[&str],
    catalog: &TypeCatalog,
    unique_keys: &UniqueKeys,
) -> Result<FixOutput, FixError> {
    let selected =
        |code: &str| rules.is_empty() || rules.iter().any(|r| r.eq_ignore_ascii_case(code));
    if rules
        .iter()
        .any(|r| !FIX_RULES.iter().any(|code| code.eq_ignore_ascii_case(r)))
    {
        return Err(FixError::UnknownRule);
    }
    let mut applied = Vec::new();
    let mut output = String::new();
    let mut found = false;
    for part in split_sqlx_sections(source).map_err(|_| FixError::InvalidQuery)? {
        if part.is_block() {
            output.push_str(&part.text);
            continue;
        }
        let masked = mask_sqlx(&part.text).map_err(|_| FixError::InvalidQuery)?;
        let tokens = tokenize(&masked.masked).map_err(|_| FixError::InvalidQuery)?;
        if tokens.is_empty() {
            output.push_str(&part.text);
            continue;
        }
        if found {
            return Err(FixError::InvalidQuery);
        }
        found = true;
        // A computed interpolation can refer to any alias or change the query shape.
        if masked.refs.len() != masked.restorations.len()
            || masked.refs.iter().any(|r| {
                r.nested
                    || r.target().is_none()
                    || !tokens.iter().any(|t| t.is_word() && t.text == r.token)
            })
            || masked
                .restorations
                .iter()
                .any(|r| !sqlx::is_relation_reference(&r.original))
        {
            output.push_str(&part.text);
            continue;
        }
        parse_query(&masked.masked).map_err(|_| FixError::InvalidQuery)?;
        let mut sql = masked.masked.clone();
        // Give each literal ref a distinct synthetic dataset, retaining the implicit
        // range variable (the table leaf). Restore the exact original call after editing.
        let mut paths = Vec::new();
        let mut local = None;
        for call in &masked.refs {
            let path = call
                .target()
                .and_then(|t| t.explicit_path())
                .ok_or(FixError::InvalidQuery)?;
            let leaf = path.rsplit('.').next().ok_or(FixError::InvalidQuery)?;
            let key = format!("{}.{}", call.token, leaf);
            let spelling =
                kumosql_sql::printer::ident_to_sql(&kumosql_sql::Ident::new(key.clone()));
            let (tables, keys) =
                local.get_or_insert_with(|| (catalog.clone(), unique_keys.clone()));
            if let Some(cols) = catalog.lookup(&path) {
                tables.add_table_columns(&key, cols.to_vec());
            }
            if let Some(cols) = table_keys(catalog, unique_keys, &path) {
                keys.insert(key.to_lowercase(), cols.clone());
            }
            sql = sql.replace(&call.token, &spelling);
            paths.push((spelling, &call.token));
        }
        let (tables, keys) = local
            .as_ref()
            .map_or((catalog, unique_keys), |(t, k)| (t, k));
        let mut changed = Vec::new();
        for rule in FIX_RULES.into_iter().filter(|r| selected(r)) {
            let candidate = match rule {
                "RF02" => kumosql_types::qualify_source(&sql, tables)
                    .ok()
                    .map(|out| out.sql),
                "ST03" => Some(crate::RemoveUnusedCtesRule.apply(&sql).sql),
                "ST05" => Some(crate::LiftSubqueriesRule.apply(&sql).sql),
                "AM04" | "ST11" => schema::apply(&sql, rule, tables, keys),
                _ => style::apply(&sql, rule),
            };
            if let Some(next) = candidate.filter(|s| *s != sql && parse_query(s).is_ok()) {
                sql = next;
                changed.push(rule);
            }
        }
        if changed.is_empty() {
            output.push_str(&part.text);
            continue;
        }
        for (path, token) in paths {
            sql = sql.replace(&path, token);
        }
        if let Ok(restored) = sqlx::restore_sqlx_after_rewrite(&masked, &sql) {
            let restored = sqlx::with_preserved_whitespace(&part.text, &restored);
            if restored != part.text {
                applied.extend(changed);
            }
            output.push_str(&restored);
        } else {
            output.push_str(&part.text);
        }
    }
    if !found {
        return Err(FixError::InvalidQuery);
    }
    Ok(FixOutput {
        changed: output != source,
        sql: output,
        applied,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> TypeCatalog {
        let mut catalog = TypeCatalog::new();
        catalog.add_table(
            "ds.orders",
            vec![("id".into(), None), ("amount".into(), None)],
        );
        catalog.add_table("ds.customers", vec![("id".into(), None)]);
        catalog
    }

    #[test]
    fn combined_sqlx_edits_preserve_blocks_and_are_idempotent() {
        let source = "config { type: 'view' }\njs { const keep = 1; }\nSELECT amount /* keep */ FROM ${ref('orders')} o JOIN ${resolve('ds','customers')} c ON c.id = o.id";
        let fixed = fix_sql(source, &[], &catalog(), &UniqueKeys::new()).unwrap();
        assert_eq!(fixed.applied, ["RF02", "ST09", "AM05"]);
        assert_eq!(
            fixed.sql,
            source
                .replace("SELECT amount", "SELECT o.amount")
                .replace("JOIN", "INNER JOIN")
                .replace("c.id = o.id", "o.id = c.id")
        );
        assert!(
            !fix_sql(&fixed.sql, &[], &catalog(), &UniqueKeys::new())
                .unwrap()
                .changed
        );
    }

    #[test]
    fn only_requested_rules_and_no_guessing() {
        let source = "SELECT amount FROM orders o JOIN customers c ON c.id = o.id";
        let empty = TypeCatalog::new();
        let keys = UniqueKeys::new();
        let fixed = fix_sql(source, &["RF02", "am05", "AM05"], &empty, &keys).unwrap();
        assert_eq!(fixed.applied, ["AM05"]);
        assert_eq!(fixed.sql, source.replace("JOIN", "INNER JOIN"));
        assert_eq!(
            fix_sql(source, &["bad"], &empty, &keys),
            Err(FixError::UnknownRule)
        );
        for sql in [
            "SELECT id FROM orders o JOIN customers c ON o.id = c.id",
            "SELECT ${columns} FROM orders o JOIN customers c ON o.id = c.id",
        ] {
            assert_eq!(fix_sql(sql, &["RF02"], &catalog(), &keys).unwrap().sql, sql);
        }
    }

    #[test]
    fn no_row_multiplication_from_unrelated_keys_or_volatile_conditions() {
        let other = UniqueKeys::from([("unrelated.customers".into(), vec![vec!["id".into()]])]);
        assert!(
            !fix_sql(
                "SELECT o.id FROM orders o LEFT JOIN customers c ON o.id = c.id",
                &["ST11"],
                &catalog(),
                &other
            )
            .unwrap()
            .changed
        );
        for (key, condition) in [
            (vec![], "o.id = c.id"),
            (vec!["id".into()], "RAND() = c.id"),
        ] {
            let keys = UniqueKeys::from([("ds.customers".into(), vec![key])]);
            let sql = format!("SELECT o.id FROM orders o LEFT JOIN customers c ON {condition}");
            assert!(!fix_sql(&sql, &["ST11"], &catalog(), &keys).unwrap().changed);
        }
    }

    #[test]
    fn cte_rules_use_registered_rewrites() {
        for (code, sql) in [
            ("ST03", "WITH dead AS (SELECT 1) SELECT id FROM orders"),
            (
                "ST05",
                "SELECT o.id FROM orders o JOIN (SELECT id FROM customers) c ON o.id = c.id",
            ),
        ] {
            let fixed = fix_sql(sql, &[code], &catalog(), &UniqueKeys::new()).unwrap();
            assert_eq!(fixed.applied, [code]);
            assert_eq!(fixed.sql.to_uppercase().contains("WITH"), code == "ST05");
        }
    }
}
