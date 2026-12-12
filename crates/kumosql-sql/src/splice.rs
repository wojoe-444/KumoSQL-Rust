//! Source-preserving edits for a statement rendered from a rewritten syntax tree.

use crate::parser::{parse_script, ParsedScript, TokenRole};
use crate::token::{comments, CommentKind, Token, TokenKind};

fn keys(script: &ParsedScript) -> Vec<String> {
    script
        .tokens
        .iter()
        .zip(&script.roles)
        .map(|(token, role)| {
            if token.is_word() && *role != TokenRole::Identifier {
                token.text.to_ascii_uppercase()
            } else {
                token.text.clone()
            }
        })
        .collect()
}

fn append_comments(out: &mut String, displaced: &[Token]) {
    for comment in displaced {
        if !out.is_empty() && !out.ends_with(char::is_whitespace) {
            out.push(' ');
        }
        out.push_str(&comment.text);
        if comment.kind == TokenKind::Comment(CommentKind::Block) {
            out.push(' ');
        } else {
            out.push('\n');
        }
    }
}

/// Splice a printer's comment-free statement into its original source. Equal token runs
/// keep their internal layout. Each gap between runs owns its trivia exactly once,
/// including gaps at the ends and insertions between two adjacent source tokens.
pub fn splice_statement(source: &str, rendered: &str) -> Result<String, String> {
    let src = parse_script(source).map_err(|e| e.to_string())?;
    let tgt = parse_script(rendered).map_err(|e| e.to_string())?;
    if src.statements.len() != 1 || tgt.statements.len() != 1 {
        return Err("expected one statement on each side of the edit".into());
    }
    let before = comments(source).map_err(|e| e.to_string())?;
    let ops = similar::capture_diff_slices(similar::Algorithm::Myers, &keys(&src), &keys(&tgt));
    let mut out = String::with_capacity(source.len());
    let mut new_end = 0;
    let mut remaining = before.as_slice();
    // Use the diff only for anchors. The intervening SQL always comes from the printer,
    // so even multiple insert/delete operations cannot consume the same trivia twice.
    let runs = ops.iter().filter_map(|op| {
        let (tag, old, new) = op.as_tag_tuple();
        (tag == similar::DiffTag::Equal).then(|| {
            (
                src.tokens[old.start].span.start..src.tokens[old.end - 1].span.end,
                tgt.tokens[new.start].span.start..tgt.tokens[new.end - 1].span.end,
            )
        })
    });
    for (old, new) in runs.chain(std::iter::once((
        source.len()..source.len(),
        rendered.len()..rendered.len(),
    ))) {
        let displaced = remaining.partition_point(|t| t.span.end <= old.start);
        append_comments(&mut out, &remaining[..displaced]);
        let gap = &rendered[new_end..new.start];
        if displaced > 0 {
            out.push_str(gap.trim_start());
        } else {
            out.push_str(gap);
        }
        out.push_str(&source[old.clone()]);
        remaining = &remaining[remaining.partition_point(|t| t.span.end <= old.end)..];
        new_end = new.end;
    }

    // Adjacency can affect lexing (for example, two minus signs start a comment).
    // Check both the tree and the ordered comment sequence, including repeated comments.
    let valid = |text: &str| {
        parse_script(text).is_ok_and(|p| p.statements == tgt.statements)
            && comments(text).is_ok_and(|after| {
                after
                    .iter()
                    .map(|t| &t.text)
                    .eq(before.iter().map(|t| &t.text))
            })
    };
    if !valid(&out) {
        // Some token boundaries cannot take trivia. Keep the printer's layout intact
        // and put comments at the statement boundary, still inside this statement's edit.
        out.clear();
        append_comments(&mut out, &before);
        out.push_str(rendered);
        if !valid(&out) {
            return Err("could not retain the statement and its comments".into());
        }
    }
    Ok(out)
}
