//! Read-only local query bodies. There is no Dataform project compiler or JS runtime here.

use std::collections::HashMap;

use kumosql_sql::sqlx::{
    defuse_comment_templates, is_table_reference, RefFunction, RefTarget, SqlxSectionKind,
};
use kumosql_sql::validation::MAX_READONLY_QUERY_CHARS;
use kumosql_sql::{
    looks_like_sqlx, mask_sqlx, parse_sqlx_config, parse_statement, split_sqlx_sections, tokenize,
    validate_readonly_query, Ident, ObjectName, Statement, TableFactor,
};

use crate::{translate, translate_generated, Unsupported};

const INVALID: &str = "expected one read-only SELECT within the local query size limit";
const BLOCK: &str = "expected leading SQLX config/js blocks and a single query body";
const DYNAMIC: &str = "unsupported SQLX expression or placeholder; supply compiled SQL";
const UNBOUND: &str = "SQLX relation needs an explicit local schema.table binding";
/// Guard against pathological multi-megabyte SQLX headers while letting real column-documented
/// models exceed the SQL query-body character cap.
const MAX_SQLX_SOURCE_CHARS: usize = 1_000_000;

fn is_public_builtin_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let bare = upper.strip_prefix("SAFE.").unwrap_or(&upper);
    !bare.contains(['.', '`', '"', '\'', '\n', '\r'])
        && kumosql_sql::formatting::is_builtin_function(bare)
}

/// Sanitize a DuckDB translation refusal reason so standard BigQuery built-ins and static
/// construct categories stay readable while unknown/custom UDFs, identifier names, types,
/// and SQL excerpts are redacted.
pub fn sanitize_reason(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.starts_with("the name ") {
        "an unsupported identifier name".to_string()
    } else if let Some(name) = trimmed.strip_prefix("the table function ") {
        if is_public_builtin_name(name) {
            format!("the table function {}", name.to_ascii_uppercase())
        } else {
            "an unsupported table function".to_string()
        }
    } else if let Some(name) = trimmed.strip_prefix("the function ") {
        if is_public_builtin_name(name) {
            format!("the function {}", name.to_ascii_uppercase())
        } else {
            "an unsupported function".to_string()
        }
    } else if trimmed.starts_with("the type ") || trimmed.starts_with("CAST to ") {
        "an unsupported type or cast".to_string()
    } else if trimmed.contains(['"', '\'', '`', '\n', '\r']) {
        "unsupported construct for offline DuckDB translation".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(super) use kumosql_sql::has_sqlx_placeholder as has_placeholder;

/// Translate one GoogleSQL SELECT or a static SQLX query body with the strict allowlist.
/// No Dataform action, JS block or project code is executed. For relation calls use
/// [`SqlxBindings::translate`].
pub fn translate_sql(sql: &str) -> Result<String, Unsupported> {
    SqlxBindings::default().translate(sql)
}

/// Explicit local names for whole SQLX relations. Values are `schema.table` or
/// `catalog.schema.table` with plain identifier parts. Qualification prevents a CTE
/// from shadowing a local table. No schema, project defaults or self name are inferred.
#[derive(Default, Clone, Debug)]
pub struct SqlxBindings {
    /// Literal `ref` and `resolve` targets with one or two string arguments.
    pub relations: HashMap<RefTarget, String>,
    /// The local table for `self()`, if available.
    pub self_table: Option<String>,
}

impl SqlxBindings {
    /// As [`translate_sql`], with explicit relation bindings.
    pub fn translate(&self, sql: &str) -> Result<String, Unsupported> {
        self.translate_with(sql, translate)
    }

    /// Like [`Self::translate`] for KumoSQL's own generated queries (see [`translate_generated`]).
    pub fn translate_generated(&self, sql: &str) -> Result<String, Unsupported> {
        self.translate_with(sql, translate_generated)
    }

    fn translate_with(
        &self,
        sql: &str,
        render: fn(&Statement) -> Result<String, Unsupported>,
    ) -> Result<String, Unsupported> {
        let sql = sql.strip_prefix('\u{feff}').unwrap_or(sql);
        let sqlx = looks_like_sqlx(sql);
        let statement = if sqlx {
            if sql.chars().count() > MAX_SQLX_SOURCE_CHARS {
                return Err(INVALID.into());
            }
            let body = query_body(sql)?;
            if body.chars().count() > MAX_READONLY_QUERY_CHARS {
                return Err(INVALID.into());
            }
            self.bind(body)?
        } else {
            if sql.chars().count() > MAX_READONLY_QUERY_CHARS {
                return Err(INVALID.into());
            }
            checked(sql)?
        };
        let result = render(&statement).map_err(|reason| {
            if sqlx {
                sanitize_reason(&reason)
            } else {
                reason
            }
        })?;
        // Also catch previously masked input and escapes decoded by the parser.
        if has_placeholder(&result) || result.contains("${") {
            return Err(DYNAMIC.into());
        }
        Ok(result)
    }

    fn bind(&self, body: &str) -> Result<Statement, Unsupported> {
        // Reject arbitrary JS before the general masker scans nested calls. Only
        // -- and /* */ comments are inert in Dataform (a # comment is not).
        let active = defuse_comment_templates(body);
        for (start, _) in active.match_indices("${") {
            let rest = &active[start..];
            let end = rest.find('}').ok_or(DYNAMIC)?;
            let call = &rest[..=end];
            if !is_table_reference(call) || call.contains(['`', '\r', '\n']) {
                return Err(DYNAMIC.into());
            }
        }
        let masked = mask_sqlx(body).map_err(|_| DYNAMIC)?;
        // Generated relation markers are internal to binding. Apply strict
        // read-only validation to the concrete query after replacing them.
        if masked.masked.chars().count() > MAX_READONLY_QUERY_CHARS {
            return Err(INVALID.into());
        }
        let mut statement = parse_statement(&masked.masked).map_err(|_| INVALID)?;
        let mut paths = HashMap::new();
        let mut expanded = masked.masked.chars().count();
        for call in &masked.refs {
            let local = match call.function {
                RefFunction::SelfRef => self.self_table.as_ref(),
                _ => self.relations.get(&call.target().ok_or(DYNAMIC)?),
            }
            .ok_or(UNBOUND)?;
            // Local identifiers are ASCII. Bound the expansion before copying
            // a caller-supplied path for every occurrence.
            expanded = expanded - call.token.len() + local.len();
            if expanded > MAX_READONLY_QUERY_CHARS {
                return Err(INVALID.into());
            }
            paths.insert(&call.token, local_path(local)?);
        }
        if paths.len() != masked.restorations.len() {
            return Err(DYNAMIC.into());
        }
        // A masked identifier in a string, expression, alias or part of a dotted
        // name must never become a table. Consume each sentinel exactly once.
        statement.visit_tables_mut(&mut |factor, _| {
            let TableFactor::Table { name, .. } = factor else {
                return;
            };
            let [id] = name.0.as_slice() else {
                return;
            };
            if id.quoted {
                return;
            }
            if let Some(path) = paths.remove(&id.value) {
                *name = path;
            }
        });
        if !paths.is_empty() {
            return Err(DYNAMIC.into());
        }
        validate_readonly_query(&kumosql_sql::to_sql_compact(&statement)).map_err(|_| INVALID)?;
        Ok(statement)
    }
}

fn checked(sql: &str) -> Result<Statement, Unsupported> {
    validate_readonly_query(sql).map_err(|_| INVALID)?;
    parse_statement(sql).map_err(|_| INVALID.into())
}

fn local_path(path: &str) -> Result<ObjectName, Unsupported> {
    let mut parts = Vec::new();
    for part in path.split('.') {
        let mut bytes = part.bytes();
        if !bytes
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            || !bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(UNBOUND.into());
        }
        parts.push(Ident::quoted(part));
    }
    if !(2..=3).contains(&parts.len()) {
        return Err(UNBOUND.into());
    }
    Ok(ObjectName(parts))
}

fn query_body(sql: &str) -> Result<&str, Unsupported> {
    let mut start = 0;
    let mut configured = false;
    let mut sections = split_sqlx_sections(sql).map_err(|_| BLOCK)?.into_iter();
    while let Some(section) = sections.next() {
        match section.kind {
            SqlxSectionKind::Sql => {
                if !matches!(tokenize(&section.text), Ok(tokens) if tokens.is_empty())
                    || defuse_comment_templates(&section.text).contains("${")
                {
                    // The analysis parser skips SQLX blocks. Translation must
                    // reject them explicitly once the query has started.
                    if sections.any(|s| s.is_block()) {
                        return Err(BLOCK.into());
                    }
                    break;
                }
                continue;
            }
            SqlxSectionKind::Js => {}
            SqlxSectionKind::Config if !configured => {
                let config = parse_sqlx_config(&section.text).map_err(|_| BLOCK)?;
                if !matches!(
                    config.effective_type(),
                    "table" | "view" | "incremental" | "assertion"
                ) || config.computed.iter().any(|key| key == "type")
                {
                    return Err(BLOCK.into());
                }
                configured = true;
            }
            _ => return Err(BLOCK.into()),
        }
        start = section.span.end;
    }
    Ok(&sql[start..])
}
