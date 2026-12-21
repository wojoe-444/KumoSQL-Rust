//! Offline GoogleSQL to Dataform conversion. No files are written or SQL executed.

mod ddl;
mod input;
pub mod project;

pub use project::{
    ConfigField, Enrichment, FieldSource, ModelDraft, ModelReport, Project, ProjectReport, Reuse,
    Rewrite, Violation,
};

use kumosql_sql::{scripts::token_reads, tokenize, Token};
use serde::Serialize;
use std::{borrow::Cow, collections::HashSet};

/// Proposed Dataform definitions, in source order. Review warnings before deploying.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conversion {
    pub files: Vec<SqlxFile>,
    pub warnings: Vec<String>,
    /// What the project changed, when [`convert_with`] was given one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_changes: Option<ProjectReport>,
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
/// A `${` inside a SQL comment is written `$ {`, with a warning. The error names
/// what was refused and never quotes the SQL.
pub fn convert(input: &str) -> Result<Conversion, String> {
    convert_with(input, None)
}

/// [`convert`] for a project: tables the project declares become `ref()` calls in its style, and
/// each model gets the config the project can fill in with its sources and any existing model
/// that already returns the query ([`Project`]). Without a project this is [`convert`] exactly.
/// Nothing is written and no SQL runs.
pub fn convert_with(
    input: &str,
    mut project: Option<&mut dyn Project>,
) -> Result<Conversion, String> {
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
    let mut reports = Vec::new();
    for (index, mut model) in actions.into_iter().enumerate() {
        let mut extra = Vec::new();
        let mut report = None;
        if model.kind != "operations" {
            let original = model.query.clone();
            let own = model.target.clone();
            let (query, rewrites) = references(
                &model.query,
                &available,
                project.as_deref().map(|p| (p, own.as_slice())),
            )?;
            model.query = query;
            if let Some(project) = project.as_deref_mut() {
                let enrichment = project.enrich(&ModelDraft {
                    index: index + 1,
                    target: &own,
                    kind: model.kind,
                    sql: &original,
                    config: &model.config,
                });
                extra = enrichment.config;
                warnings.extend(enrichment.warnings);
                report = Some(ModelReport {
                    path: String::new(),
                    target: own.join("."),
                    undeclared_tables: undeclared(&original, &available, &own, &rewrites),
                    rewritten_references: rewrites
                        .into_iter()
                        .map(|r| Rewrite {
                            from: r.from,
                            to: r.to,
                        })
                        .collect(),
                    config: enrichment.fields,
                    reuse: enrichment.reuse,
                    convention_violations: enrichment.violations,
                });
            }
            available.insert(model.target.join("."));
        }
        if model.target.is_empty() {
            let mut name = format!("kumo_operations_{:03}", index + 1);
            while reserved.contains(&name) {
                name.push('_');
            }
            model.target.push(name);
        }
        let file = render(&model, index + 1, previous, &extra);
        if let Some(mut report) = report {
            report.path = file.path.clone();
            reports.push(report);
        }
        files.push(file);
        previous = Some(dependency(&model.target));
    }
    let project = project.map(|project| {
        let (reference_style, style_evidence) = project.style();
        let mut undeclared: Vec<String> = reports
            .iter()
            .flat_map(|m| m.undeclared_tables.iter().cloned())
            .collect();
        undeclared.sort();
        undeclared.dedup();
        ProjectReport {
            reference_style,
            style_evidence,
            models: reports,
            undeclared_tables: undeclared,
        }
    });
    Ok(Conversion {
        files,
        warnings,
        project_changes: project,
    })
}

/// A table reference that became a `ref()`.
struct Rewritten {
    /// The reference as written, backticks and all.
    from: String,
    to: String,
    /// The parts, lower-cased and joined by dots.
    key: String,
}

/// The tables `sql` reads that stayed raw: not an earlier generated model, not the model itself,
/// not rewritten to a `ref()`. Sorted, as written.
fn undeclared(
    sql: &str,
    available: &HashSet<String>,
    own: &[String],
    rewritten: &[Rewritten],
) -> Vec<String> {
    let done: HashSet<String> = rewritten.iter().map(|r| r.key.clone()).collect();
    let earlier: HashSet<String> = available.iter().map(|k| k.to_lowercase()).collect();
    let own = own.join(".").to_lowercase();
    let mut out: Vec<String> = token_reads(sql)
        .0
        .iter()
        .map(|table| {
            [table.project.as_deref(), table.dataset.as_deref()]
                .into_iter()
                .flatten()
                .chain([table.name.as_str()])
                .collect::<Vec<_>>()
                .join(".")
        })
        .filter(|path| {
            let key = path.to_lowercase();
            !done.contains(&key) && !earlier.contains(&key) && key != own
        })
        .collect();
    out.sort();
    out.dedup();
    out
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
    let sql = defuse_comments(unit.sql.trim());
    if matches!(sql, Cow::Owned(_)) && !warnings.iter().any(|w| w == DEFUSED_WARNING) {
        warnings.push(DEFUSED_WARNING.into());
    }
    let sql = sql.as_ref();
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

/// Words that end a table reference: what follows `FROM t` that is not an alias.
const CLAUSE_WORDS: &[&str] = &[
    "WHERE",
    "GROUP",
    "ORDER",
    "LIMIT",
    "HAVING",
    "QUALIFY",
    "WINDOW",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "CROSS",
    "NATURAL",
    "ON",
    "USING",
    "OUTER",
    "FOR",
    "TABLESAMPLE",
    "PIVOT",
    "UNPIVOT",
    "WITH",
    "SELECT",
    "LATERAL",
];

/// The index of the last token of the dotted name that starts at `start`.
fn path_end(tokens: &[Token], start: usize) -> usize {
    let mut end = start;
    while end + 2 < tokens.len() && tokens[end + 1].text == "." {
        end += 2;
    }
    end
}

/// Write a `ref()` for each table a model's query reads from an earlier generated model, and,
/// with a project, for each table the project declares (also the tables of a comma join).
fn references(
    sql: &str,
    available: &HashSet<String>,
    project: Option<(&dyn Project, &[String])>,
) -> Result<(String, Vec<Rewritten>), String> {
    let tokens = tokenize(sql).map_err(|_| "could not tokenize model query")?;
    // Unqualified names that are tables, not WITH tables.
    let bare: HashSet<String> = token_reads(sql)
        .0
        .iter()
        .filter(|table| table.project.is_none() && table.dataset.is_none())
        .map(|table| table.name.to_lowercase())
        .collect();
    let mut result = String::new();
    let mut cursor = 0;
    let mut rewrites = Vec::new();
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
        let mut at = index + 1;
        loop {
            let end = path_end(&tokens, at);
            if tokens
                .get(end + 1)
                .is_some_and(|next| matches!(next.text.as_str(), "(" | "-" | "@" | "$" | "*"))
            {
                break;
            }
            let start = tokens[at].span.start;
            let stop = tokens[end].span.end;
            let raw = &sql[start..stop];
            let path = raw.trim_matches('`');
            let parts: Vec<String> = path
                .split('.')
                .map(|part| part.trim_matches('`').to_string())
                .collect();
            let replacement = if start < cursor {
                None
            } else if path.contains('.') && available.contains(path) {
                Some(format!("${{ref(\"{}\")}}", path.replace('.', "\", \"")))
            } else if let Some((project, own)) = project.filter(|_| {
                (1..=3).contains(&parts.len())
                    && parts.iter().all(|part| {
                        !part.is_empty() && !part.contains(['"', '\\', '$', '{', '}', '`'])
                    })
                    && (parts.len() > 1 || bare.contains(&parts[0].to_lowercase()))
            }) {
                project.reference(&parts, own)
            } else {
                None
            };
            if let Some(replacement) = replacement {
                result.push_str(&sql[cursor..start]);
                result.push_str(&replacement);
                cursor = stop;
                if project.is_some() {
                    rewrites.push(Rewritten {
                        from: raw.to_string(),
                        to: replacement,
                        key: parts.join(".").to_lowercase(),
                    });
                }
            }
            // `FROM a AS x, b AS y`: step over the alias to the comma.
            let mut next = end + 1;
            if tokens.get(next).is_some_and(|t| t.is_keyword("AS")) {
                next += 2;
            } else if tokens
                .get(next)
                .is_some_and(|t| t.is_word() && !CLAUSE_WORDS.iter().any(|word| t.is_keyword(word)))
            {
                next += 1;
            }
            if tokens.get(next).is_some_and(|t| t.text == ",") && next + 1 < tokens.len() {
                at = next + 1;
            } else {
                break;
            }
        }
    }
    result.push_str(&sql[cursor..]);
    Ok((result, rewrites))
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

const DEFUSED_WARNING: &str =
    "Wrote `${` inside SQL comments as `$ {`, so Dataform cannot read it as an interpolation.";

/// `sql` with each `${` inside a comment written `$ {`: owned only when something changed.
/// Dataform does not read `#` as a comment, so it would evaluate one there; `--` and `/* */`
/// comments are rewritten too, so the file does not depend on how a compiler reads them.
fn defuse_comments(sql: &str) -> Cow<'_, str> {
    if !sql.contains("${") {
        return Cow::Borrowed(sql);
    }
    let Ok(comments) = kumosql_sql::token::comments(sql) else {
        return Cow::Borrowed(sql); // `guard` then refuses the `${`.
    };
    let mut out = String::new();
    let mut cursor = 0;
    for comment in comments {
        let (start, end) = (comment.span.start, comment.span.end);
        if sql[start..end].contains("${") {
            out.push_str(&sql[cursor..start]);
            out.push_str(&sql[start..end].replace("${", "$ {"));
            cursor = end;
        }
    }
    if cursor == 0 {
        return Cow::Borrowed(sql);
    }
    out.push_str(&sql[cursor..]);
    Cow::Owned(out)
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

fn render(
    model: &ddl::Model,
    index: usize,
    previous: Option<String>,
    extra: &[String],
) -> SqlxFile {
    let mut config = vec![format!("type: \"{}\"", model.kind)];
    config.extend(fields(&model.target, ["name", "schema", "database"]));
    config.extend(model.config.iter().cloned());
    config.extend(extra.iter().cloned());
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
