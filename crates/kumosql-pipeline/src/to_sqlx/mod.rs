//! Offline GoogleSQL to Dataform conversion. No files are written or SQL executed.

mod ddl;
mod input;

use kumosql_sql::{scripts::token_reads, tokenize, Token};
use serde::Serialize;
use std::collections::HashSet;

/// Proposed Dataform definitions, in source order. Review warnings before deploying.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conversion {
    pub files: Vec<SqlxFile>,
    pub warnings: Vec<String>,
}

/// A relative project path and the complete UTF-8 SQLX source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqlxFile {
    pub path: String,
    pub contents: String,
}

/// Convert a script, workbook or ordered job export to reviewable SQLX definitions.
/// Fails atomically on unsafe SQLX syntax or ambiguous destinations. This is not
/// a SQL validator. A plain CREATE becomes a rebuildable model, with a warning.
pub fn convert(input: &str) -> Result<Conversion, String> {
    let mut actions = Vec::new();
    let mut warnings = Vec::new();
    for unit in input::decode(input)? {
        plan(unit, &mut actions, &mut warnings)?;
    }
    if actions.is_empty() {
        return Err("no SQL statements to convert".into());
    }
    let mut targets = HashSet::new();
    let mut reserved = HashSet::new();
    for model in actions.iter().filter(|model| !model.target.is_empty()) {
        if !(1..=3).contains(&model.target.len())
            || model.target.iter().any(|part| {
                part.is_empty()
                    || !part
                        .chars()
                        .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-'))
            })
        {
            return Err("unsupported Dataform target".into());
        }
        if !targets.insert(model.target.join(".").to_lowercase()) {
            return Err("multiple models write the same target; separate the builds".into());
        }
        reserved.insert(model.target.last().unwrap().to_lowercase());
    }
    let mut files = Vec::new();
    let mut available = HashSet::new();
    let mut previous = None;
    for (index, mut model) in actions.into_iter().enumerate() {
        if model.kind != "operations" {
            model.query = references(&model.query, &available)?;
            available.insert(model.target.join("."));
        }
        if model.target.is_empty() {
            let mut name = format!("kumo_operations_{:03}", index + 1);
            while reserved.contains(&name) {
                name.push('_');
            }
            model.target.push(name);
        }
        files.push(render(&model, index + 1, previous));
        previous = Some(dependency(&model.target));
    }
    Ok(Conversion { files, warnings })
}

fn operations(sql: &str) -> ddl::Model {
    ddl::Model {
        target: vec![],
        kind: "operations",
        query: sql.trim().to_owned(),
        config: vec![],
        replace: false,
        header: String::new(),
    }
}

fn plan(
    unit: input::Unit,
    actions: &mut Vec<ddl::Model>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let sql = unit.sql.trim();
    guard(sql)?;
    let tokens = tokenize(sql).map_err(|_| "could not tokenize GoogleSQL")?;
    let statements = statements(sql, &tokens);
    if let Some(target) = unit.destination {
        let [(body, first, _)] = statements.as_slice() else {
            return Err("job destination requires one query".into());
        };
        if !matches!(first.upper().as_str(), "SELECT" | "WITH")
            || kumosql_sql::parse_query(body).is_err()
        {
            return Err("job destination requires a supported SELECT query".into());
        }
        let model = ddl::Model {
            target,
            kind: "table",
            query: body.to_string(),
            config: vec![],
            replace: true,
            header: String::new(),
        };
        if reads_self(&model) {
            return Err("self-reading destination job requires an explicit write strategy".into());
        }
        actions.push(model);
        return Ok(());
    }
    if statements.is_empty() {
        return Ok(());
    }
    let mut planned = Vec::new();
    for (body, first, header) in statements {
        match first.upper().as_str() {
            "CREATE" => {
                let Some(mut model) = ddl::model(body) else {
                    warnings.push("Kept the script as operations to preserve unsupported DDL or temporary state.".into());
                    actions.push(operations(sql));
                    return Ok(());
                };
                if reads_self(&model) {
                    warnings.push("Kept self-reading DDL as operations; no incremental key or refresh behavior inferred.".into());
                    let mut operation = operations(body);
                    operation.target = model.target;
                    operation.config.push("hasOutput: true".into());
                    planned.push(operation);
                } else {
                    model.header = header.to_owned();
                    planned.push(model);
                }
            }
            "SELECT" | "WITH" | "MERGE" | "INSERT" | "UPDATE" | "DELETE" | "CALL" | "TRUNCATE" => {
                planned.push(operations(body))
            }
            _ => {
                warnings.push(
                    "Kept the script as operations to preserve statement scope and order.".into(),
                );
                actions.push(operations(sql));
                return Ok(());
            }
        }
    }
    for model in planned {
        if model.kind != "operations" && !model.replace {
            warnings.push(format!("Action {}: plain CREATE becomes a rebuildable Dataform model; review replacement of existing data.", actions.len()+1));
        }
        actions.push(model);
    }
    Ok(())
}

/// Each statement with its first token and the comments that precede it (its header).
fn statements<'a>(sql: &'a str, tokens: &'a [Token]) -> Vec<(&'a str, &'a Token, &'a str)> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut first = None;
    for token in tokens {
        if token.text == ";" {
            if let Some(head) = first.take() {
                result.push(statement(sql, start, token.span.start, head));
            }
            start = token.span.end;
        } else if first.is_none() {
            first = Some(token);
        }
    }
    if let Some(head) = first {
        result.push(statement(sql, start, sql.len(), head));
    }
    result
}

fn statement<'a>(
    sql: &'a str,
    start: usize,
    end: usize,
    head: &'a Token,
) -> (&'a str, &'a Token, &'a str) {
    (
        sql[start..end].trim(),
        head,
        sql[start..head.span.start].trim(),
    )
}

fn references(sql: &str, available: &HashSet<String>) -> Result<String, String> {
    let tokens = tokenize(sql).map_err(|_| "could not tokenize model query")?;
    let mut result = String::new();
    let mut cursor = 0;
    let mut extract_depths = Vec::new();
    let mut depth = 0usize;
    for (index, pair) in tokens.windows(2).enumerate() {
        if pair[0].text == "(" {
            depth += 1;
            if index > 0 && tokens[index - 1].is_keyword("EXTRACT") {
                extract_depths.push(depth);
            }
        } else if pair[0].text == ")" {
            if extract_depths.last() == Some(&depth) {
                extract_depths.pop();
            }
            depth = depth.saturating_sub(1);
        }
        if pair[0].is_keyword("FROM")
            && (extract_depths.last() == Some(&depth)
                || (index > 0 && tokens[index - 1].is_keyword("DISTINCT")))
        {
            continue;
        }
        if !pair[0].is_keyword("FROM") && !pair[0].is_keyword("JOIN") {
            continue;
        }
        let start = pair[1].span.start;
        let mut end = index + 1;
        while end + 2 < tokens.len() && tokens[end + 1].text == "." {
            end += 2;
        }
        if tokens
            .get(end + 1)
            .is_some_and(|next| matches!(next.text.as_str(), "(" | "-" | "@" | "$"))
        {
            continue;
        }
        let stop = tokens[end].span.end;
        let path = sql[start..stop].trim_matches('`');
        if start < cursor || !path.contains('.') || !available.contains(path) {
            continue;
        }
        result.push_str(&sql[cursor..start]);
        result.push_str(&format!("${{ref(\"{}\")}}", path.replace('.', "\", \"")));
        cursor = stop;
    }
    result.push_str(&sql[cursor..]);
    Ok(result)
}

fn reads_self(model: &ddl::Model) -> bool {
    token_reads(&model.query).0.iter().any(|table| {
        let parts = [
            Some(&table.name),
            table.dataset.as_ref(),
            table.project.as_ref(),
        ];
        model
            .target
            .iter()
            .rev()
            .zip(parts.into_iter().flatten())
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

fn guard(sql: &str) -> Result<(), String> {
    if [
        "${",
        "js {",
        "config {",
        "pre_operations {",
        "post_operations {",
        "incremental_where {",
        "input \"",
        "\\`",
        "\0",
    ]
    .iter()
    .any(|marker| sql.contains(marker))
        || has_separator(sql)
    {
        return Err("input contains reserved SQLX syntax; cannot safely embed it".into());
    }
    Ok(())
}

/// Whether a line holds only `---`. Strings, block comments and longer runs of dashes
/// (comment banners such as `-- -----` or `--------`) are ordinary SQL and do not count.
fn has_separator(sql: &str) -> bool {
    let Ok(tokens) = kumosql_sql::tokenize_with_trivia(sql) else {
        return false; // The caller reports the tokenizer error.
    };
    tokens.iter().any(|token| {
        token.is_comment()
            && token.text.trim_end() == "---"
            && sql[..token.span.start]
                .rsplit('\n')
                .next()
                .is_some_and(|before| before.trim().is_empty())
    })
}

fn fields(target: &[String], labels: [&str; 3]) -> Vec<String> {
    target
        .iter()
        .rev()
        .zip(labels)
        .map(|(part, label)| format!("{label}: \"{part}\""))
        .collect()
}

fn dependency(target: &[String]) -> String {
    let parts = fields(target, ["name", "dataset", "project"]);
    format!("dependencyTargets: [{{ {} }}]", parts.join(", "))
}

fn render(model: &ddl::Model, index: usize, previous: Option<String>) -> SqlxFile {
    let mut config = vec![format!("type: \"{}\"", model.kind)];
    config.extend(fields(&model.target, ["name", "schema", "database"]));
    config.extend(model.config.iter().cloned());
    config.extend(previous);
    let stem: String = model
        .target
        .last()
        .unwrap()
        .chars()
        .take(80)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    // Header comments follow the config block, so the file still opens with `config {`.
    let header = match model.header.as_str() {
        "" => String::new(),
        comments => format!("{comments}\n"),
    };
    SqlxFile {
        path: format!("definitions/{index:03}_{stem}.sqlx"),
        contents: format!(
            "config {{\n  {}\n}}\n\n{header}{}\n",
            config.join(",\n  "),
            model.query.trim()
        ),
    }
}
