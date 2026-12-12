//! Prepare Dataform text once, before any catalog lookup, check or diagnostic.
use std::borrow::Cow;

use kumosql_sql::printer::ident_to_sql;
use kumosql_sql::sqlx::{is_relation_reference, RefFunction, SqlxSectionKind};
use kumosql_sql::token::{escape_identifier, Punct};
use kumosql_sql::{
    looks_like_sqlx, mask_sqlx, parse_sqlx_config, split_sqlx_sections, tokenize, Ident, Result,
    Span, SqlError, TableName, TokenKind,
};
use regex::Regex;

pub(crate) struct Input<'a> {
    pub sql: Cow<'a, str>,
    // (analysis span, source span) of each interpolation. Blocks are replaced by equal-length
    // whitespace, so other offsets are relative to the end of the preceding interpolation.
    replacements: Vec<(Span, Span)>,
}

impl Input<'_> {
    pub fn source_offset(&self, offset: usize) -> Option<usize> {
        let n = self
            .replacements
            .partition_point(|(span, _)| span.start <= offset);
        if n == 0 {
            return Some(offset);
        }
        let (span, original) = self.replacements[n - 1];
        Some(original.end + offset.checked_sub(span.end)?)
    }
}

// A readable label, never the JavaScript body or the parser's internal sentinel. Distinguish
// occurrences so unrelated dynamic columns don't look like duplicate aliases.
pub(crate) fn dynamic(name: &str) -> bool {
    name.contains("<SQLX expression ") || name == "${self()}"
}

pub(crate) fn prepare(source: &str) -> Result<Input<'_>> {
    let text = source.strip_prefix('\u{feff}').unwrap_or(source);
    // A brace in a GoogleSQL literal or comment alone doesn't make the query SQLX. The
    // ordinary lexer rejects an unquoted dollar sign and exposes block braces as tokens.
    if !looks_like_sqlx(text)
        || tokenize(text).is_ok_and(|tokens| {
            !tokens.iter().any(|t| {
                t.is_punct(Punct::LBrace)
                    || matches!(&t.kind, TokenKind::QuotedIdentifier(s) if s.contains("${"))
            })
        })
    {
        return Ok(Input {
            sql: Cow::Borrowed(source),
            replacements: Vec::new(),
        });
    }
    let mut body = " ".repeat(source.len() - text.len());
    let mut self_table = None;
    for section in split_sqlx_sections(text)? {
        if !section.is_block() {
            body.push_str(&section.text);
            continue;
        }
        if section.kind == SqlxSectionKind::Config {
            if let Ok(config) = parse_sqlx_config(&section.text) {
                self_table = config.name.map(|name| {
                    TableName {
                        project: config.database,
                        dataset: config.schema,
                        name,
                    }
                    .dotted()
                });
            }
        }
        body.extend(
            section
                .text
                .bytes()
                .map(|b| if b == b'\n' { '\n' } else { ' ' }),
        );
    }
    let masked = mask_sqlx(&body)?;
    let tokens = tokenize(&masked.masked)?;
    let mut sql = String::with_capacity(body.len());
    let mut replacements = Vec::new();
    let mut cursor = 0;
    for (index, item) in masked.restorations.iter().enumerate() {
        // The shared masker supplies the clause/connective belonging to a when() call.
        let range = Regex::new(&item.pattern)
            .ok()
            .and_then(|pattern| pattern.find_at(&masked.masked, cursor))
            .ok_or_else(|| SqlError::Sqlx("cannot locate SQLX interpolation".into()))?;
        sql.push_str(&masked.masked[cursor..range.start()]);
        let start = sql.len();
        let pos = range.start()
            + range
                .as_str()
                .find(&item.token)
                .ok_or_else(|| SqlError::Sqlx("cannot locate SQLX token".into()))?;
        let token = tokens
            .get(tokens.partition_point(|t| t.span.end <= pos))
            .filter(|t| t.span.start <= pos);
        let label = format!("<SQLX expression {}>", index + 1);
        // A partly generated identifier (events_${suffix}) is unknown as a whole. Quote
        // the word once even if it contains several interpolations.
        if let Some(word) = token.filter(|t| t.is_word() && t.text != item.token) {
            if word.span.start >= cursor {
                sql.insert(start - (pos - word.span.start), '`');
            }
            sql.push_str(&label);
            cursor = range.end();
            let mut original = item.span;
            let tail = &masked.masked[cursor..word.span.end];
            if !masked
                .restorations
                .get(index + 1)
                .is_some_and(|next| tail.contains(&next.token))
            {
                sql.push_str(tail);
                sql.push('`');
                cursor = word.span.end;
                original.end += tail.len();
            }
            replacements.push((Span::new(start, sql.len()), original));
            continue;
        }
        let target = masked
            .refs
            .iter()
            .find(|call| call.token == item.token && !call.nested)
            .filter(|_| is_relation_reference(&item.original))
            .and_then(|call| {
                if call.function == RefFunction::SelfRef {
                    return Some(self_table.clone().unwrap_or_else(|| "${self()}".into()));
                }
                let target = call.target()?;
                Some(
                    TableName {
                        project: target.database,
                        dataset: target.schema,
                        name: target.name,
                    }
                    .dotted(),
                )
            });
        let replacement = match token {
            Some(t) if t.text == item.token => ident_to_sql(&Ident::new(target.unwrap_or(label))),
            Some(t) if matches!(t.kind, TokenKind::QuotedIdentifier(_)) => {
                escape_identifier(&target.unwrap_or(label))
            }
            // A string, bytes literal or comment: never interpolate JavaScript into SQL.
            _ => label,
        };
        sql.push_str(&range.as_str().replace(&item.token, &replacement));
        replacements.push((Span::new(start, sql.len()), item.span));
        cursor = range.end();
    }
    sql.push_str(&masked.masked[cursor..]);
    Ok(Input {
        sql: Cow::Owned(sql),
        replacements,
    })
}
