//! `format_sql`: the formatter of `kumosql-sql` as a registered rule, and the layout check that
//! verifies a formatting step independently of the equivalence prover.
//!
//! Formatting only moves whitespace and changes the case of keywords, function names, type names
//! and `TRUE`/`FALSE`/`NULL`; [`layout_only_change`] accepts exactly that, token by token, with
//! every comment kept. SQLX blocks and interpolation text must match exactly.

use kumosql_sql::formatting::{format_with_diagnostics, FormatPreferences};
use kumosql_sql::parser::TokenRole;
use kumosql_sql::token::Token;
use kumosql_sql::{looks_like_sqlx, mask_sqlx, split_sqlx_sections};

use crate::engine::{has_template_tags, RewriteRule, RuleDiagnostic, RuleOutput};

/// Format SQL with the configured preferences.
#[derive(Debug, Clone, Default)]
pub struct FormatSqlRule {
    prefs: Option<FormatPreferences>,
}

impl FormatSqlRule {
    /// A formatter with the given preferences (the default ones otherwise).
    pub fn new(prefs: FormatPreferences) -> Self {
        FormatSqlRule { prefs: Some(prefs) }
    }

    pub fn preferences(&self) -> FormatPreferences {
        self.prefs.clone().unwrap_or_default()
    }
}

impl RewriteRule for FormatSqlRule {
    fn name(&self) -> &str {
        "format_sql"
    }

    fn summary(&self) -> &str {
        "Format SQL (layout and keyword case, set in preferences)"
    }

    fn apply(&self, sql: &str) -> RuleOutput {
        if sql.trim().is_empty() {
            return RuleOutput::unchanged(sql, 0, 0, Vec::new());
        }
        if has_sql_template_tags(sql) {
            return RuleOutput::unchanged(
                sql,
                0,
                0,
                vec![RuleDiagnostic::new(
                    -1,
                    "templated_sql_kept",
                    "Jinja templating ({{ }}, {% %}, {# #}) is left as written",
                )],
            );
        }
        let outcome = format_with_diagnostics(sql, &self.preferences());
        let diagnostics: Vec<RuleDiagnostic> = outcome
            .diagnostics
            .iter()
            .map(|d| RuleDiagnostic::new(d.line.min(0), d.code.clone(), d.message.clone()))
            .collect();
        if !outcome.changed || outcome.sql == sql {
            return RuleOutput::unchanged(sql, 1, 0, diagnostics);
        }
        if !layout_only_change(sql, &outcome.sql) {
            return RuleOutput::unchanged(
                sql,
                1,
                0,
                vec![RuleDiagnostic::new(
                    0,
                    "format_changed_meaning",
                    "formatting would change how the SQL reads; input left unchanged",
                )],
            );
        }
        RuleOutput {
            sql: outcome.sql,
            statements: 1,
            changed_statements: 1,
            changes: 1,
            remaining: 0,
            diagnostics,
        }
    }
}

fn has_sql_template_tags(sql: &str) -> bool {
    if !looks_like_sqlx(sql) {
        return has_template_tags(sql);
    }
    // A JS object literal can start with ${{. Only inspect the SQL left after masking.
    // The formatter diagnoses malformed blocks and interpolations.
    split_sqlx_sections(sql).is_ok_and(|sections| {
        sections.iter().any(|s| {
            !s.is_block() && mask_sqlx(&s.text).is_ok_and(|m| has_template_tags(&m.masked))
        })
    })
}

fn normalize_comment(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Significant tokens with whether each may change case (keywords, built-in names, literals).
fn tokens_with_case(text: &str) -> Option<Vec<(Token, bool)>> {
    match kumosql_sql::parse_script(text) {
        Ok(parsed) => Some(
            parsed
                .tokens
                .into_iter()
                .zip(
                    parsed
                        .roles
                        .into_iter()
                        .map(Some)
                        .chain(std::iter::repeat(None)),
                )
                .map(|(t, role)| {
                    let recase = t.is_word()
                        && match role {
                            Some(TokenRole::Identifier) => false,
                            Some(_) => true,
                            None => kumosql_sql::token::is_reserved_keyword(&t.text),
                        };
                    (t, recase)
                })
                .collect(),
        ),
        Err(_) => kumosql_sql::tokenize(text).ok().map(|tokens| {
            tokens
                .into_iter()
                .map(|t| {
                    let recase = t.is_word() && kumosql_sql::token::is_reserved_keyword(&t.text);
                    (t, recase)
                })
                .collect()
        }),
    }
}

/// Whether only whitespace and the case of keywords, built-in names and `TRUE`/`FALSE`/`NULL`
/// changed: the same significant tokens in the same order, and the same comments (a block
/// comment may be re-indented).
pub fn layout_only_change(before: &str, after: &str) -> bool {
    if before == after {
        return true;
    }
    if !looks_like_sqlx(before) && !looks_like_sqlx(after) {
        return sql_layout_only_change(before, after);
    }
    let (Ok(left), Ok(right)) = (split_sqlx_sections(before), split_sqlx_sections(after)) else {
        return false;
    };
    left.len() == right.len()
        && left.iter().zip(&right).all(|(a, b)| {
            if a.kind != b.kind {
                return false;
            }
            if a.is_block() {
                return a.text == b.text;
            }
            let (Ok(l), Ok(r)) = (mask_sqlx(&a.text), mask_sqlx(&b.text)) else {
                return false;
            };
            // Compare the original expressions in order, including how each was masked.
            // Otherwise an explicit WHERE could be mistaken for a synthetic WHERE from when().
            l.restorations
                .iter()
                .map(|x| (&x.original, &x.pattern))
                .eq(r.restorations.iter().map(|x| (&x.original, &x.pattern)))
                && sql_layout_only_change(&l.masked, &r.masked)
        })
}

fn sql_layout_only_change(before: &str, after: &str) -> bool {
    let comments = |text: &str| -> Option<Vec<String>> {
        kumosql_sql::token::comments(text)
            .ok()
            .map(|c| c.iter().map(|t| normalize_comment(&t.text)).collect())
    };
    match (comments(before), comments(after)) {
        (Some(a), Some(b)) if a == b => {}
        _ => return false,
    }
    let (Some(left), Some(right)) = (tokens_with_case(before), tokens_with_case(after)) else {
        return false;
    };
    if left.len() != right.len() {
        return false;
    }
    left.iter().zip(&right).all(|((a, ra), (b, rb))| {
        a.kind == b.kind
            && (a.text == b.text || (*ra && *rb && a.text.eq_ignore_ascii_case(&b.text)))
    })
}
