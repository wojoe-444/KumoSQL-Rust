//! Source-preserving edits for a statement rendered from a rewritten syntax tree.

use crate::parser::{parse_script, ParsedScript, TokenRole};
use crate::token::{comments, CommentKind, Token, TokenKind};
use indexmap::IndexMap;
use similar::{capture_diff, Algorithm, DiffOp};
use std::ops::Range;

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

fn unique_fragments<'a>(
    script: &ParsedScript,
    keys: &'a [String],
) -> IndexMap<&'a [String], Option<Range<usize>>> {
    let mut fragments = IndexMap::new();
    let mut end = keys.len();
    for (start, role) in script.roles.iter().enumerate().rev() {
        if *role != TokenRole::Keyword {
            continue;
        }
        let stop = end - usize::from(keys[end - 1] == ",");
        if stop > start + 1 {
            fragments
                .entry(&keys[start..stop])
                .and_modify(|index| *index = None)
                .or_insert(Some(start..end));
        }
        end = start;
    }
    fragments
}

fn anchored_diff(src: &ParsedScript, tgt: &ParsedScript, comments: &[Token]) -> Vec<DiffOp> {
    let old = keys(src);
    let new = keys(tgt);
    if comments.is_empty() {
        return similar::capture_diff_slices(Algorithm::Myers, &old, &new);
    }
    let targets = unique_fragments(tgt, &new);
    let mut ops = Vec::new();
    let (mut left, mut right) = (0, 0);
    for (fragment, range) in unique_fragments(src, &old).into_iter().rev() {
        let (Some(range), Some(Some(target))) = (range, targets.get(fragment)) else {
            continue;
        };
        if target.start < right {
            continue;
        }
        let comment =
            comments.partition_point(|token| token.span.end <= src.tokens[range.start].span.start);
        let Some(note) = comments.get(comment) else {
            break;
        };
        if src
            .tokens
            .get(range.end)
            .is_some_and(|boundary| boundary.span.start < note.span.end)
        {
            continue;
        }
        ops.extend(capture_diff(
            Algorithm::Myers,
            &old,
            left..range.start,
            &new,
            right..target.start,
        ));
        let len = range.len().min(target.len());
        ops.push(DiffOp::Equal {
            old_index: range.start,
            new_index: target.start,
            len,
        });
        left = range.end;
        right = target.start + len;
    }
    ops.extend(capture_diff(
        Algorithm::Myers,
        &old,
        left..old.len(),
        &new,
        right..new.len(),
    ));
    ops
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
    let ops = anchored_diff(&src, &tgt, &before);
    let mut out = String::with_capacity(source.len());
    let mut new_end = 0;
    let mut remaining = before.as_slice();
    // Use the diff only for anchors. The intervening SQL always comes from the printer,
    // so even multiple insert/delete operations cannot consume the same trivia twice.
    let mut previous = None;
    let runs = ops.iter().filter_map(|op| {
        let (tag, old, new) = op.as_tag_tuple();
        (tag == similar::DiffTag::Equal).then(|| {
            let contiguous = previous == Some((old.start, new.start));
            previous = Some((old.end, new.end));
            let start = if contiguous {
                src.tokens[old.start - 1].span.end
            } else {
                src.tokens[old.start].span.start
            };
            let target = if contiguous {
                tgt.tokens[new.start - 1].span.end
            } else {
                tgt.tokens[new.start].span.start
            };
            (
                start..src.tokens[old.end - 1].span.end,
                target..tgt.tokens[new.end - 1].span.end,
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
