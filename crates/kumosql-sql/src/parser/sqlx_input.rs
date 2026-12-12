//! Prepare SQLX for analysis only. Map tokens before parsing so the recorder,
//! script spans and diagnostics all use the same original byte coordinates.

use super::TokenRole;
use crate::error::{Result, SqlError};
use crate::sqlx::{
    content_sentinel, looks_like_sqlx, mask_sqlx, outside_sql_comments, split_sqlx_sections,
};
use crate::token::{Punct, Span, Token};
use regex::Regex;
use std::sync::OnceLock;

pub(super) fn ensure_compiled(sql: &str) -> Result<()> {
    static MASK: OnceLock<Regex> = OnceLock::new();
    let mask = MASK.get_or_init(|| {
        Regex::new(r"(?i)\$\{|__sqlx_(?:token_[0-9]+|[a-f0-9]{16})__").expect("valid regex")
    });
    if (mask.is_match(sql) && !outside_sql_comments(sql, mask).is_empty())
        || (sql.contains('{')
            && looks_like_sqlx(sql)
            && split_sqlx_sections(sql)?
                .iter()
                .any(|section| section.is_block()))
    {
        return Err(SqlError::Validation(
            "expected compiled SQL without SQLX blocks or placeholders".into(),
        ));
    }
    Ok(())
}

struct Edit {
    source: Span,
    replacement: Span,
    sentinel_end: usize,
}

fn original_offset(edits: &[Edit], offset: usize) -> usize {
    let count = edits.partition_point(|e| e.replacement.start <= offset);
    let Some(edit) = edits[..count].last() else {
        return offset;
    };
    if offset >= edit.replacement.end {
        return edit.source.end + (offset - edit.replacement.end);
    }
    // A synthesized prefix or suffix (WHERE, AND, ...) has zero source width.
    if offset < edit.sentinel_end {
        edit.source.start
    } else {
        edit.source.end
    }
}

pub(super) fn tokens(sql: &str, lex: fn(&str) -> Result<Vec<Token>>) -> Result<Vec<Token>> {
    if !sql.contains('{') || !looks_like_sqlx(sql) {
        return lex(sql);
    }

    // Lineage can deliberately quote an unresolved expression as a single name.
    // If every brace is in a quoted token or comment, this is already plain SQL.
    // An active interpolation either fails lexing at '$' or exposes a '{' token.
    if let Ok(tokens) = lex(sql) {
        if !tokens.iter().any(|token| token.is_punct(Punct::LBrace)) {
            return Ok(tokens);
        }
    }

    // Preserve byte positions and separation even when blocks contain non-ASCII JS.
    let mut body = String::with_capacity(sql.len());
    for section in split_sqlx_sections(sql)? {
        if section.is_block() {
            body.extend(std::iter::repeat_n(' ', section.text.len()));
        } else {
            body.push_str(&section.text);
        }
    }
    let masked = mask_sqlx(&body)?;
    // A caller can spell the same identifier as a content sentinel. Keep those
    // two distinct inputs from silently becoming equal in the analysis tree.
    let existing_names = body.contains("__").then(|| body.to_ascii_lowercase());
    let mut text = String::with_capacity(masked.masked.len());
    let mut edits = Vec::with_capacity(masked.restorations.len());
    let mut cursor = 0;
    let mut source_cursor = 0;
    let invalid = || SqlError::Sqlx("inconsistent interpolation mask".into());
    for item in &masked.restorations {
        // The text between two substitutions is unchanged. A clause replacement
        // can also contain keywords on either side of the actual placeholder.
        let start = cursor + (item.span.start - source_cursor);
        let end = if item.pattern == item.token {
            start + item.token.len()
        } else {
            Regex::new(&item.pattern)
                .map_err(|_| invalid())?
                .find_at(&masked.masked, start)
                .filter(|m| m.start() == start)
                .ok_or_else(invalid)?
                .end()
        };
        let replacement = masked.masked.get(start..end).ok_or_else(invalid)?;
        let at = replacement.find(&item.token).ok_or_else(invalid)?;
        text.push_str(&masked.masked[cursor..start]);
        let begin = text.len();
        text.push_str(&replacement[..at]);
        let opaque = content_sentinel(&item.original);
        if existing_names
            .as_ref()
            .is_some_and(|names| names.contains(&opaque))
        {
            return Err(SqlError::Sqlx(
                "SQLX placeholder collides with input".into(),
            ));
        }
        text.push_str(&opaque);
        let sentinel_end = text.len();
        text.push_str(&replacement[at + item.token.len()..]);
        edits.push(Edit {
            source: item.span,
            replacement: Span::new(begin, text.len()),
            sentinel_end,
        });
        source_cursor = item.span.end;
        cursor = end;
    }
    text.push_str(&masked.masked[cursor..]);
    let original = |s: Span| {
        Span::new(
            original_offset(&edits, s.start),
            original_offset(&edits, s.end),
        )
    };
    let mut tokens = lex(&text).map_err(|err| match err {
        SqlError::Lex { message, span, .. } => SqlError::lex(sql, original(span), message),
        other => other,
    })?;
    for token in &mut tokens {
        token.span = original(token.span);
    }
    Ok(tokens)
}

/// Return source spellings and omit the zero-width keywords generated by masking.
pub(super) fn restore_tokens(sql: &str, tokens: &mut Vec<Token>, roles: &mut Vec<TokenRole>) {
    let mut index = 0;
    roles.retain(|_| {
        let span = tokens[index].span;
        index += 1;
        !span.is_empty()
    });
    tokens.retain_mut(|token| {
        let span = token.span;
        let source = &sql[span.start..span.end];
        if token.text != source {
            source.clone_into(&mut token.text);
        }
        !span.is_empty()
    });
}
