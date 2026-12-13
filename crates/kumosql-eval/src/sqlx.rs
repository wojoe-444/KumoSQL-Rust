//! Prepare a single SQLX body without evaluating JavaScript or interpolating SQL text.

use std::collections::HashMap;

use kumosql_sql::js::JsValue;
use kumosql_sql::sqlx::{is_relation_reference, RefFunction, RefTarget, SqlxSectionKind};
use kumosql_sql::{
    looks_like_sqlx, mask_sqlx, parse_sqlx_config, split_sqlx_sections, tokenize, Ident, RefCall,
    Statement, TableFactor,
};

use crate::error::{unsup, EvalFailure};

pub(crate) fn parse_statement(text: &str, what: &str) -> Result<Statement, EvalFailure> {
    let text = text.trim_start_matches('\u{feff}');
    if !looks_like_sqlx(text) {
        return kumosql_sql::parser::parse_statement_strict(text)
            .map_err(|e| unsup(format!("the {what} does not parse here: {e}")));
    }
    // A block-looking line can also be part of a GoogleSQL string or comment.
    if !text.contains("${") {
        if let Ok(statement @ (Statement::Query(_) | Statement::CreateTableFunction(_))) =
            kumosql_sql::parser::parse_statement_strict(text)
        {
            return Ok(statement);
        }
    }

    let sections = split_sqlx_sections(text).map_err(|_| unsup("invalid SQLX block"))?;
    let mut config = None;
    let mut body = None;
    for section in &sections {
        match section.kind {
            SqlxSectionKind::Config => {
                if config.replace(section.text.as_str()).is_some() {
                    return Err(unsup("multiple SQLX config blocks"));
                }
            }
            SqlxSectionKind::Sql => {
                let masked =
                    mask_sqlx(&section.text).map_err(|_| unsup("invalid SQLX interpolation"))?;
                // Only comments or whitespace may surround the statement in other sections.
                // Never join SQL across a block or drop a template in a '#' comment.
                if masked.restorations.is_empty()
                    && tokenize(&masked.masked).is_ok_and(|tokens| tokens.is_empty())
                {
                    continue;
                }
                if body.replace(masked).is_some() {
                    return Err(unsup("multiple SQLX statement sections"));
                }
            }
            _ => {}
        }
    }
    let body = body.ok_or_else(|| unsup("missing SQLX statement"))?;
    let mut targets = HashMap::new();
    let mut calls = body.refs.iter();
    for item in &body.restorations {
        let call = calls
            .next()
            .filter(|call| call.token == item.token && is_relation_reference(&item.original))
            .ok_or_else(|| unsup("SQLX requires a literal ref, resolve or self table reference"))?;
        let path = table_path(call, config)
            .ok_or_else(|| unsup("SQLX table target is not explicit and literal"))?;
        targets.insert(item.token.as_str(), path);
    }
    if calls.next().is_some() {
        return Err(unsup("nested SQLX calls"));
    }
    let mut statement = kumosql_sql::parse_statement(&body.masked)
        .map_err(|_| unsup(format!("the SQLX {what} does not parse here")))?;
    if targets.is_empty() {
        return Ok(statement);
    }

    // A literal call is safe only as a complete table factor. In particular, never
    // expose a masked string, expression, partial path or alias to the evaluator.
    let mut cte_reads = 0;
    statement.visit_tables_mut(&mut |factor, is_cte| {
        if is_cte {
            cte_reads += 1;
            return;
        }
        let TableFactor::Table { name, .. } = factor else {
            return;
        };
        let [ident] = name.0.as_mut_slice() else {
            return;
        };
        if ident.quoted {
            return;
        }
        if let Some(path) = targets.remove(ident.value.as_str()) {
            *ident = Ident::quoted(path);
        }
    });
    if !targets.is_empty() {
        return Err(unsup(
            "SQLX interpolation outside a complete table reference",
        ));
    }
    // Replacing an unqualified ref with its name must not redirect it to a local WITH query.
    let mut after = 0;
    statement.visit_tables_mut(&mut |_, is_cte| after += usize::from(is_cte));
    if after != cte_reads {
        return Err(unsup("SQLX table target shadowed by a CTE"));
    }
    Ok(statement)
}

fn table_path(call: &RefCall, config: Option<&str>) -> Option<String> {
    let target = match call.function {
        RefFunction::SelfRef => {
            let config = parse_sqlx_config(config?).ok()?;
            if config.computed.iter().any(|key| {
                matches!(
                    key.as_str(),
                    "name" | "schema" | "dataset" | "database" | "project"
                )
            }) {
                return None;
            }
            RefTarget {
                database: config.database,
                schema: config.schema,
                name: config.name?,
            }
        }
        RefFunction::Ref | RefFunction::Resolve => {
            if let [JsValue::Object(fields)] = call.args.as_slice() {
                if fields
                    .values()
                    .any(|value| !matches!(value, JsValue::String(_)))
                {
                    return None;
                }
            }
            call.target()?
        }
        RefFunction::When => return None,
    };
    if target.database.is_some() && target.schema.is_none() {
        return None;
    }
    let path = target
        .database
        .into_iter()
        .chain(target.schema)
        .chain([target.name])
        .collect::<Vec<_>>()
        .join(".");
    if path.split('.').count() > 3
        || path
            .split('.')
            .any(|part| part.is_empty() || part.trim() != part || part.contains('`'))
    {
        return None;
    }
    Some(path)
}

#[cfg(test)]
mod lean;
