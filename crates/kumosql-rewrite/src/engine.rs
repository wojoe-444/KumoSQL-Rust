//! The rewrite-rule trait, the driver every rule shares, and the rule registry.
//!
//! A rule only describes how to rewrite one parsed statement ([`RewriteRule::rewrite_statement`]).
//! The driver ([`apply_statement_rule`], which [`RewriteRule::apply`] calls) owns everything rules
//! have in common:
//!
//! * Dataform SQLX: config/js/operation blocks are kept byte for byte, `${...}` interpolations are
//!   masked before parsing and restored afterwards; a rule that sets
//!   [`RewriteRule::keep_sqlx_expressions`] leaves a statement holding any expression other than
//!   `ref()`/`self()` as written.
//! * BigQuery scripts (`BEGIN ... END`, `IF`, loops, procedures): the rule runs on every statement
//!   inside, in place; declarations, assignments and control flow are never touched.
//! * Jinja templating (`{{ }}`, `{% %}`, `{# #}`) and pipe syntax (`|>`) are left as written.
//! * Per-statement isolation: a statement whose rewrite fails (or panics) keeps its source.
//! * Source-preserving output: only the tokens a rule changed are replaced; comments and layout
//!   elsewhere stay byte for byte, and every comment of the source is still in the output.
//! * Self-checks: the output must parse back to exactly the rewritten statements, and root CTEs
//!   must not be read before they are defined. Any failure leaves the input unchanged and reports
//!   a fatal diagnostic.
//!
//! Semantic verification lives one layer up, in [`crate::rewrite`].

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, OnceLock};

use indexmap::IndexMap;
use kumosql_sql::ast::Statement;
use kumosql_sql::parser::TokenRole;
use kumosql_sql::token::{Token, TokenKind};
use serde::Serialize;

use crate::ast_util::{cte_dependency_errors, uses_pipe_syntax};

/// Diagnostic codes that mean a rule did not complete: its output is the unchanged input.
pub const FATAL_DIAGNOSTIC_CODES: &[&str] = &[
    "parse_error",
    "sqlx_parse_error",
    "sqlx_restore_error",
    "transform_error",
    "cte_dependency_error",
    "inline_subqueries_remaining",
    "output_parse_error",
    "source_splice_error",
];

/// One statement-level parse or transformation diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct RuleDiagnostic {
    /// 0-based statement number, or `-1` for the whole text.
    pub statement_index: i64,
    pub code: String,
    pub message: String,
}

impl RuleDiagnostic {
    pub fn new(statement_index: i64, code: impl Into<String>, message: impl Into<String>) -> Self {
        RuleDiagnostic {
            statement_index,
            code: code.into(),
            message: message.into(),
        }
    }

    /// Whether the diagnostic means the rule did not complete.
    pub fn is_fatal(&self) -> bool {
        FATAL_DIAGNOSTIC_CODES.contains(&self.code.as_str())
    }
}

/// The syntactic result of applying one rule to a SQL or SQLX text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleOutput {
    pub sql: String,
    pub statements: usize,
    pub changed_statements: usize,
    pub changes: usize,
    /// Constructs the rule should have removed but did not.
    pub remaining: usize,
    pub diagnostics: Vec<RuleDiagnostic>,
}

impl RuleOutput {
    /// An output identical to its input.
    pub fn unchanged(
        sql: &str,
        statements: usize,
        remaining: usize,
        diagnostics: Vec<RuleDiagnostic>,
    ) -> Self {
        RuleOutput {
            sql: sql.to_string(),
            statements,
            changed_statements: 0,
            changes: 0,
            remaining,
            diagnostics,
        }
    }

    /// Whether the rule ran cleanly and left nothing it was meant to remove.
    pub fn success(&self) -> bool {
        !self.diagnostics.iter().any(RuleDiagnostic::is_fatal) && self.remaining == 0
    }
}

/// What a rule did to one statement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementRewrite {
    /// Number of changes; `0` means the statement must be left exactly as it was.
    pub changes: usize,
    pub diagnostics: Vec<RuleDiagnostic>,
}

impl StatementRewrite {
    pub fn changed(changes: usize) -> Self {
        StatementRewrite {
            changes,
            diagnostics: Vec::new(),
        }
    }

    pub fn none() -> Self {
        StatementRewrite::default()
    }
}

/// A deterministic, statement-local rewrite rule.
///
/// Implementors give a name and a summary and implement [`RewriteRule::rewrite_statement`];
/// [`RewriteRule::apply`] runs the shared driver. A rule with its own text-level algorithm (the
/// formatter, the subquery lifter) overrides `apply` instead.
pub trait RewriteRule: Send + Sync {
    /// The registry name (`remove_trivial_predicates`).
    fn name(&self) -> &str;

    /// One line for people.
    fn summary(&self) -> &str;

    /// Left out of [`crate::rewrite::canonical_rule_order`]: a style choice, or a rule that needs
    /// facts the input does not declare. Run it by name.
    fn opt_in(&self) -> bool {
        false
    }

    /// Leave a SQLX statement alone when it holds a `${...}` expression other than
    /// `ref()`/`self()`: the rule sees only a placeholder there, but the expression can compile to
    /// a looser-binding predicate, a whole clause or a query that reads a CTE.
    fn keep_sqlx_expressions(&self) -> bool {
        false
    }

    /// Rewrite statements written in pipe syntax (off: they are left as written).
    fn rewrite_pipe_syntax(&self) -> bool {
        false
    }

    /// Rewrite `statement` in place. `Err` (or a panic) leaves the statement as it was and reports
    /// a `transform_error`.
    fn rewrite_statement(
        &self,
        _statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        Ok(StatementRewrite::none())
    }

    /// Constructs this rule should have removed but did not (reported as failures).
    fn count_remaining(&self, _statements: &[Statement]) -> usize {
        0
    }

    /// Apply the rule to BigQuery SQL or Dataform SQLX.
    fn apply(&self, sql: &str) -> RuleOutput {
        apply_statement_rule(self, sql)
    }
}

// ------------------------------------------------------------------ registry

/// Rules by name, in registration order.
#[derive(Clone, Default)]
pub struct RuleRegistry {
    rules: IndexMap<String, Arc<dyn RewriteRule>>,
}

impl std::fmt::Debug for RuleRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.rules.keys()).finish()
    }
}

impl RuleRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        RuleRegistry::default()
    }

    /// The built-in rules, in their fixed registration order: `lift_subqueries` first (as it
    /// always was), then the cleanup rules, `remove_redundant_distinct`, `inline_single_use_ctes`
    /// and `format_sql`.
    pub fn builtin() -> Self {
        let mut registry = RuleRegistry::new();
        let rules: Vec<Arc<dyn RewriteRule>> = vec![
            Arc::new(crate::lift::LiftSubqueriesRule),
            Arc::new(crate::cleanup::RemoveTrivialPredicatesRule),
            Arc::new(crate::cleanup::RemoveRedundantParenthesesRule),
            Arc::new(crate::cleanup::DeduplicateCtesRule),
            Arc::new(crate::cleanup::RemoveUnusedCtesRule),
            Arc::new(crate::cleanup::RemoveRedundantDistinctRule),
            Arc::new(crate::inline_ctes::InlineSingleUseCtesRule),
            Arc::new(crate::format::FormatSqlRule::default()),
        ];
        for rule in rules {
            registry
                .register(rule)
                .expect("built-in rule names are unique");
        }
        registry
    }

    /// Add a rule. A second rule with the same name is refused.
    pub fn register(&mut self, rule: Arc<dyn RewriteRule>) -> Result<(), RegistryError> {
        let name = rule.name().to_string();
        if self.rules.contains_key(&name) {
            return Err(RegistryError::Duplicate(name));
        }
        self.rules.insert(name, rule);
        Ok(())
    }

    /// The rule called `name`.
    pub fn get(&self, name: &str) -> Result<Arc<dyn RewriteRule>, RegistryError> {
        self.rules.get(name).cloned().ok_or_else(|| {
            let mut known: Vec<&str> = self.rules.keys().map(String::as_str).collect();
            known.sort_unstable();
            RegistryError::Unknown {
                name: name.to_string(),
                known: if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                },
            }
        })
    }

    /// Whether a rule is registered under `name`.
    pub fn contains(&self, name: &str) -> bool {
        self.rules.contains_key(name)
    }

    /// Rule names in registration order.
    pub fn names(&self) -> Vec<String> {
        self.rules.keys().cloned().collect()
    }

    /// Rules in registration order.
    pub fn rules(&self) -> impl Iterator<Item = (&str, &Arc<dyn RewriteRule>)> {
        self.rules.iter().map(|(k, v)| (k.as_str(), v))
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

/// Registry errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    Duplicate(String),
    Unknown { name: String, known: String },
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistryError::Duplicate(name) => {
                write!(f, "rewrite rule `{name}` is already registered")
            }
            RegistryError::Unknown { name, known } => {
                write!(f, "unknown rewrite rule `{name}` (known rules: {known})")
            }
        }
    }
}

impl std::error::Error for RegistryError {}

/// The built-in registry (built once).
pub fn default_registry() -> &'static RuleRegistry {
    static REGISTRY: OnceLock<RuleRegistry> = OnceLock::new();
    REGISTRY.get_or_init(RuleRegistry::builtin)
}

/// The built-in rule called `name`.
pub fn get_rule(name: &str) -> Result<Arc<dyn RewriteRule>, RegistryError> {
    default_registry().get(name)
}

/// Built-in rule names in registration order.
pub fn available_rules() -> Vec<String> {
    default_registry().names()
}

// ------------------------------------------------------------------ driver

/// Whether `sql` holds a Jinja tag (`{{`, `{%` or `{#`) outside string literals and comments.
///
/// The parser would read `{{ x }}` as something else (or fail), so templated SQL is left exactly
/// as written.
pub fn has_template_tags(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        let c = bytes[i];
        if c == b'{' && i + 1 < n && matches!(bytes[i + 1], b'{' | b'%' | b'#') {
            return true;
        }
        if matches!(c, b'\'' | b'"' | b'`') {
            let triple = i + 2 < n && bytes[i + 1] == c && bytes[i + 2] == c && c != b'`';
            let quote_len = if triple { 3 } else { 1 };
            let mut j = i + quote_len;
            loop {
                if j >= n {
                    break;
                }
                if bytes[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if bytes[j] == c
                    && (!triple || (j + 2 < n && bytes[j + 1] == c && bytes[j + 2] == c))
                {
                    break;
                }
                j += 1;
            }
            i = (j + quote_len).min(n);
            continue;
        }
        if c == b'#' || (c == b'-' && i + 1 < n && bytes[i + 1] == b'-') {
            match sql[i..].find('\n') {
                Some(end) => i += end + 1,
                None => i = n,
            }
            continue;
        }
        if c == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            match sql[i + 2..].find("*/") {
                Some(end) => i += end + 4,
                None => i = n,
            }
            continue;
        }
        i += 1;
    }
    false
}

/// Apply a statement rule through the shared driver (SQL, scripts and SQLX).
pub fn apply_statement_rule<R: RewriteRule + ?Sized>(rule: &R, sql: &str) -> RuleOutput {
    if kumosql_sql::looks_like_sqlx(sql) {
        apply_sqlx(rule, sql)
    } else {
        apply_sql(rule, sql, &[], false)
    }
}

fn apply_sql<R: RewriteRule + ?Sized>(
    rule: &R,
    sql: &str,
    opaque: &[String],
    in_script: bool,
) -> RuleOutput {
    if sql.trim().is_empty() {
        return RuleOutput::unchanged(sql, 0, 0, Vec::new());
    }
    if has_template_tags(sql) {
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
    if !in_script && kumosql_sql::scripts::block_statements(sql).is_some() {
        return apply_script(rule, sql, opaque);
    }
    let parsed = match kumosql_sql::parse_script(sql) {
        Ok(p) => p,
        Err(e) => {
            return RuleOutput::unchanged(
                sql,
                0,
                0,
                vec![RuleDiagnostic::new(0, "parse_error", e.to_string())],
            )
        }
    };
    let statements = parsed.statements.len();
    let initial_remaining = rule.count_remaining(&parsed.statements);
    let mut diagnostics: Vec<RuleDiagnostic> = Vec::new();
    let mut rewritten: Vec<Statement> = Vec::with_capacity(statements);
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut changed_statements = 0;
    let mut changes = 0;

    for (index, (statement, span)) in parsed.statements.iter().zip(&parsed.spans).enumerate() {
        let label = index as i64;
        let text = &sql[span.start..span.end];
        if rule.keep_sqlx_expressions()
            && !opaque.is_empty()
            && opaque.iter().any(|token| text.contains(token.as_str()))
        {
            diagnostics.push(RuleDiagnostic::new(
                label,
                "sqlx_expression_kept",
                "a ${...} expression other than ref() or self() is left as written",
            ));
            rewritten.push(statement.clone());
            continue;
        }
        if !rule.rewrite_pipe_syntax() && (uses_pipe_syntax(statement) || text.contains("|>")) {
            diagnostics.push(RuleDiagnostic::new(
                label,
                "pipe_syntax_kept",
                "pipe syntax (|>) is left as written",
            ));
            rewritten.push(statement.clone());
            continue;
        }
        let mut candidate = statement.clone();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            rule.rewrite_statement(&mut candidate, index)
        }));
        match outcome {
            Ok(Ok(step)) => {
                diagnostics.extend(step.diagnostics);
                for error in cte_dependency_errors(&candidate) {
                    diagnostics.push(RuleDiagnostic::new(label, "cte_dependency_error", error));
                }
                if step.changes > 0 {
                    changed_statements += 1;
                    changes += step.changes;
                    let rendered = kumosql_sql::to_sql_compact(&candidate);
                    match splice_statement(text, &rendered) {
                        Ok(replacement) => edits.push((span.start, span.end, replacement)),
                        Err(e) => {
                            diagnostics.push(RuleDiagnostic::new(
                                label,
                                "source_splice_error",
                                format!("SQL source spans could not be safely edited: {e}"),
                            ));
                            return RuleOutput::unchanged(
                                sql,
                                statements,
                                initial_remaining,
                                diagnostics,
                            );
                        }
                    }
                }
                rewritten.push(candidate);
            }
            Ok(Err(message)) => {
                diagnostics.push(RuleDiagnostic::new(label, "transform_error", message));
                rewritten.push(statement.clone());
            }
            Err(panic) => {
                let message = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "the rule panicked".to_string());
                diagnostics.push(RuleDiagnostic::new(label, "transform_error", message));
                rewritten.push(statement.clone());
            }
        }
    }

    if changes == 0 {
        if rewritten != parsed.statements {
            diagnostics.push(RuleDiagnostic::new(
                -1,
                "source_splice_error",
                "a rule changed a statement without reporting a change",
            ));
        }
        return RuleOutput::unchanged(sql, statements, initial_remaining, diagnostics);
    }

    let mut output = sql.to_string();
    for (start, end, replacement) in edits.into_iter().rev() {
        output.replace_range(start..end, &replacement);
    }
    let output_statements = match kumosql_sql::parse_statements(&output) {
        Ok(s) => s,
        Err(e) => {
            diagnostics.push(RuleDiagnostic::new(-1, "output_parse_error", e.to_string()));
            return RuleOutput::unchanged(sql, statements, initial_remaining, diagnostics);
        }
    };
    if output_statements != rewritten {
        diagnostics.push(RuleDiagnostic::new(
            -1,
            "output_parse_error",
            "the edited SQL did not parse back to the rewritten statements",
        ));
        return RuleOutput::unchanged(sql, statements, initial_remaining, diagnostics);
    }
    let remaining = rule.count_remaining(&output_statements);
    for (index, statement) in output_statements.iter().enumerate() {
        for error in cte_dependency_errors(statement) {
            let d = RuleDiagnostic::new(index as i64, "cte_dependency_error", error);
            if !diagnostics.contains(&d) {
                diagnostics.push(d);
            }
        }
    }
    RuleOutput {
        sql: output,
        statements,
        changed_statements,
        changes,
        remaining,
        diagnostics,
    }
}

/// A script with blocks: the rule runs on each rewriteable statement inside, in place.
fn apply_script<R: RewriteRule + ?Sized>(rule: &R, sql: &str, opaque: &[String]) -> RuleOutput {
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut diagnostics = Vec::new();
    let (mut statements, mut changed_statements, mut changes, mut remaining) = (0, 0, 0, 0);
    for node in kumosql_sql::scripts::leaf_statements(sql) {
        if !kumosql_sql::scripts::is_rewriteable(&node.header) {
            continue;
        }
        if node.end > sql.len() || node.start > node.end || !sql.is_char_boundary(node.start) {
            continue;
        }
        let text = &sql[node.start..node.end];
        let result = apply_sql(rule, text, opaque, true);
        let index = statements as i64;
        statements += result.statements.max(1);
        changed_statements += result.changed_statements;
        changes += result.changes;
        remaining += result.remaining;
        for d in result.diagnostics {
            let at = if d.statement_index >= 0 {
                index
            } else {
                d.statement_index
            };
            diagnostics.push(RuleDiagnostic::new(at, d.code, d.message));
        }
        if result.sql != text {
            edits.push((node.start, node.end, result.sql));
        }
    }
    let mut output = sql.to_string();
    for (start, end, replacement) in edits.into_iter().rev() {
        output.replace_range(start..end, &replacement);
    }
    RuleOutput {
        sql: output,
        statements,
        changed_statements,
        changes,
        remaining,
        diagnostics,
    }
}

/// Equal relation calls must compare equal in the AST (e.g. when merging
/// duplicate CTEs). Keep the public mask positional and share names only
/// for complete, bare identifiers in the SQL given to the rule.
fn share_relation_names(masked: &mut kumosql_sql::MaskedSqlx) {
    if masked.restorations.len() < 2 {
        return;
    }
    let relations: IndexMap<_, _> = masked
        .restorations
        .iter()
        .filter(|item| kumosql_sql::sqlx::is_table_reference(&item.original))
        .map(|item| (item.token.as_str(), item.original.as_str()))
        .collect();
    if relations.len() < 2 {
        return;
    }
    let Ok(tokens) = kumosql_sql::tokenize(&masked.masked) else {
        return;
    };
    let mut names = IndexMap::new();
    for token in tokens.iter().rev().filter(|t| t.is_word()) {
        if let Some(original) = relations.get(token.text.as_str()) {
            let name = names.entry(*original).or_insert(token.text.as_str());
            if *name != token.text {
                masked
                    .masked
                    .replace_range(token.span.start..token.span.end, name);
            }
        }
    }
}

fn apply_sqlx<R: RewriteRule + ?Sized>(rule: &R, sql: &str) -> RuleOutput {
    let sections = match kumosql_sql::split_sqlx_sections(sql) {
        Ok(s) => s,
        Err(e) => {
            return RuleOutput::unchanged(
                sql,
                0,
                0,
                vec![RuleDiagnostic::new(-1, "sqlx_parse_error", e.to_string())],
            )
        }
    };
    let mut rendered = String::with_capacity(sql.len());
    let mut diagnostics = Vec::new();
    let (mut statements, mut changed_statements, mut changes, mut remaining) = (0, 0, 0, 0);
    for section in sections {
        if section.is_block() || section.text.trim().is_empty() {
            rendered.push_str(&section.text);
            continue;
        }
        let mut masked = match kumosql_sql::mask_sqlx(&section.text) {
            Ok(m) => m,
            Err(e) => {
                rendered.push_str(&section.text);
                diagnostics.push(RuleDiagnostic::new(-1, "sqlx_parse_error", e.to_string()));
                continue;
            }
        };
        share_relation_names(&mut masked);
        let opaque = if rule.keep_sqlx_expressions() {
            masked.opaque_tokens()
        } else {
            Vec::new()
        };
        let result = apply_sql(rule, &masked.masked, &opaque, false);
        statements += result.statements;
        diagnostics.extend(result.diagnostics.iter().cloned());
        remaining += result.remaining;
        if result.changes == 0 || result.sql == masked.masked {
            rendered.push_str(&section.text);
            continue;
        }
        match kumosql_sql::sqlx::restore_sqlx_after_rewrite(&masked, &result.sql) {
            Ok(restored) => {
                rendered.push_str(&kumosql_sql::sqlx::with_preserved_whitespace(
                    &section.text,
                    &restored,
                ));
                changed_statements += result.changed_statements;
                changes += result.changes;
            }
            Err(e) => {
                diagnostics.push(RuleDiagnostic::new(-1, "sqlx_restore_error", e.to_string()));
                // transactional: never expose output with a missing template expression
                return RuleOutput::unchanged(sql, statements, 0, diagnostics);
            }
        }
    }
    let output = if changes == 0 {
        sql.to_string()
    } else {
        rendered
    };
    RuleOutput {
        sql: output,
        statements,
        changed_statements,
        changes,
        remaining,
        diagnostics,
    }
}

// ------------------------------------------------------------------ source splicing

/// A token's comparison key: keywords, function and type names and `TRUE`/`FALSE`/`NULL`
/// compare case-insensitively, everything else by its exact text.
fn token_keys(text: &str) -> Result<Vec<(Token, String)>, String> {
    match kumosql_sql::parse_script(text) {
        Ok(parsed) => Ok(parsed
            .tokens
            .into_iter()
            .zip(
                parsed
                    .roles
                    .into_iter()
                    .map(Some)
                    .chain(std::iter::repeat(None)),
            )
            .map(|(token, role)| {
                let key = key_of(&token, role);
                (token, key)
            })
            .collect()),
        Err(_) => {
            let tokens = kumosql_sql::tokenize(text).map_err(|e| e.to_string())?;
            Ok(tokens
                .into_iter()
                .map(|token| {
                    let key = key_of(&token, None);
                    (token, key)
                })
                .collect())
        }
    }
}

fn key_of(token: &Token, role: Option<TokenRole>) -> String {
    let kind = match &token.kind {
        TokenKind::Word => "w",
        TokenKind::QuotedIdentifier(_) => "q",
        TokenKind::String { .. } => "s",
        TokenKind::Bytes { .. } => "b",
        TokenKind::Integer => "i",
        TokenKind::Float => "f",
        TokenKind::Parameter(_) => "p",
        TokenKind::SystemVariable(_) => "v",
        TokenKind::Punct(_) => "o",
        TokenKind::Comment(_) => "c",
        TokenKind::Whitespace => "_",
    };
    let fold = token.is_word()
        && match role {
            Some(TokenRole::Identifier) => false,
            Some(_) => true,
            None => kumosql_sql::token::is_reserved_keyword(&token.text),
        };
    if fold {
        format!("{kind}:{}", token.text.to_ascii_uppercase())
    } else {
        format!("{kind}:{}", token.text)
    }
}

/// Comment spans of a text (start, end, text).
fn comment_spans(text: &str) -> Vec<(usize, usize, String)> {
    kumosql_sql::token::comments(text)
        .map(|tokens| {
            tokens
                .into_iter()
                .map(|t| (t.span.start, t.span.end, t.text))
                .collect()
        })
        .unwrap_or_default()
}

fn format_preserved_comments(comments: &[String], line_start: bool) -> String {
    let mut rendered = String::new();
    for comment in comments {
        if comment.starts_with("--") || comment.starts_with('#') {
            if !(line_start && rendered.is_empty()) {
                rendered.push('\n');
            }
            rendered.push_str(comment.trim_end_matches(['\r', '\n']));
            rendered.push('\n');
        } else {
            rendered.push_str(comment);
            rendered.push(' ');
        }
    }
    rendered
}

/// Replace only the token spans that differ between `source` and `rendered`, keeping every
/// other byte of `source` and every comment.
pub(crate) fn splice_statement(source: &str, rendered: &str) -> Result<String, String> {
    let src = token_keys(source)?;
    let tgt = token_keys(rendered)?;
    if src.is_empty() || tgt.is_empty() {
        return Err("a changed statement could not be aligned to SQL tokens".into());
    }
    let src_keys: Vec<&str> = src.iter().map(|(_, k)| k.as_str()).collect();
    let tgt_keys: Vec<&str> = tgt.iter().map(|(_, k)| k.as_str()).collect();
    let ops = similar::capture_diff_slices(similar::Algorithm::Myers, &src_keys, &tgt_keys);
    let comments = comment_spans(source);
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for op in ops {
        let (tag, old, new) = op.as_tag_tuple();
        if tag == similar::DiffTag::Equal {
            continue;
        }
        let (i1, i2, j1, j2) = (old.start, old.end, new.start, new.end);
        let has_left = i1 > 0;
        let has_right = i2 < src.len();
        let source_start = if has_left {
            src[i1 - 1].0.span.end
        } else if i1 < src.len() {
            src[i1].0.span.start
        } else {
            source.len()
        };
        let source_end = if has_right {
            src[i2].0.span.start
        } else if i2 > i1 {
            src[i2 - 1].0.span.end
        } else {
            source_start
        };
        let target_start = if j1 > 0 {
            tgt[j1 - 1].0.span.end
        } else if j1 < tgt.len() {
            tgt[j1].0.span.start
        } else {
            rendered.len()
        };
        let target_end = if j2 < tgt.len() {
            tgt[j2].0.span.start
        } else if j2 > j1 {
            tgt[j2 - 1].0.span.end
        } else {
            target_start
        };
        let mut replacement = rendered
            .get(target_start..target_end.max(target_start))
            .unwrap_or("")
            .to_string();
        let left_anchor = if has_left {
            src[i1 - 1].0.span.end
        } else {
            source_start
        };
        let right_anchor = if has_right {
            src[i2].0.span.start
        } else {
            source_end
        };
        let mut left_comments = Vec::new();
        let mut right_comments = Vec::new();
        for (start, end, text) in &comments {
            if !(source_start <= *start && *end <= source_end) {
                continue;
            }
            if !has_right || (has_left && start - left_anchor <= right_anchor - end) {
                left_comments.push(text.clone());
            } else {
                right_comments.push(text.clone());
            }
        }
        if !left_comments.is_empty() {
            let trimmed = replacement.trim_start();
            let mut leading = replacement[..replacement.len() - trimmed.len()].to_string();
            let remainder = trimmed.to_string();
            if has_left && leading.is_empty() {
                leading = " ".to_string();
            }
            replacement = format!(
                "{leading}{}{remainder}",
                format_preserved_comments(&left_comments, !has_left)
            );
        }
        if !right_comments.is_empty() {
            let body_len = replacement.trim_end().len();
            let trailing = replacement[body_len..].to_string();
            let mut body = replacement[..body_len].to_string();
            if !body.is_empty() && !body.ends_with([' ', '\t', '\r', '\n']) {
                body.push(' ');
            }
            replacement = format!(
                "{body}{}{trailing}",
                format_preserved_comments(&right_comments, false)
            );
        }
        edits.push((source_start, source_end, replacement));
    }
    let mut result = source.to_string();
    for (start, end, replacement) in edits.into_iter().rev() {
        result.replace_range(start..end, &replacement);
    }
    let mut before: Vec<String> = comments.into_iter().map(|(_, _, t)| t).collect();
    let mut after: Vec<String> = comment_spans(&result)
        .into_iter()
        .map(|(_, _, t)| t)
        .collect();
    let norm = |v: &mut Vec<String>| {
        for c in v.iter_mut() {
            *c = c.trim_end_matches(['\r', '\n']).to_string();
        }
        v.sort();
    };
    norm(&mut before);
    norm(&mut after);
    if before != after {
        return Err("a source comment could not be retained while editing".into());
    }
    Ok(result)
}
