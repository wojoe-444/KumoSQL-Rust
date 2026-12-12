//! SQLX at the in-memory lineage boundaries. Resolve actions before tracing so table
//! aliases, catalog lookups and probe addresses all refer to the same parsed query.

use std::borrow::Cow;

use kumosql_sql::token::{escape_identifier, escape_string};
use kumosql_sql::{looks_like_sqlx, mask_sqlx, tokenize_with_trivia, SqlxConfig, TokenKind};

use crate::error::{PipelineError, Result};
use crate::loader::read_sqlx;
use crate::pipeline::Pipeline;
use crate::schema_file::SchemaFile;
use crate::templates::{render, RefResolver};
use crate::types::{Model, ModelKind, PipelineDiagnostic, Target};

fn resolver(pipeline: &Pipeline) -> RefResolver {
    let mut refs = RefResolver {
        default_database: pipeline.default_project.clone(),
        default_schema: pipeline.default_dataset.clone(),
        vars: pipeline.vars.clone(),
        ..RefResolver::default()
    };
    for model in pipeline.models.values() {
        refs.known
            .entry(model.name.clone())
            .or_default()
            .push(model.target.clone());
    }
    for source in pipeline.sources.values() {
        refs.known
            .entry(source.name.clone())
            .or_default()
            .push(source.clone());
    }
    refs
}

fn invalid() -> PipelineError {
    PipelineError::Invalid("the SQLX query could not be read".into())
}

pub(crate) fn is_sqlx(sql: &str) -> bool {
    let sql = sql.trim_start_matches('\u{feff}');
    // A marker inside a SQL comment or literal must not turn a script into one action.
    // Outside quotes the SQL lexer rejects `$`, and block braces are punctuation.
    looks_like_sqlx(sql)
        && !kumosql_sql::tokenize(sql).is_ok_and(|tokens| {
            !tokens
                .iter()
                .any(|t| t.is_punct(kumosql_sql::token::Punct::LBrace))
        })
}

fn read(sql: &str) -> Result<(SqlxConfig, String)> {
    let (config, sections, _) =
        read_sqlx(sql.trim_start_matches('\u{feff}')).map_err(|_| invalid())?;
    Ok((config, sections.body))
}

fn target(config: &SqlxConfig, refs: &RefResolver, fallback: &str) -> Target {
    Target::new(
        config.database.as_ref().unwrap_or(&refs.default_database),
        config.schema.as_ref().unwrap_or(&refs.default_schema),
        config.name.as_deref().unwrap_or(fallback),
    )
}

/// Keep unresolved JavaScript opaque, including in the public draft AST. The masker
/// supplies any connective a `when` needs. Quote the original as one identifier, so
/// the SQL parser cannot interpret JavaScript as SQL or expose a generated column.
fn opaque_sql(sql: String, expressions: &mut Vec<String>) -> Result<String> {
    if !sql.contains("${") {
        return Ok(sql);
    }
    let masked = mask_sqlx(&sql).map_err(|_| invalid())?;
    if masked.restorations.is_empty() {
        return Ok(sql);
    }
    let mut pending = masked.restorations.into_iter().peekable();
    let mut result = String::with_capacity(sql.len());
    for token in tokenize_with_trivia(&masked.masked).map_err(|_| invalid())? {
        let mut text = token.text;
        let mut quote = false;
        while let Some(item) = pending.next_if(|r| text.contains(&r.token)) {
            let replacement = match token.kind {
                TokenKind::Word => {
                    quote = true;
                    escape_identifier(&item.original)
                }
                TokenKind::QuotedIdentifier(_) => escape_identifier(&item.original),
                TokenKind::String {
                    quote, raw: false, ..
                }
                | TokenKind::Bytes {
                    quote, raw: false, ..
                } => escape_string(&item.original, quote),
                _ => item.original.clone(),
            };
            text = text.replacen(&item.token, &replacement, 1);
            expressions.push(item.original);
        }
        if quote {
            result.push_str(&format!("`{text}`"));
        } else {
            result.push_str(&text);
        }
    }
    if pending.next().is_some() {
        return Err(invalid());
    }
    Ok(result)
}

pub(crate) fn query_sql<'a>(sql: &'a str, pipeline: Option<&Pipeline>) -> Result<Cow<'a, str>> {
    if !is_sqlx(sql) {
        return Ok(Cow::Borrowed(sql));
    }
    let (config, body) = read(sql)?;
    let refs = pipeline.map(resolver).unwrap_or_default();
    let own = if config.name.is_some() {
        target(&config, &refs, "")
    } else {
        // A draft has no file stem. Don't bind self() to an unrelated project table.
        Target::from_key("${self()}")
    };
    let incremental = config.effective_type() == "incremental";
    let rendered = render(&body, &refs, &own, incremental);
    opaque_sql(rendered.sql, &mut Vec::new()).map(Cow::Owned)
}

pub(crate) fn standalone(sql: &str, schema: Option<&SchemaFile>) -> Option<Pipeline> {
    if !is_sqlx(sql) {
        return None;
    }
    let mut pipeline = Pipeline {
        limits: crate::LineageLimits::from_env(),
        ..Pipeline::default()
    };
    let Ok((config, body)) = read(sql) else {
        pipeline.diagnostics.push(parse_error("query"));
        return Some(pipeline);
    };
    let own = target(&config, &RefResolver::default(), "query");
    let mut model = Model::new(own, ModelKind::Sql, sql);
    if let Some(schema) = schema {
        pipeline.merge_source_schema(schema.to_source_schema());
        pipeline.sources.remove(&model.key());
    }
    if prepare_model(&mut model, &resolver(&pipeline), config, &body).is_err() {
        pipeline.diagnostics.push(parse_error(&model.key()));
    } else {
        pipeline.models.insert(model.key(), model);
    }
    Some(pipeline)
}

fn parse_error(key: &str) -> PipelineDiagnostic {
    PipelineDiagnostic::new(key, "sqlx_parse_error", "the SQLX query could not be read")
}

/// Wait until all model and source names are known before resolving short refs.
pub(crate) fn prepare_models(pipeline: &mut Pipeline) {
    let keys: Vec<_> = pipeline
        .models
        .iter()
        .filter(|(_, model)| model.raw_text == model.sql && is_sqlx(&model.sql))
        .map(|(key, _)| key.clone())
        .collect();
    if keys.is_empty() {
        return;
    }
    let refs = resolver(pipeline);
    for key in keys {
        let model = pipeline.models.get_mut(&key).expect("listed model");
        if read(&model.sql)
            .and_then(|(config, body)| prepare_model(model, &refs, config, &body))
            .is_err()
        {
            pipeline.diagnostics.push(parse_error(&key));
        }
    }
}

fn prepare_model(
    model: &mut Model,
    refs: &RefResolver,
    config: SqlxConfig,
    body: &str,
) -> Result<()> {
    let full = render(body, refs, &model.target, false);
    let mut expressions = Vec::new();
    let sql = opaque_sql(full.sql, &mut expressions)?;
    let mut dependencies = full.refs;
    if full.has_incremental {
        let inc = render(body, refs, &model.target, true);
        let incremental = opaque_sql(inc.sql, &mut expressions)?;
        model.incremental_query = (sql != incremental).then_some(incremental);
        model.incremental_conditions = inc.incremental_conditions;
        dependencies.extend(inc.refs);
    }
    for dependency in dependencies {
        if !model.dependencies.contains(&dependency) {
            model.dependencies.push(dependency);
        }
    }
    if let Some(kind) = config.action_type.as_deref().and_then(ModelKind::parse) {
        model.kind = kind;
    }
    model.sql = sql;
    model.masked_expressions = expressions;
    Ok(())
}
