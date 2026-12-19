//! Unchanged Dataform template expressions as shared opaque symbols.
//!
//! A model that holds `${helper.start()}` cannot be proven against an edited copy of itself:
//! the expression can expand to any SQL, so [`prove_equivalent`] stops at the mask. When the
//! same expression, spelled identically, sits in a scalar position on both sides, the edit
//! under test does not touch it. This layer replaces each such expression by a call of an
//! opaque, deterministic routine named after a hash of its source text, proves the substituted
//! SQL, and restores the source text in the result.
//!
//! It runs before the pinned prover code, so the pinned code never sees a mask it would have
//! to read. What the proof rests on is added to the result as an assumption that names the
//! expression, so admission treats the proof as conditional and the strict default refuses it.
//!
//! Rules:
//!
//! * the expression must appear (spelled identically) on both sides, and every occurrence on
//!   both sides must sit in a scalar-expression position: not in a string literal, a table
//!   position, or glued to other text;
//! * an expression that reads the file or the incremental context (`self()`, `name()`, `ctx`,
//!   `incremental()`, `when(...)`, the file name, dates, randomness) is never shared;
//! * if any expression cannot be shared, nothing is substituted and the unsubstituted proof
//!   decides, with the unknown naming the expressions and why;
//! * nothing is assumed about the value, so a pair that depends on it (`x > 0` against
//!   `x >= 1`) is not proven, and a difference that exists only for some values is not
//!   reported as a counterexample.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::sqlx::{is_relation_reference, mask_sqlx, split_sqlx_sections, SqlxSectionKind};
use kumosql_sql::token::Punct;
use kumosql_sql::{tokenize, TokenKind};
use sha2::{Digest, Sha256};

use crate::equivalence::{prove_equivalent, EquivalenceResult, EquivalenceStatus, ProveOptions};
use crate::util::fingerprint;
use crate::verdict_reason::{
    ReasonLocation, Resolution, ResolutionKind, UnknownReasonCode, VerdictReason,
};

const SYMBOL_PREFIX: &str = "kumo_shared_";
const SHOWN: usize = 80;

/// [`prove_equivalent`], reading a template expression that is unchanged between the two
/// sources as a shared opaque value. Falls back to [`prove_equivalent`] on every input it
/// does not recognize, so it never proves less than that function does.
pub fn prove_equivalent_shared(left: &str, right: &str, opts: &ProveOptions) -> EquivalenceResult {
    if left == right || !(left.contains("${") || right.contains("${")) {
        return prove_equivalent(left, right, opts);
    }
    let (Some(l), Some(r)) = (Side::read(left), Side::read(right)) else {
        return prove_equivalent(left, right, opts);
    };
    if l.items.is_empty() && r.items.is_empty() {
        return prove_equivalent(left, right, opts);
    }
    let verdicts = classify(&l, &r);
    let blocked: Vec<&Verdict> = verdicts.iter().filter(|v| v.blocked.is_some()).collect();
    if !blocked.is_empty() {
        let result = prove_equivalent(left, right, opts);
        return annotate(result, &blocked);
    }
    let symbols: BTreeMap<String, String> = verdicts
        .iter()
        .map(|v| (v.original.clone(), symbol(&v.original)))
        .collect();
    let result = prove_equivalent(&l.substitute(&symbols), &r.substitute(&symbols), opts);
    restore(result, &symbols)
}

/// One template expression outside any relation reference.
struct Item {
    original: String,
    start: usize,
    end: usize,
    scalar: bool,
}

struct Side {
    text: String,
    items: Vec<Item>,
}

impl Side {
    fn read(text: &str) -> Option<Side> {
        let (offset, body) = sql_body(text)?;
        if !body.contains("${") {
            return Some(Side {
                text: text.to_owned(),
                items: Vec::new(),
            });
        }
        let masked = mask_sqlx(body).ok()?;
        let tokens = tokenize(&masked.masked).ok()?;
        let scalar = scalar_positions(&tokens);
        let items = masked
            .restorations
            .iter()
            .filter(|item| !is_relation_reference(&item.original))
            .map(|item| {
                let at = tokens
                    .iter()
                    .position(|t| t.kind == TokenKind::Word && t.text == item.token);
                Item {
                    original: item.original.clone(),
                    start: offset + item.span.start,
                    end: offset + item.span.end,
                    scalar: !item.whole
                        && masked.masked.matches(&item.token).count() == 1
                        && at.is_some_and(|i| scalar[i]),
                }
            })
            .collect();
        Some(Side {
            text: text.to_owned(),
            items,
        })
    }

    fn substitute(&self, symbols: &BTreeMap<String, String>) -> String {
        let mut out = self.text.clone();
        let mut spans: Vec<&Item> = self.items.iter().collect();
        spans.sort_by_key(|item| std::cmp::Reverse(item.start));
        for item in spans {
            out.replace_range(
                item.start..item.end,
                &format!("{}()", symbols[&item.original]),
            );
        }
        out
    }
}

/// The offset and text of the SQL section of a SQLX file, or of plain SQL.
fn sql_body(text: &str) -> Option<(usize, &str)> {
    if !kumosql_sql::looks_like_sqlx(text) {
        return Some((0, text));
    }
    let mut found = None;
    for section in split_sqlx_sections(text).ok()? {
        if section.kind == SqlxSectionKind::Sql && !section.text.trim().is_empty() {
            if found.is_some() {
                return None;
            }
            found = Some((
                section.span.start,
                &text[section.span.start..section.span.end],
            ));
        }
    }
    found
}

fn symbol(original: &str) -> String {
    let digest = hex::encode(Sha256::digest(original.as_bytes()));
    format!("{SYMBOL_PREFIX}{}", &digest[..16])
}

struct Verdict {
    original: String,
    /// Why the expression is not shared, or `None`.
    blocked: Option<String>,
    on_left: bool,
    on_right: bool,
}

fn classify(l: &Side, r: &Side) -> Vec<Verdict> {
    let mut seen: BTreeMap<&str, (bool, bool, bool)> = BTreeMap::new();
    for (side, is_left) in [(l, true), (r, false)] {
        for item in &side.items {
            let entry = seen.entry(&item.original).or_insert((false, false, true));
            if is_left {
                entry.0 = true;
            } else {
                entry.1 = true;
            }
            entry.2 &= item.scalar;
        }
    }
    let mut by_symbol: BTreeMap<String, &str> = BTreeMap::new();
    seen.into_iter()
        .map(|(original, (on_left, on_right, scalar))| {
            let collision = by_symbol
                .insert(symbol(original), original)
                .is_some_and(|prev| prev != original);
            let blocked = if let Some(why) = file_dependent(original) {
                Some(format!(
                    "it can render different SQL per file or run ({why}), so it is never shared"
                ))
            } else if original.contains(SYMBOL_PREFIX) || collision {
                Some("its name clashes with the shared-symbol names".to_owned())
            } else if !on_left || !on_right {
                let side = if on_left { "left" } else { "right" };
                Some(format!(
                    "it appears only on the {side} side, so the two sides may render different SQL"
                ))
            } else if !scalar {
                Some(
                    "it is not in a scalar-expression position everywhere (a string literal, a table position or text glued to it)"
                        .to_owned(),
                )
            } else {
                None
            };
            Verdict {
                original: original.to_owned(),
                blocked,
                on_left,
                on_right,
            }
        })
        .collect()
}

/// Identifiers that make an expression depend on the file or the incremental context.
const FILE_DEPENDENT: &[&str] = &[
    "self",
    "name",
    "ctx",
    "context",
    "incremental",
    "when",
    "schema",
    "database",
    "__filename",
    "__dirname",
    "this",
    "Date",
    "Math",
    "random",
    "process",
    "require",
    "eval",
    "Function",
];

/// The first file-dependent identifier an expression reads, outside its string literals.
fn file_dependent(original: &str) -> Option<String> {
    let body = original
        .strip_prefix("${")
        .and_then(|b| b.strip_suffix('}'))
        .unwrap_or(original);
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut found = None;
    let mut flush = |word: &mut String| {
        if found.is_none() && FILE_DEPENDENT.contains(&word.as_str()) {
            found = Some(format!("it reads `{word}`"));
        }
        word.clear();
    };
    for c in body.chars().chain([' ']) {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            } else if q == '`' && c == '$' {
                return Some("it holds a template literal".into());
            }
            continue;
        }
        if c.is_alphanumeric() || c == '_' || c == '$' {
            word.push(c);
            continue;
        }
        flush(&mut word);
        if matches!(c, '\'' | '"' | '`') {
            quote = Some(c);
        }
    }
    if quote.is_some() {
        return Some("it holds an unterminated string".into());
    }
    found
}

#[derive(Clone, Copy, PartialEq)]
enum Clause {
    None,
    Scalar,
    Other,
}

struct Frame {
    clause: Clause,
    table: bool,
}

/// For each token: is a value expression the whole content at this place? True for an
/// operand of an operator or a comma/keyword separated item of a select list, filter, join
/// condition, grouping, ordering or call-argument list; false in table positions.
fn scalar_positions(tokens: &[kumosql_sql::Token]) -> Vec<bool> {
    let word = |i: usize| -> Option<String> {
        tokens
            .get(i)
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text.to_ascii_uppercase())
    };
    let punct = |i: usize| match tokens.get(i).map(|t| &t.kind) {
        Some(TokenKind::Punct(p)) => Some(*p),
        _ => None,
    };
    let mut stack = vec![Frame {
        clause: Clause::None,
        table: false,
    }];
    let mut out = vec![false; tokens.len()];
    #[allow(clippy::needless_range_loop)] // each step also reads its neighbours by index
    for i in 0..tokens.len() {
        let (frame_clause, frame_table) = {
            let frame = stack.last().expect("one frame always remains");
            (frame.clause, frame.table)
        };
        let allowed =
            frame_clause == Clause::Scalar || (frame_clause == Clause::None && !frame_table);
        let prev_ok = match i.checked_sub(1) {
            None => false,
            Some(p) => match (punct(p), word(p)) {
                (Some(Punct::LParen), _) => !matches!(
                    i.checked_sub(2).and_then(word).as_deref(),
                    Some("IN" | "EXISTS" | "ANY" | "ALL" | "SOME" | "FROM" | "JOIN")
                ),
                (Some(op), _) => matches!(
                    op,
                    Punct::Eq
                        | Punct::NotEq
                        | Punct::LtGt
                        | Punct::LtEq
                        | Punct::GtEq
                        | Punct::Lt
                        | Punct::Gt
                        | Punct::Plus
                        | Punct::Minus
                        | Punct::Star
                        | Punct::Slash
                        | Punct::Percent
                        | Punct::Concat
                        | Punct::Comma
                ),
                (None, Some(w)) => matches!(
                    w.as_str(),
                    "SELECT"
                        | "DISTINCT"
                        | "WHERE"
                        | "AND"
                        | "OR"
                        | "NOT"
                        | "ON"
                        | "WHEN"
                        | "THEN"
                        | "ELSE"
                        | "HAVING"
                        | "QUALIFY"
                        | "BETWEEN"
                        | "LIKE"
                        | "BY"
                        | "CASE"
                ),
                _ => false,
            },
        };
        let next_ok = match (punct(i + 1), word(i + 1)) {
            (None, None) => i + 1 >= tokens.len(),
            (Some(op), _) => matches!(
                op,
                Punct::Eq
                    | Punct::NotEq
                    | Punct::LtGt
                    | Punct::LtEq
                    | Punct::GtEq
                    | Punct::Lt
                    | Punct::Gt
                    | Punct::Plus
                    | Punct::Minus
                    | Punct::Star
                    | Punct::Slash
                    | Punct::Percent
                    | Punct::Concat
                    | Punct::Comma
                    | Punct::RParen
                    | Punct::Semicolon
            ),
            (None, Some(w)) => matches!(
                w.as_str(),
                "AND"
                    | "OR"
                    | "AS"
                    | "THEN"
                    | "ELSE"
                    | "END"
                    | "WHEN"
                    | "FROM"
                    | "WHERE"
                    | "GROUP"
                    | "ORDER"
                    | "HAVING"
                    | "QUALIFY"
                    | "LIMIT"
                    | "ASC"
                    | "DESC"
                    | "UNION"
                    | "INTERSECT"
                    | "EXCEPT"
                    | "IS"
                    | "IN"
                    | "LIKE"
                    | "BETWEEN"
                    | "NOT"
                    | "JOIN"
                    | "LEFT"
                    | "RIGHT"
                    | "INNER"
                    | "FULL"
                    | "CROSS"
            ),
        };
        out[i] = allowed && prev_ok && next_ok;
        // Update the clause state for the next token.
        match punct(i) {
            Some(Punct::LParen) => {
                let parent_table = frame_clause == Clause::Other
                    || frame_table
                    || matches!(
                        i.checked_sub(1).and_then(word).as_deref(),
                        Some("FROM" | "JOIN" | "UNNEST" | "TABLE")
                    );
                stack.push(Frame {
                    clause: Clause::None,
                    table: parent_table,
                });
            }
            Some(Punct::RParen) if stack.len() > 1 => {
                stack.pop();
            }
            _ => {}
        }
        if let Some(w) = word(i) {
            let top = stack.last_mut().expect("one frame always remains");
            match w.as_str() {
                "SELECT" => {
                    top.clause = Clause::Scalar;
                    top.table = false;
                }
                "WHERE" | "ON" | "GROUP" | "ORDER" | "HAVING" | "QUALIFY" => {
                    top.clause = Clause::Scalar;
                }
                "FROM" | "JOIN" | "USING" | "WINDOW" | "LIMIT" | "OFFSET" | "WITH" | "UNION"
                | "INTERSECT" | "EXCEPT" | "VALUES" | "INTO" | "PARTITION" => {
                    top.clause = Clause::Other;
                }
                _ => {}
            }
        }
    }
    out
}

fn shown(original: &str) -> String {
    let flat: String = original
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    if flat.chars().count() > SHOWN {
        format!("{}...", flat.chars().take(SHOWN).collect::<String>())
    } else {
        flat
    }
}

/// An unknown that names the expressions that were not shared.
fn annotate(mut result: EquivalenceResult, blocked: &[&Verdict]) -> EquivalenceResult {
    if result.status != EquivalenceStatus::Unknown
        || result
            .unknown_reason
            .as_ref()
            .is_some_and(|r| r.code != UnknownReasonCode::MaskedTemplate)
    {
        return result;
    }
    let lines: Vec<String> = blocked
        .iter()
        .map(|v| {
            format!(
                "`{}` is not shared: {}",
                shown(&v.original),
                v.blocked.as_deref().unwrap_or_default()
            )
        })
        .collect();
    let detail = lines.join("; ");
    result.reason = format!("{}; {detail}", result.reason);
    let first = blocked[0];
    result.unknown_reason = Some(VerdictReason {
        code: UnknownReasonCode::MaskedTemplate,
        location: ReasonLocation {
            scope: format!("SQLX template: {detail}"),
            left_fragment: first.on_left.then(|| shown(&first.original)),
            right_fragment: first.on_right.then(|| shown(&first.original)),
        },
        resolution: Resolution {
            kind: ResolutionKind::CompiledGraph,
            detail: "compile the SQLX project and compare the compiled SQL (a compiled graph), or make the expression identical and in a scalar position on both sides"
                .into(),
            rule_family: None,
        },
    });
    result
}

const ASSUMPTION_HEAD: &str = "the Dataform expression `";
const ASSUMPTION_TAIL: &str = "` renders the same single self-contained SQL value expression on both sides, reads no column of the query and gives the same value on every evaluation; nothing else about its value is assumed";

fn assumption(original: &str) -> String {
    format!("{ASSUMPTION_HEAD}{}{ASSUMPTION_TAIL}", shown(original))
}

/// The expression a shared-template assumption names, or `None` for any other text.
pub(crate) fn assumption_subject(text: &str) -> Option<String> {
    text.strip_prefix(ASSUMPTION_HEAD)?
        .strip_suffix(ASSUMPTION_TAIL)
        .map(str::to_owned)
}

/// Put the source text back and record what the proof rests on.
fn restore(mut result: EquivalenceResult, symbols: &BTreeMap<String, String>) -> EquivalenceResult {
    let back = |text: &mut String| {
        for (original, name) in symbols {
            *text = text
                .replace(&format!("{name}()"), original)
                .replace(name.as_str(), original);
        }
    };
    back(&mut result.reason);
    for text in result
        .assumptions
        .iter_mut()
        .chain(&mut result.conditional_assumptions)
        .chain(&mut result.diagnostics)
    {
        back(text);
    }
    for sql in [&mut result.normalized_left, &mut result.normalized_right]
        .into_iter()
        .flatten()
    {
        back(sql);
    }
    result.left_fingerprint = result.normalized_left.as_deref().map(fingerprint);
    result.right_fingerprint = result.normalized_right.as_deref().map(fingerprint);
    if !result.conditions.is_empty() {
        result.diagnostics.push(
            "the check SQL of the conditions is omitted: the compared text holds shared template expressions, so it is not runnable SQL"
                .into(),
        );
    }
    for condition in &mut result.conditions {
        back(&mut condition.table);
        back(&mut condition.text);
        // A check on the substituted text would call a routine that does not exist, and the
        // source text is a template, not SQL: neither can run as a read-only check.
        condition.check_sql.clear();
        if let Some(parent) = &mut condition.parent {
            back(parent);
        }
    }
    if let Some(reason) = &mut result.unknown_reason {
        back(&mut reason.location.scope);
        back(&mut reason.resolution.detail);
        for fragment in [
            &mut reason.location.left_fragment,
            &mut reason.location.right_fragment,
        ]
        .into_iter()
        .flatten()
        {
            back(fragment);
        }
    }
    // The compared text held the symbol, not the source: a bag verifier built from it would
    // not run on the real model.
    result.verifier_sql = None;
    let names: BTreeSet<&String> = symbols.keys().collect();
    let notes: Vec<String> = names.into_iter().map(|n| assumption(n)).collect();
    match result.status {
        EquivalenceStatus::NotEquivalent => {
            // A database that separates the pair does so for the symbol's chosen value. The
            // real expression has one value, and the pair may agree on it.
            result.status = EquivalenceStatus::Unknown;
            result.counterexample = None;
            result.reason = format!(
                "the pair differs for some value of a shared template expression, and nothing is assumed about its value; {}",
                notes.join("; ")
            );
            result.unknown_reason = Some(VerdictReason {
                code: UnknownReasonCode::MaskedTemplate,
                location: ReasonLocation {
                    scope: "SQLX template: the result depends on the value of a shared expression"
                        .into(),
                    left_fragment: None,
                    right_fragment: None,
                },
                resolution: Resolution {
                    kind: ResolutionKind::CompiledGraph,
                    detail: "compile the SQLX project and compare the compiled SQL, which fixes the expression's value"
                        .into(),
                    rule_family: None,
                },
            });
        }
        EquivalenceStatus::Proven => {
            result.assumptions.extend(notes);
            result.proof_method = result
                .proof_method
                .take()
                .map(|m| format!("{m} + shared template symbols"));
        }
        EquivalenceStatus::Unknown => {
            if !result.conditional_assumptions.is_empty() {
                result.conditional_assumptions.extend(notes);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_inside_strings_are_not_reads() {
        assert_eq!(file_dependent("${helper.col('name')}"), None);
        assert!(file_dependent("${helper.col(name)}").is_some());
        assert!(file_dependent("${ctx.when(a)}").is_some());
        assert!(file_dependent("${helper.start()}").is_none());
        assert!(file_dependent("${`x${y}`}").is_some());
    }

    #[test]
    fn symbols_are_content_keyed() {
        assert_eq!(symbol("${a()}"), symbol("${a()}"));
        assert_ne!(symbol("${a()}"), symbol("${b()}"));
    }
}
