//! Recursive-descent parser for GoogleSQL (BigQuery) statements, queries and expressions.
//!
//! Expressions use precedence climbing with BigQuery's operator precedence. Statements the AST
//! does not model (`GRANT`, `CREATE MODEL`, ...) parse to [`Statement::Raw`] holding their text;
//! a statement the parser does model but cannot read is an error.

use crate::ast::*;
use crate::error::{Result, SqlError};
use crate::source_map::{Hint, ItemRec, Recorder};
use crate::token::{is_reserved_keyword, tokenize, Punct, Span, Token, TokenKind};
use serde::{Deserialize, Serialize};

mod sqlx_input;

const MAX_DEPTH: usize = 200;

/// What a significant token turned out to be, as the parser read it. Used by the formatter to
/// change the case of keywords, function names, type names and literals only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TokenRole {
    Keyword,
    Function,
    Type,
    /// `NULL`, `TRUE`, `FALSE`
    Literal,
    Identifier,
    Other,
}

/// Statements with the tokens they were read from.
#[derive(Debug, Clone)]
pub struct ParsedScript {
    pub statements: Vec<Statement>,
    /// Significant source tokens. A SQLX interpolation occupies its original range, even
    /// when the parser supplied a clause keyword to interpret it.
    pub tokens: Vec<Token>,
    /// The role of each significant token.
    pub roles: Vec<TokenRole>,
    /// The source span of each statement (without its semicolon).
    pub spans: Vec<Span>,
}

/// Parse every statement of `sql` (separated by semicolons; a trailing one is optional).
/// For SQLX this analyzes the SQL body only. See [`parse_script`].
pub fn parse_statements(sql: &str) -> Result<Vec<Statement>> {
    Ok(parse_script(sql)?.statements)
}

/// Parse `sql` keeping its tokens, their roles and each statement's span.
///
/// Dataform blocks are skipped and interpolations become opaque, content-derived identifiers
/// in the AST. Markers confined to SQL quotes or comments are plain SQL unless a
/// Dataform block or unquoted interpolation is present. No JavaScript runs.
/// Spans always index the input, including any SQLX blocks.
/// Printed analysis trees can contain placeholders. Use [`parse_statements_strict`] on
/// compiled SQL before execution.
pub fn parse_script(sql: &str) -> Result<ParsedScript> {
    let tokens = sqlx_input::tokens(sql, tokenize)?;
    let mut parser = Parser::new(sql, tokens);
    let (statements, spans) = parser.parse_statement_list()?;
    if sql.contains("${") {
        sqlx_input::restore_tokens(sql, &mut parser.tokens, &mut parser.roles);
    }
    Ok(ParsedScript {
        statements,
        roles: parser.roles,
        tokens: parser.tokens,
        spans,
    })
}

/// Parse compiled GoogleSQL without SQLX preprocessing. Reject unresolved templates
/// and SQLX placeholders, including ones in quoted names or literals.
/// This does not check whether the statements are read-only.
pub fn parse_statements_strict(sql: &str) -> Result<Vec<Statement>> {
    sqlx_input::ensure_compiled(sql)?;
    plain_statements(sql)
}

fn plain_statements(sql: &str) -> Result<Vec<Statement>> {
    let tokens = tokenize(sql)?;
    Ok(Parser::new(sql, tokens).parse_statement_list()?.0)
}

/// Parse one GoogleSQL query without interpreting SQLX syntax. Use this for
/// plain SQL round trips where template-like text in a literal must survive.
/// For execution, use [`parse_query_strict`] to reject unresolved placeholders.
pub fn parse_query_plain(sql: &str) -> Result<Query> {
    as_query(sql, one_statement(sql, plain_statements(sql)?)?)
}

/// [`parse_statements_strict`] requiring exactly one statement.
pub fn parse_statement_strict(sql: &str) -> Result<Statement> {
    one_statement(sql, parse_statements_strict(sql)?)
}

/// [`parse_statement_strict`] requiring a query.
pub fn parse_query_strict(sql: &str) -> Result<Query> {
    as_query(sql, parse_statement_strict(sql)?)
}

/// Parse exactly one statement.
pub fn parse_statement(sql: &str) -> Result<Statement> {
    one_statement(sql, parse_statements(sql)?)
}

fn one_statement(sql: &str, mut statements: Vec<Statement>) -> Result<Statement> {
    match statements.len() {
        1 => Ok(statements.remove(0)),
        0 => Err(SqlError::parse(
            sql,
            Span::new(0, sql.len()),
            "expected a statement",
        )),
        n => Err(SqlError::parse(
            sql,
            Span::new(0, sql.len()),
            format!("expected one statement, found {n}"),
        )),
    }
}

/// Parse exactly one query (a trailing semicolon is allowed).
/// SQLX is accepted for analysis as in [`parse_script`].
pub fn parse_query(sql: &str) -> Result<Query> {
    as_query(sql, parse_statement(sql)?)
}

fn as_query(sql: &str, statement: Statement) -> Result<Query> {
    match statement {
        Statement::Query(q) => Ok(*q),
        _ => Err(SqlError::parse(
            sql,
            Span::new(0, sql.len()),
            "expected a query",
        )),
    }
}

/// Parse every statement of `sql` accepting the Spark/Calcite constructs BigQuery lacks, each
/// desugared to plain BigQuery syntax with the same meaning:
///
/// * `a LEFT SEMI JOIN b ON c` and `a LEFT ANTI JOIN b ON c` (`a` one aliased or named factor
///   that has no joins before) become `(SELECT * FROM a WHERE [NOT] EXISTS (SELECT 1 FROM b
///   WHERE c)) AS a`;
/// * `(VALUES (1, 2), (3, 4)) AS t(x, y)` becomes `(SELECT 1 AS x, 2 AS y UNION ALL SELECT 3, 4) AS t`
///   (columns without a list are named `EXPR$0`, `EXPR$1`, ...);
/// * `SUBSTRING(x FROM a FOR b)` becomes `SUBSTRING(x, a, b)`;
/// * `$` inside identifiers (`EXPR$0`) and at the start of one (`$f1`).
///
/// Queries BigQuery accepts parse exactly as with [`parse_statements`].
pub fn parse_statements_extended(sql: &str) -> Result<Vec<Statement>> {
    let tokens = sqlx_input::tokens(sql, crate::token::tokenize_extended)?;
    let mut parser = Parser::new(sql, tokens).with_extended_syntax();
    Ok(parser.parse_statement_list()?.0)
}

/// Parse exactly one query accepting the constructs of [`parse_statements_extended`].
pub fn parse_query_extended(sql: &str) -> Result<Query> {
    let mut statements = parse_statements_extended(sql)?;
    match (statements.len(), statements.pop()) {
        (1, Some(Statement::Query(q))) => Ok(*q),
        _ => Err(SqlError::parse(
            sql,
            Span::new(0, sql.len()),
            "expected one query",
        )),
    }
}

/// Parse one expression.
pub fn parse_expr(sql: &str) -> Result<Expr> {
    let tokens = sqlx_input::tokens(sql, tokenize)?;
    let mut parser = Parser::new(sql, tokens);
    let expr = parser.parse_expr()?;
    parser.expect_end()?;
    Ok(expr)
}

/// Parse one data type (`ARRAY<STRUCT<a INT64>>`).
pub fn parse_data_type(sql: &str) -> Result<DataType> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser::new(sql, tokens);
    let ty = parser.parse_data_type()?;
    parser.expect_end()?;
    Ok(ty)
}

/// Words that may name a function even though they are reserved.
const RESERVED_FUNCTIONS: &[&str] = &[
    "IF", "LEFT", "RIGHT", "GROUPING", "RANGE", "COLLATE", "CONTAINS",
];

/// Functions BigQuery accepts without parentheses.
const NO_PAREN_FUNCTIONS: &[&str] = &[
    "CURRENT_DATE",
    "CURRENT_DATETIME",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
];

/// Words that end a block of statements.
const BLOCK_TERMINATORS: &[&str] = &["END", "ELSE", "ELSEIF", "WHEN", "UNTIL", "EXCEPTION"];

/// The recursive-descent parser over significant tokens.
pub struct Parser<'a> {
    src: &'a str,
    tokens: Vec<Token>,
    roles: Vec<TokenRole>,
    pos: usize,
    depth: usize,
    /// One past the highest token index whose role was set.
    touched: usize,
    /// Tokens split by [`Parser::expect_gt`], with their original form, so a failed attempt can undo them.
    splits: Vec<(usize, Token)>,
    /// Spark/Calcite constructs BigQuery lacks are accepted and desugared (see
    /// [`parse_query_extended`]).
    extended: bool,
    /// Present only for the `*_recorded` entry points; each hook is one `Option` check.
    recorder: Option<Box<Recorder>>,
}

impl<'a> Parser<'a> {
    pub fn new(src: &'a str, tokens: Vec<Token>) -> Self {
        let roles = vec![TokenRole::Other; tokens.len()];
        Parser {
            src,
            tokens,
            roles,
            pos: 0,
            depth: 0,
            touched: 0,
            splits: Vec::new(),
            extended: false,
            recorder: None,
        }
    }

    /// Record the source span of every expression and select item (see [`crate::source_map`]).
    pub(crate) fn with_recorder(mut self) -> Self {
        self.recorder = Some(Box::default());
        self
    }

    pub(crate) fn take_recorder(&mut self) -> Recorder {
        self.recorder.take().map(|r| *r).unwrap_or_default()
    }

    /// Record `expr`, which was read from token `start` up to the current position.
    fn note_expr(&mut self, start: usize, expr: &Expr) {
        self.note_built(start, expr, None);
    }

    /// [`note_expr`](Self::note_expr) for an expression just built from the one before it,
    /// whose record was `left` (see [`Recorder::last_hint`]).
    fn note_built(&mut self, start: usize, expr: &Expr, left: Option<Hint>) {
        if let Some(recorder) = self.recorder.as_deref_mut() {
            if self.pos > start {
                let span = Span::new(
                    self.tokens[start].span.start,
                    self.tokens[self.pos - 1].span.end,
                );
                recorder.push_expr(span, expr, left);
            }
        }
    }

    /// Forget the last recorded expression (a dotted path absorbs the name before it).
    fn unnote_last_expr(&mut self) {
        if let Some(recorder) = self.recorder.as_deref_mut() {
            recorder.pop_expr();
        }
    }

    fn item_record(&self, start: usize, item: &SelectItem) -> ItemRec {
        let last = self.tokens[self.pos - 1].span;
        let alias = matches!(item, SelectItem::Expr { alias: Some(_), .. }).then_some(last);
        ItemRec::new(
            Span::new(self.tokens[start].span.start, last.end),
            alias,
            item,
        )
    }

    /// Accept the Spark/Calcite constructs listed at [`parse_query_extended`].
    pub fn with_extended_syntax(mut self) -> Self {
        self.extended = true;
        self
    }

    // ------------------------------------------------------------------ token helpers

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_nth(&self, n: usize) -> Option<&Token> {
        self.tokens.get(self.pos + n)
    }

    fn at_end(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn peek_keyword(&self, keyword: &str) -> bool {
        self.peek().is_some_and(|t| t.is_keyword(keyword))
    }

    fn peek_nth_keyword(&self, n: usize, keyword: &str) -> bool {
        self.peek_nth(n).is_some_and(|t| t.is_keyword(keyword))
    }

    fn peek_any_keyword(&self, keywords: &[&str]) -> bool {
        keywords.iter().any(|k| self.peek_keyword(k))
    }

    fn peek_punct(&self, punct: Punct) -> bool {
        self.peek().is_some_and(|t| t.is_punct(punct))
    }

    fn peek_nth_punct(&self, n: usize, punct: Punct) -> bool {
        self.peek_nth(n).is_some_and(|t| t.is_punct(punct))
    }

    fn set_role(&mut self, index: usize, role: TokenRole) {
        if let Some(slot) = self.roles.get_mut(index) {
            *slot = role;
            self.touched = self.touched.max(index + 1);
        }
    }

    fn parse_keyword(&mut self, keyword: &str) -> bool {
        if self.peek_keyword(keyword) {
            self.set_role(self.pos, TokenRole::Keyword);
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// All of `keywords` in order, or nothing consumed.
    fn parse_keywords(&mut self, keywords: &[&str]) -> bool {
        if keywords
            .iter()
            .enumerate()
            .all(|(i, k)| self.peek_nth_keyword(i, k))
        {
            for _ in keywords {
                self.set_role(self.pos, TokenRole::Keyword);
                self.pos += 1;
            }
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, keyword: &str) -> Result<()> {
        if self.parse_keyword(keyword) {
            Ok(())
        } else {
            Err(self.error(&format!("expected {keyword}")))
        }
    }

    fn expect_keywords(&mut self, keywords: &[&str]) -> Result<()> {
        for k in keywords {
            self.expect_keyword(k)?;
        }
        Ok(())
    }

    fn consume_punct(&mut self, punct: Punct) -> bool {
        if self.peek_punct(punct) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, punct: Punct) -> Result<()> {
        if self.consume_punct(punct) {
            Ok(())
        } else {
            Err(self.error(&format!("expected '{}'", punct.as_str())))
        }
    }

    /// `>`, splitting a `>>` or `>=` the lexer read as one token (`ARRAY<ARRAY<INT64>>`).
    fn expect_gt(&mut self) -> Result<()> {
        let kind = self.tokens.get(self.pos).map(|t| t.kind.clone());
        match kind {
            Some(TokenKind::Punct(Punct::Gt)) => {
                self.pos += 1;
                Ok(())
            }
            Some(TokenKind::Punct(p @ (Punct::ShiftRight | Punct::GtEq))) => {
                let original = self.tokens[self.pos].clone();
                self.splits.push((self.pos, original));
                let rest = if p == Punct::ShiftRight {
                    Punct::Gt
                } else {
                    Punct::Eq
                };
                let token = &mut self.tokens[self.pos];
                token.kind = TokenKind::Punct(rest);
                token.text = rest.as_str().to_string();
                token.span.start += 1;
                Ok(())
            }
            _ => Err(self.error("expected '>'")),
        }
    }

    fn error(&self, message: &str) -> SqlError {
        let span = match self.peek() {
            Some(t) => t.span,
            None => Span::new(self.src.len(), self.src.len()),
        };
        let found = match self.peek() {
            Some(t) => describe(t),
            None => "end of input".to_string(),
        };
        SqlError::parse(self.src, span, format!("{message}, found {found}"))
    }

    fn expect_end(&self) -> Result<()> {
        if self.at_end() {
            Ok(())
        } else {
            Err(self.error("expected end of input"))
        }
    }

    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            Err(self.error("nested too deeply"))
        } else {
            Ok(())
        }
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    /// Try `f`; on failure rewind (roles included) and return `None`.
    fn attempt<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Option<T> {
        let start = self.pos;
        let depth = self.depth;
        let touched = std::mem::replace(&mut self.touched, start);
        let splits = self.splits.len();
        let recorded = self.recorder.as_deref().map(Recorder::mark);
        let result = f(self);
        let reached = self.touched;
        self.touched = touched.max(reached);
        match result {
            Ok(value) => Some(value),
            Err(_) => {
                // roles past `start` were only ever set by this attempt
                for role in &mut self.roles[start.min(reached)..reached] {
                    *role = TokenRole::Other;
                }
                while self.splits.len() > splits {
                    if let Some((index, token)) = self.splits.pop() {
                        self.tokens[index] = token;
                    }
                }
                if let (Some(recorder), Some(mark)) = (self.recorder.as_deref_mut(), recorded) {
                    recorder.rewind(mark);
                }
                self.pos = start;
                self.depth = depth;
                None
            }
        }
    }

    // ------------------------------------------------------------------ identifiers

    fn is_identifier_token(token: &Token) -> bool {
        match &token.kind {
            TokenKind::Word => !is_reserved_keyword(&token.text),
            TokenKind::QuotedIdentifier(_) => true,
            _ => false,
        }
    }

    fn peek_identifier(&self) -> bool {
        self.peek().is_some_and(Self::is_identifier_token)
    }

    /// An unreserved word or a backtick-quoted name.
    pub fn parse_identifier(&mut self) -> Result<Ident> {
        let Some(token) = self.peek().cloned() else {
            return Err(self.error("expected an identifier"));
        };
        let ident = match token.kind {
            TokenKind::Word if !is_reserved_keyword(&token.text) => Ident::new(token.text),
            TokenKind::QuotedIdentifier(value) => Ident::quoted(value),
            _ => return Err(self.error("expected an identifier")),
        };
        self.set_role(self.pos, TokenRole::Identifier);
        self.pos += 1;
        Ok(ident)
    }

    /// A name part after a dot, where reserved words are allowed.
    fn parse_path_part(&mut self) -> Result<Ident> {
        let Some(token) = self.peek().cloned() else {
            return Err(self.error("expected a name"));
        };
        match token.kind {
            TokenKind::Word => {
                self.set_role(self.pos, TokenRole::Identifier);
                self.pos += 1;
                Ok(Ident::new(token.text))
            }
            TokenKind::QuotedIdentifier(value) => {
                self.set_role(self.pos, TokenRole::Identifier);
                self.pos += 1;
                Ok(Ident::quoted(value))
            }
            TokenKind::Integer => {
                // `t.2020_sales`: digits then an adjacent word
                self.set_role(self.pos, TokenRole::Identifier);
                self.pos += 1;
                let mut text = token.text.clone();
                let mut end = token.span.end;
                while let Some(next) = self.peek() {
                    if next.span.start == end
                        && matches!(next.kind, TokenKind::Word | TokenKind::Integer)
                    {
                        text.push_str(&next.text);
                        end = next.span.end;
                        self.set_role(self.pos, TokenRole::Identifier);
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Ok(Ident::new(text))
            }
            _ => Err(self.error("expected a name")),
        }
    }

    /// A dotted name. With `table`, the first part may hold dashes (`my-project.ds.t`).
    pub fn parse_object_name(&mut self, table: bool) -> Result<ObjectName> {
        let first = if table {
            self.parse_table_name_first_part()?
        } else {
            self.parse_identifier()?
        };
        let mut parts = vec![first];
        while self.peek_punct(Punct::Dot)
            && self.peek_nth(1).is_some_and(|t| {
                matches!(
                    t.kind,
                    TokenKind::Word | TokenKind::QuotedIdentifier(_) | TokenKind::Integer
                )
            })
        {
            self.pos += 1;
            parts.push(self.parse_path_part()?);
        }
        Ok(ObjectName(parts))
    }

    fn parse_table_name_first_part(&mut self) -> Result<Ident> {
        let Some(token) = self.peek().cloned() else {
            return Err(self.error("expected a table name"));
        };
        match &token.kind {
            TokenKind::QuotedIdentifier(_) => self.parse_identifier(),
            TokenKind::Word if !is_reserved_keyword(&token.text) => {
                self.set_role(self.pos, TokenRole::Identifier);
                self.pos += 1;
                let mut text = token.text.clone();
                let mut end = token.span.end;
                // `my-project-123`: dashes and digits written without spaces
                loop {
                    let dash = self
                        .peek()
                        .is_some_and(|t| t.is_punct(Punct::Minus) && t.span.start == end);
                    let after = self.peek_nth(1).cloned();
                    match (dash, after) {
                        (true, Some(next))
                            if next.span.start == end + 1
                                && matches!(next.kind, TokenKind::Word | TokenKind::Integer) =>
                        {
                            text.push('-');
                            text.push_str(&next.text);
                            end = next.span.end;
                            self.set_role(self.pos, TokenRole::Identifier);
                            self.set_role(self.pos + 1, TokenRole::Identifier);
                            self.pos += 2;
                            while let Some(more) = self.peek() {
                                if more.span.start == end
                                    && matches!(more.kind, TokenKind::Word | TokenKind::Integer)
                                {
                                    text.push_str(&more.text);
                                    end = more.span.end;
                                    self.set_role(self.pos, TokenRole::Identifier);
                                    self.pos += 1;
                                } else {
                                    break;
                                }
                            }
                        }
                        _ => break,
                    }
                }
                Ok(Ident::new(text))
            }
            _ => Err(self.error("expected a table name")),
        }
    }

    fn parse_identifier_list(&mut self) -> Result<Vec<Ident>> {
        let mut out = vec![self.parse_identifier()?];
        while self.consume_punct(Punct::Comma) {
            out.push(self.parse_identifier()?);
        }
        Ok(out)
    }

    fn parse_parenthesized_identifiers(&mut self) -> Result<Vec<Ident>> {
        self.expect_punct(Punct::LParen)?;
        let list = self.parse_identifier_list()?;
        self.expect_punct(Punct::RParen)?;
        Ok(list)
    }

    /// `AS name` or an implicit alias. `table` excludes the words that start a table operator.
    fn parse_optional_alias(&mut self, table: bool) -> Result<Option<Ident>> {
        if self.parse_keyword("AS") {
            return self.parse_identifier().map(Some);
        }
        let Some(token) = self.peek() else {
            return Ok(None);
        };
        if !Self::is_identifier_token(token) {
            return Ok(None);
        }
        if table && token.is_word() {
            let upper = token.upper();
            let next_paren = self.peek_nth_punct(1, Punct::LParen);
            if ((upper == "PIVOT" || upper == "MATCH_RECOGNIZE" || upper == "ALIGN") && next_paren)
                || (upper == "UNPIVOT"
                    && (next_paren
                        || self.peek_nth_keyword(1, "INCLUDE")
                        || self.peek_nth_keyword(1, "EXCLUDE")))
            {
                return Ok(None);
            }
        }
        self.parse_identifier().map(Some)
    }

    // ------------------------------------------------------------------ statements

    fn parse_statement_list(&mut self) -> Result<(Vec<Statement>, Vec<Span>)> {
        let mut statements = Vec::new();
        let mut spans = Vec::new();
        loop {
            while self.consume_punct(Punct::Semicolon) {}
            if self.at_end() {
                break;
            }
            let start = self.tokens[self.pos].span.start;
            let statement = self.parse_statement()?;
            let end = self.tokens[self.pos - 1].span.end;
            statements.push(statement);
            spans.push(Span::new(start, end));
            if self.at_end() {
                break;
            }
            if !self.consume_punct(Punct::Semicolon) {
                return Err(self.error("expected ';' or end of input after the statement"));
            }
        }
        Ok((statements, spans))
    }

    /// Statements up to one of `terminators` (each followed by a semicolon).
    fn parse_block(&mut self, terminators: &[&str]) -> Result<Vec<Statement>> {
        let mut out = Vec::new();
        loop {
            while self.consume_punct(Punct::Semicolon) {}
            if self.at_end() {
                return Err(self.error("unterminated block"));
            }
            if self.peek_any_keyword(terminators) && !self.terminator_is_statement() {
                break;
            }
            out.push(self.parse_statement()?);
            if !self.consume_punct(Punct::Semicolon) && !self.peek_any_keyword(BLOCK_TERMINATORS) {
                return Err(self.error("expected ';' after the statement"));
            }
        }
        Ok(out)
    }

    /// `WHEN` can only be a terminator; `END` always is. Nothing to disambiguate today, but a
    /// statement starting with `CASE` is not confused with the block terminators.
    fn terminator_is_statement(&self) -> bool {
        false
    }

    /// Parse one statement at the current position.
    pub fn parse_statement(&mut self) -> Result<Statement> {
        self.enter()?;
        let result = self.parse_statement_inner();
        self.leave();
        result
    }

    fn parse_statement_inner(&mut self) -> Result<Statement> {
        let start = self.pos;
        // `label: BEGIN|LOOP|WHILE|FOR|REPEAT`
        let label = if self.peek_identifier()
            && self.peek_nth_punct(1, Punct::Colon)
            && ["BEGIN", "LOOP", "WHILE", "FOR", "REPEAT"]
                .iter()
                .any(|k| self.peek_nth_keyword(2, k))
        {
            let label = self.parse_identifier()?;
            self.pos += 1;
            Some(label)
        } else {
            None
        };
        let labelled = label.is_some();
        let Some(token) = self.peek().cloned() else {
            return Err(self.error("expected a statement"));
        };
        if token.is_punct(Punct::LParen) {
            return Ok(Statement::Query(Box::new(self.parse_query()?)));
        }
        if !token.is_word() {
            return Err(self.error("expected a statement"));
        }
        let statement = match token.upper().as_str() {
            "SELECT" | "WITH" | "FROM" => Statement::Query(Box::new(self.parse_query()?)),
            "CREATE" => self.parse_create(start)?,
            "INSERT" => self.parse_insert()?,
            "UPDATE" => self.parse_update()?,
            "DELETE" => self.parse_delete()?,
            "MERGE" => self.parse_merge()?,
            "DROP" => self.parse_drop(start)?,
            "ALTER" => self.parse_alter(start)?,
            "TRUNCATE" => {
                self.expect_keywords(&["TRUNCATE", "TABLE"])?;
                Statement::Truncate {
                    name: self.parse_object_name(true)?,
                }
            }
            "DECLARE" => self.parse_declare()?,
            "SET" => self.parse_set()?,
            "BEGIN" => self.parse_begin(label)?,
            "IF" => self.parse_if()?,
            "LOOP" => {
                self.expect_keyword("LOOP")?;
                let body = self.parse_block(&["END"])?;
                self.expect_keywords(&["END", "LOOP"])?;
                self.skip_end_label(&label);
                Statement::Loop { label, body }
            }
            "WHILE" => {
                self.expect_keyword("WHILE")?;
                let condition = self.parse_expr()?;
                self.expect_keyword("DO")?;
                let body = self.parse_block(&["END"])?;
                self.expect_keywords(&["END", "WHILE"])?;
                self.skip_end_label(&label);
                Statement::While {
                    label,
                    condition,
                    body,
                }
            }
            "FOR" => {
                self.expect_keyword("FOR")?;
                let variable = self.parse_identifier()?;
                self.expect_keyword("IN")?;
                self.expect_punct(Punct::LParen)?;
                let query = self.parse_query()?;
                self.expect_punct(Punct::RParen)?;
                self.expect_keyword("DO")?;
                let body = self.parse_block(&["END"])?;
                self.expect_keywords(&["END", "FOR"])?;
                self.skip_end_label(&label);
                Statement::ForIn {
                    label,
                    variable,
                    query: Box::new(query),
                    body,
                }
            }
            "REPEAT" => {
                self.expect_keyword("REPEAT")?;
                let body = self.parse_block(&["UNTIL"])?;
                self.expect_keyword("UNTIL")?;
                let until = self.parse_expr()?;
                self.expect_keywords(&["END", "REPEAT"])?;
                self.skip_end_label(&label);
                Statement::Repeat { label, body, until }
            }
            "CASE" => self.parse_case_statement()?,
            "BREAK" | "LEAVE" | "CONTINUE" | "ITERATE" => {
                let kind = match token.upper().as_str() {
                    "BREAK" => ControlKind::Break,
                    "LEAVE" => ControlKind::Leave,
                    "CONTINUE" => ControlKind::Continue,
                    _ => ControlKind::Iterate,
                };
                self.set_role(self.pos, TokenRole::Keyword);
                self.pos += 1;
                let label = if self.peek_identifier() {
                    Some(self.parse_identifier()?)
                } else {
                    None
                };
                Statement::Control { kind, label }
            }
            "RETURN" => {
                self.expect_keyword("RETURN")?;
                Statement::Return
            }
            "RAISE" => {
                self.expect_keyword("RAISE")?;
                let message = if self.parse_keywords(&["USING", "MESSAGE"]) {
                    self.expect_punct(Punct::Eq)?;
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                Statement::Raise { message }
            }
            "CALL" => {
                self.expect_keyword("CALL")?;
                let procedure = self.parse_object_name(true)?;
                self.set_role(self.pos - 1, TokenRole::Function);
                self.expect_punct(Punct::LParen)?;
                let mut args = Vec::new();
                if !self.peek_punct(Punct::RParen) {
                    args.push(self.parse_expr()?);
                    while self.consume_punct(Punct::Comma) {
                        args.push(self.parse_expr()?);
                    }
                }
                self.expect_punct(Punct::RParen)?;
                Statement::Call { procedure, args }
            }
            "EXECUTE" => self.parse_execute()?,
            "ASSERT" => {
                self.expect_keyword("ASSERT")?;
                let condition = self.parse_expr()?;
                let description = if self.parse_keyword("AS") {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                Statement::Assert {
                    condition,
                    description,
                }
            }
            "COMMIT" | "ROLLBACK" => {
                let kind = if token.is_keyword("COMMIT") {
                    TransactionKind::Commit
                } else {
                    TransactionKind::Rollback
                };
                self.set_role(self.pos, TokenRole::Keyword);
                self.pos += 1;
                self.parse_keyword("TRANSACTION");
                Statement::Transaction(kind)
            }
            "EXPORT" if self.peek_nth_keyword(1, "DATA") => self.parse_export()?,
            "LOAD" if self.peek_nth_keyword(1, "DATA") => self.parse_load(start)?,
            _ => self.parse_raw(start)?,
        };
        if labelled
            && !matches!(
                statement,
                Statement::BeginEnd { .. }
                    | Statement::Loop { .. }
                    | Statement::While { .. }
                    | Statement::ForIn { .. }
                    | Statement::Repeat { .. }
            )
        {
            return Err(self.error("a label must precede a block or loop"));
        }
        Ok(statement)
    }

    fn skip_end_label(&mut self, label: &Option<Ident>) {
        if label.is_some() && self.peek_identifier() {
            self.pos += 1;
        }
    }

    /// The statement from `start` to its top-level semicolon, kept as text.
    fn parse_raw(&mut self, start: usize) -> Result<Statement> {
        self.pos = start;
        let mut depth = 0usize;
        let begin = self.tokens[start].span.start;
        let mut end = begin;
        while let Some(token) = self.peek() {
            match token.kind {
                TokenKind::Punct(Punct::LParen) | TokenKind::Punct(Punct::LBracket) => depth += 1,
                TokenKind::Punct(Punct::RParen) | TokenKind::Punct(Punct::RBracket) => {
                    depth = depth.saturating_sub(1)
                }
                TokenKind::Punct(Punct::Semicolon) if depth == 0 => break,
                _ => {}
            }
            end = token.span.end;
            self.pos += 1;
        }
        Ok(Statement::Raw(self.src[begin..end].to_string()))
    }

    fn parse_create(&mut self, start: usize) -> Result<Statement> {
        self.expect_keyword("CREATE")?;
        let or_replace = self.parse_keywords(&["OR", "REPLACE"]);
        let temporary = self.parse_keyword("TEMP") || self.parse_keyword("TEMPORARY");
        if self.parse_keywords(&["TABLE", "FUNCTION"]) {
            return self.parse_create_table_function(or_replace, temporary);
        }
        if self.parse_keyword("TABLE") {
            return self.parse_create_table(or_replace, temporary, TableKind::Table);
        }
        if self.peek_keyword("EXTERNAL") || self.peek_keyword("SNAPSHOT") {
            let kind = if self.parse_keyword("EXTERNAL") {
                TableKind::External
            } else {
                self.expect_keyword("SNAPSHOT")?;
                TableKind::Snapshot
            };
            if !self.parse_keyword("TABLE") {
                return self.parse_raw(start);
            }
            // unusual external-table clauses stay as text rather than failing
            return match self.attempt(|p| p.parse_create_table(or_replace, temporary, kind)) {
                Some(statement) => Ok(statement),
                None => self.parse_raw(start),
            };
        }
        if self.parse_keywords(&["MATERIALIZED", "VIEW"]) {
            return self.parse_create_view(or_replace, true);
        }
        if self.parse_keyword("VIEW") {
            return self.parse_create_view(or_replace, false);
        }
        if self.parse_keywords(&["AGGREGATE", "FUNCTION"]) {
            return self.parse_create_function(or_replace, temporary, true, start);
        }
        if self.parse_keyword("FUNCTION") {
            return self.parse_create_function(or_replace, temporary, false, start);
        }
        if self.parse_keyword("PROCEDURE") {
            return match self.attempt(|p| p.parse_create_procedure(or_replace)) {
                Some(statement) => Ok(statement),
                None => self.parse_raw(start),
            };
        }
        if self.parse_keyword("SCHEMA") {
            let if_not_exists = self.parse_keywords(&["IF", "NOT", "EXISTS"]);
            let name = self.parse_object_name(true)?;
            let default_collate = if self.parse_keywords(&["DEFAULT", "COLLATE"]) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            let options = self.parse_optional_options()?;
            return Ok(Statement::CreateSchema(Box::new(CreateSchema {
                if_not_exists,
                name,
                default_collate,
                options,
            })));
        }
        self.parse_raw(start)
    }

    fn parse_optional_options(&mut self) -> Result<Vec<SqlOption>> {
        if self.peek_keyword("OPTIONS") && self.peek_nth_punct(1, Punct::LParen) {
            self.parse_keyword("OPTIONS");
            self.parse_options_body()
        } else {
            Ok(Vec::new())
        }
    }

    fn parse_options_body(&mut self) -> Result<Vec<SqlOption>> {
        self.expect_punct(Punct::LParen)?;
        let mut options = Vec::new();
        while !self.peek_punct(Punct::RParen) {
            let name = self.parse_path_part()?;
            self.expect_punct(Punct::Eq)?;
            let value = self.parse_expr()?;
            options.push(SqlOption { name, value });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RParen)?;
        Ok(options)
    }

    fn parse_cluster_by(&mut self) -> Result<Vec<Expr>> {
        let mut out = vec![self.parse_expr()?];
        while self.consume_punct(Punct::Comma) {
            out.push(self.parse_expr()?);
        }
        Ok(out)
    }

    fn parse_create_table(
        &mut self,
        or_replace: bool,
        temporary: bool,
        kind: TableKind,
    ) -> Result<Statement> {
        let if_not_exists = self.parse_keywords(&["IF", "NOT", "EXISTS"]);
        let name = self.parse_object_name(true)?;
        let mut table = CreateTable {
            or_replace,
            temporary,
            kind,
            if_not_exists,
            name,
            columns: Vec::new(),
            constraints: Vec::new(),
            copy: None,
            with_connection: None,
            default_collate: None,
            partition_by: None,
            cluster_by: Vec::new(),
            options: Vec::new(),
            query: None,
        };
        if self.peek_punct(Punct::LParen) && !self.paren_starts_query() {
            self.pos += 1;
            loop {
                if self.peek_keyword("PRIMARY")
                    || self.peek_keyword("FOREIGN")
                    || self.peek_keyword("CONSTRAINT")
                {
                    table.constraints.push(self.parse_table_constraint()?);
                } else {
                    table.columns.push(self.parse_column_def()?);
                }
                if !self.consume_punct(Punct::Comma) || self.peek_punct(Punct::RParen) {
                    break;
                }
            }
            self.expect_punct(Punct::RParen)?;
        }
        loop {
            if self.peek_any_keyword(&["LIKE", "COPY", "CLONE"]) && table.copy.is_none() {
                let copy_kind = if self.parse_keyword("LIKE") {
                    CopyKind::Like
                } else if self.parse_keyword("COPY") {
                    CopyKind::Copy
                } else {
                    self.expect_keyword("CLONE")?;
                    CopyKind::Clone
                };
                let source = self.parse_object_name(true)?;
                let system_time = self.parse_system_time()?;
                table.copy = Some(TableCopy {
                    kind: copy_kind,
                    source,
                    system_time,
                });
            } else if self.parse_keywords(&["DEFAULT", "COLLATE"]) {
                table.default_collate = Some(self.parse_expr()?);
            } else if self.parse_keywords(&["PARTITION", "BY"]) {
                table.partition_by = Some(self.parse_expr()?);
            } else if self.parse_keywords(&["CLUSTER", "BY"]) {
                table.cluster_by = self.parse_cluster_by()?;
            } else if self.parse_keywords(&["WITH", "CONNECTION"]) {
                table.with_connection = Some(self.parse_object_name(true)?);
            } else if self.peek_keyword("OPTIONS") && self.peek_nth_punct(1, Punct::LParen) {
                table.options = self.parse_optional_options()?;
            } else if self.parse_keyword("AS") {
                table.query = Some(Box::new(self.parse_query()?));
                break;
            } else {
                break;
            }
        }
        Ok(Statement::CreateTable(Box::new(table)))
    }

    fn parse_system_time(&mut self) -> Result<Option<Expr>> {
        if self.parse_keywords(&["FOR", "SYSTEM_TIME", "AS", "OF"]) {
            Ok(Some(self.parse_expr()?))
        } else {
            Ok(None)
        }
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint> {
        let name = if self.parse_keyword("CONSTRAINT") {
            Some(self.parse_identifier()?)
        } else {
            None
        };
        if self.parse_keywords(&["PRIMARY", "KEY"]) {
            let columns = self.parse_parenthesized_identifiers()?;
            let not_enforced = self.parse_keywords(&["NOT", "ENFORCED"]);
            return Ok(TableConstraint::PrimaryKey {
                columns,
                not_enforced,
            });
        }
        self.expect_keywords(&["FOREIGN", "KEY"])?;
        let columns = self.parse_parenthesized_identifiers()?;
        self.expect_keyword("REFERENCES")?;
        let foreign_table = self.parse_object_name(true)?;
        let referred_columns = self.parse_parenthesized_identifiers()?;
        let not_enforced = self.parse_keywords(&["NOT", "ENFORCED"]);
        Ok(TableConstraint::ForeignKey {
            name,
            columns,
            foreign_table,
            referred_columns,
            not_enforced,
        })
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef> {
        let name = self.parse_identifier()?;
        let data_type = self.parse_data_type()?;
        let mut column = ColumnDef {
            name,
            data_type,
            collate: None,
            not_null: false,
            default: None,
            primary_key: false,
            options: Vec::new(),
        };
        loop {
            if self.parse_keyword("COLLATE") {
                column.collate = Some(self.parse_expr()?);
            } else if self.parse_keywords(&["NOT", "NULL"]) {
                column.not_null = true;
            } else if self.parse_keyword("DEFAULT") {
                column.default = Some(self.parse_expr()?);
            } else if self.parse_keywords(&["PRIMARY", "KEY", "NOT", "ENFORCED"]) {
                column.primary_key = true;
            } else if self.peek_keyword("OPTIONS") && self.peek_nth_punct(1, Punct::LParen) {
                column.options = self.parse_optional_options()?;
            } else {
                break;
            }
        }
        Ok(column)
    }

    fn parse_create_view(&mut self, or_replace: bool, materialized: bool) -> Result<Statement> {
        let if_not_exists = self.parse_keywords(&["IF", "NOT", "EXISTS"]);
        let name = self.parse_object_name(true)?;
        let mut columns = Vec::new();
        if self.peek_punct(Punct::LParen) && !self.paren_starts_query() {
            self.pos += 1;
            loop {
                let name = self.parse_identifier()?;
                let options = self.parse_optional_options()?;
                columns.push(ViewColumn { name, options });
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RParen)?;
        }
        let mut partition_by = None;
        let mut cluster_by = Vec::new();
        let mut options = Vec::new();
        loop {
            if self.parse_keywords(&["PARTITION", "BY"]) {
                partition_by = Some(self.parse_expr()?);
            } else if self.parse_keywords(&["CLUSTER", "BY"]) {
                cluster_by = self.parse_cluster_by()?;
            } else if self.peek_keyword("OPTIONS") && self.peek_nth_punct(1, Punct::LParen) {
                options = self.parse_optional_options()?;
            } else {
                break;
            }
        }
        self.expect_keyword("AS")?;
        let query = self.parse_query()?;
        Ok(Statement::CreateView(Box::new(CreateView {
            or_replace,
            materialized,
            if_not_exists,
            name,
            columns,
            partition_by,
            cluster_by,
            options,
            query: Box::new(query),
        })))
    }

    fn parse_param_type(&mut self) -> Result<ParamType> {
        if self.parse_keywords(&["ANY", "TYPE"]) {
            return Ok(ParamType::AnyType);
        }
        if self.parse_keywords(&["ANY", "TABLE"]) {
            return Ok(ParamType::AnyTable);
        }
        if self.peek_keyword("TABLE") && self.peek_nth_punct(1, Punct::Lt) {
            self.parse_keyword("TABLE");
            self.pos += 1;
            let fields = self.parse_struct_fields()?;
            return Ok(ParamType::Table(fields));
        }
        Ok(ParamType::Type(self.parse_data_type()?))
    }

    fn parse_function_params(&mut self) -> Result<Vec<FunctionParam>> {
        self.expect_punct(Punct::LParen)?;
        let mut params = Vec::new();
        while !self.peek_punct(Punct::RParen) {
            let name = self.parse_identifier()?;
            let param_type = self.parse_param_type()?;
            let not_aggregate = self.parse_keywords(&["NOT", "AGGREGATE"]);
            params.push(FunctionParam {
                name,
                param_type,
                not_aggregate,
            });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RParen)?;
        Ok(params)
    }

    fn parse_create_function(
        &mut self,
        or_replace: bool,
        temporary: bool,
        aggregate: bool,
        start: usize,
    ) -> Result<Statement> {
        let if_not_exists = self.parse_keywords(&["IF", "NOT", "EXISTS"]);
        let name = self.parse_object_name(true)?;
        self.set_role(self.pos - 1, TokenRole::Function);
        let params = self.parse_function_params()?;
        let mut function = CreateFunction {
            or_replace,
            temporary,
            aggregate,
            if_not_exists,
            name,
            params,
            returns: None,
            determinism: None,
            language: None,
            options: Vec::new(),
            body: FunctionBody::None,
        };
        loop {
            if self.parse_keyword("RETURNS") {
                function.returns = Some(self.parse_data_type()?);
            } else if self.parse_keyword("DETERMINISTIC") {
                function.determinism = Some(true);
            } else if self.parse_keywords(&["NOT", "DETERMINISTIC"]) {
                function.determinism = Some(false);
            } else if self.parse_keyword("LANGUAGE") {
                function.language = Some(self.parse_identifier()?);
            } else if self.peek_keyword("OPTIONS") && self.peek_nth_punct(1, Punct::LParen) {
                function.options = self.parse_optional_options()?;
            } else if self.parse_keywords(&["REMOTE", "WITH", "CONNECTION"]) {
                function.body = FunctionBody::Remote(self.parse_object_name(true)?);
            } else if self.parse_keyword("AS") {
                if self.consume_punct(Punct::LParen) {
                    let expr = if self.peek_query_start() {
                        Expr::Subquery(Box::new(self.parse_query()?))
                    } else {
                        self.parse_expr()?
                    };
                    self.expect_punct(Punct::RParen)?;
                    function.body = FunctionBody::Expr(expr);
                } else {
                    match self.parse_prefix()? {
                        Expr::Literal(lit @ Literal::String(_)) => {
                            function.body = FunctionBody::Code(lit)
                        }
                        _ => return self.parse_raw(start),
                    }
                }
            } else {
                break;
            }
        }
        Ok(Statement::CreateFunction(Box::new(function)))
    }

    fn parse_create_table_function(
        &mut self,
        or_replace: bool,
        temporary: bool,
    ) -> Result<Statement> {
        let if_not_exists = self.parse_keywords(&["IF", "NOT", "EXISTS"]);
        let name = self.parse_object_name(true)?;
        self.set_role(self.pos - 1, TokenRole::Function);
        let params = self.parse_function_params()?;
        let mut returns = None;
        let mut options = Vec::new();
        loop {
            if self.parse_keywords(&["RETURNS", "TABLE"]) {
                if !self.consume_punct(Punct::Lt) {
                    return Err(self.error("expected '<'"));
                }
                returns = Some(self.parse_struct_fields()?);
            } else if self.peek_keyword("OPTIONS") && self.peek_nth_punct(1, Punct::LParen) {
                options = self.parse_optional_options()?;
            } else {
                break;
            }
        }
        self.expect_keyword("AS")?;
        let query = self.parse_query()?;
        Ok(Statement::CreateTableFunction(Box::new(
            CreateTableFunction {
                or_replace,
                temporary,
                if_not_exists,
                name,
                params,
                returns,
                options,
                query: Box::new(query),
            },
        )))
    }

    fn parse_create_procedure(&mut self, or_replace: bool) -> Result<Statement> {
        let if_not_exists = self.parse_keywords(&["IF", "NOT", "EXISTS"]);
        let name = self.parse_object_name(true)?;
        self.set_role(self.pos - 1, TokenRole::Function);
        self.expect_punct(Punct::LParen)?;
        let mut params = Vec::new();
        while !self.peek_punct(Punct::RParen) {
            let mode = if self.parse_keyword("INOUT") {
                Some(ParamMode::InOut)
            } else if self.parse_keyword("OUT") {
                Some(ParamMode::Out)
            } else if self.peek_keyword("IN")
                && self.peek_nth(1).is_some_and(Self::is_identifier_token)
            {
                self.parse_keyword("IN");
                Some(ParamMode::In)
            } else {
                None
            };
            let name = self.parse_identifier()?;
            let param_type = self.parse_param_type()?;
            params.push(ProcedureParam {
                mode,
                name,
                param_type,
            });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RParen)?;
        let options = self.parse_optional_options()?;
        self.expect_keyword("BEGIN")?;
        let body = self.parse_block(&["END", "EXCEPTION"])?;
        let exception = self.parse_exception_handler()?;
        self.expect_keyword("END")?;
        Ok(Statement::CreateProcedure(Box::new(CreateProcedure {
            or_replace,
            if_not_exists,
            name,
            params,
            options,
            body,
            exception,
        })))
    }

    fn parse_exception_handler(&mut self) -> Result<Option<Vec<Statement>>> {
        if self.parse_keyword("EXCEPTION") {
            self.expect_keyword("WHEN")?;
            self.expect_keyword("ERROR")?;
            self.expect_keyword("THEN")?;
            Ok(Some(self.parse_block(&["END"])?))
        } else {
            Ok(None)
        }
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        self.expect_keyword("INSERT")?;
        self.parse_keyword("INTO");
        let table = self.parse_object_name(true)?;
        let columns = if self.peek_punct(Punct::LParen) && !self.paren_starts_query() {
            self.parse_parenthesized_identifiers()?
        } else {
            Vec::new()
        };
        let source = if self.parse_keyword("VALUES") {
            let mut rows = vec![self.parse_values_row()?];
            while self.consume_punct(Punct::Comma) {
                rows.push(self.parse_values_row()?);
            }
            InsertSource::Values(rows)
        } else {
            InsertSource::Query(Box::new(self.parse_query()?))
        };
        Ok(Statement::Insert(Box::new(Insert {
            table,
            columns,
            source,
        })))
    }

    fn parse_values_row(&mut self) -> Result<Vec<Expr>> {
        self.expect_punct(Punct::LParen)?;
        let mut row = vec![self.parse_expr()?];
        while self.consume_punct(Punct::Comma) {
            row.push(self.parse_expr()?);
        }
        self.expect_punct(Punct::RParen)?;
        Ok(row)
    }

    fn parse_assignments(&mut self) -> Result<Vec<Assignment>> {
        let mut out = Vec::new();
        loop {
            let mut target = vec![self.parse_identifier()?];
            while self.consume_punct(Punct::Dot) {
                target.push(self.parse_path_part()?);
            }
            self.expect_punct(Punct::Eq)?;
            let value = self.parse_expr()?;
            out.push(Assignment { target, value });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        Ok(out)
    }

    fn parse_update(&mut self) -> Result<Statement> {
        self.expect_keyword("UPDATE")?;
        let table = self.parse_object_name(true)?;
        let alias = self.parse_optional_alias(false)?;
        self.expect_keyword("SET")?;
        let assignments = self.parse_assignments()?;
        let from = if self.parse_keyword("FROM") {
            self.parse_from_list()?
        } else {
            Vec::new()
        };
        let selection = if self.parse_keyword("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Update(Box::new(Update {
            table,
            alias,
            assignments,
            from,
            selection,
        })))
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_keyword("DELETE")?;
        self.parse_keyword("FROM");
        let table = self.parse_object_name(true)?;
        let alias = self.parse_optional_alias(false)?;
        let selection = if self.parse_keyword("WHERE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Delete(Box::new(Delete {
            table,
            alias,
            selection,
        })))
    }

    fn parse_merge(&mut self) -> Result<Statement> {
        self.expect_keyword("MERGE")?;
        self.parse_keyword("INTO");
        let target = self.parse_object_name(true)?;
        let target_alias = self.parse_optional_alias(false)?;
        self.expect_keyword("USING")?;
        let source = self.parse_table_factor()?;
        self.expect_keyword("ON")?;
        let on = self.parse_expr()?;
        let mut clauses = Vec::new();
        while self.parse_keyword("WHEN") {
            let not = self.parse_keyword("NOT");
            self.expect_keyword("MATCHED")?;
            let mut explicit_by_target = false;
            let kind = if not {
                if self.parse_keywords(&["BY", "SOURCE"]) {
                    MergeMatch::NotMatchedBySource
                } else {
                    explicit_by_target = self.parse_keywords(&["BY", "TARGET"]);
                    MergeMatch::NotMatchedByTarget
                }
            } else {
                MergeMatch::Matched
            };
            let condition = if self.parse_keyword("AND") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect_keyword("THEN")?;
            let action = if self.parse_keyword("UPDATE") {
                self.expect_keyword("SET")?;
                MergeAction::Update(self.parse_assignments()?)
            } else if self.parse_keyword("DELETE") {
                MergeAction::Delete
            } else {
                self.expect_keyword("INSERT")?;
                let columns = if self.peek_punct(Punct::LParen) {
                    self.parse_parenthesized_identifiers()?
                } else {
                    Vec::new()
                };
                if self.parse_keyword("ROW") {
                    MergeAction::Insert {
                        columns,
                        values: Vec::new(),
                        row: true,
                    }
                } else {
                    self.expect_keyword("VALUES")?;
                    let values = self.parse_values_row()?;
                    MergeAction::Insert {
                        columns,
                        values,
                        row: false,
                    }
                }
            };
            clauses.push(MergeClause {
                kind,
                explicit_by_target,
                condition,
                action,
            });
        }
        if clauses.is_empty() {
            return Err(self.error("expected WHEN"));
        }
        Ok(Statement::Merge(Box::new(Merge {
            target,
            target_alias,
            source,
            on,
            clauses,
        })))
    }

    fn parse_object_type(&mut self) -> Option<ObjectType> {
        let checks: &[(&[&str], ObjectType)] = &[
            (&["EXTERNAL", "TABLE"], ObjectType::ExternalTable),
            (&["SNAPSHOT", "TABLE"], ObjectType::SnapshotTable),
            (&["MATERIALIZED", "VIEW"], ObjectType::MaterializedView),
            (&["TABLE", "FUNCTION"], ObjectType::TableFunction),
            (&["TABLE"], ObjectType::Table),
            (&["VIEW"], ObjectType::View),
            (&["SCHEMA"], ObjectType::Schema),
            (&["FUNCTION"], ObjectType::Function),
            (&["PROCEDURE"], ObjectType::Procedure),
            (&["MODEL"], ObjectType::Model),
        ];
        for (words, kind) in checks {
            if self.parse_keywords(words) {
                return Some(*kind);
            }
        }
        None
    }

    fn parse_drop(&mut self, start: usize) -> Result<Statement> {
        self.expect_keyword("DROP")?;
        let Some(object_type) = self.parse_object_type() else {
            return self.parse_raw(start);
        };
        let if_exists = self.parse_keywords(&["IF", "EXISTS"]);
        let name = self.parse_object_name(true)?;
        let cascade = if self.parse_keyword("CASCADE") {
            Some(true)
        } else if self.parse_keyword("RESTRICT") {
            Some(false)
        } else {
            None
        };
        Ok(Statement::Drop(Box::new(Drop {
            object_type,
            if_exists,
            name,
            cascade,
        })))
    }

    fn parse_alter(&mut self, start: usize) -> Result<Statement> {
        self.expect_keyword("ALTER")?;
        let object_type = if self.parse_keywords(&["MATERIALIZED", "VIEW"]) {
            ObjectType::MaterializedView
        } else if self.parse_keyword("TABLE") {
            ObjectType::Table
        } else if self.parse_keyword("VIEW") {
            ObjectType::View
        } else {
            return self.parse_raw(start);
        };
        match self.attempt(|p| p.parse_alter_body(object_type)) {
            Some(statement) => Ok(statement),
            None => self.parse_raw(start),
        }
    }

    fn parse_alter_body(&mut self, object_type: ObjectType) -> Result<Statement> {
        let if_exists = self.parse_keywords(&["IF", "EXISTS"]);
        let name = self.parse_object_name(true)?;
        let mut actions = Vec::new();
        loop {
            let action = if self.parse_keywords(&["ADD", "COLUMN"]) {
                let if_not_exists = self.parse_keywords(&["IF", "NOT", "EXISTS"]);
                AlterAction::AddColumn {
                    if_not_exists,
                    column: self.parse_column_def()?,
                }
            } else if self.parse_keywords(&["DROP", "COLUMN"]) {
                let if_exists = self.parse_keywords(&["IF", "EXISTS"]);
                AlterAction::DropColumn {
                    if_exists,
                    name: self.parse_identifier()?,
                }
            } else if self.parse_keywords(&["RENAME", "TO"]) {
                AlterAction::RenameTo(self.parse_object_name(true)?)
            } else if self.parse_keywords(&["RENAME", "COLUMN"]) {
                let if_exists = self.parse_keywords(&["IF", "EXISTS"]);
                let from = self.parse_identifier()?;
                self.expect_keyword("TO")?;
                AlterAction::RenameColumn {
                    if_exists,
                    from,
                    to: self.parse_identifier()?,
                }
            } else if self.parse_keywords(&["SET", "DEFAULT", "COLLATE"]) {
                AlterAction::SetDefaultCollate(self.parse_expr()?)
            } else if self.parse_keywords(&["SET", "OPTIONS"]) {
                AlterAction::SetOptions(self.parse_options_body()?)
            } else if self.parse_keywords(&["ALTER", "COLUMN"]) {
                let if_exists = self.parse_keywords(&["IF", "EXISTS"]);
                let name = self.parse_identifier()?;
                let action = if self.parse_keywords(&["SET", "OPTIONS"]) {
                    AlterColumnAction::SetOptions(self.parse_options_body()?)
                } else if self.parse_keywords(&["DROP", "NOT", "NULL"]) {
                    AlterColumnAction::DropNotNull
                } else if self.parse_keywords(&["SET", "DATA", "TYPE"]) {
                    AlterColumnAction::SetDataType(self.parse_data_type()?)
                } else if self.parse_keywords(&["SET", "DEFAULT"]) {
                    AlterColumnAction::SetDefault(self.parse_expr()?)
                } else if self.parse_keywords(&["DROP", "DEFAULT"]) {
                    AlterColumnAction::DropDefault
                } else {
                    return Err(self.error("unsupported ALTER COLUMN action"));
                };
                AlterAction::AlterColumn {
                    if_exists,
                    name,
                    action,
                }
            } else {
                return Err(self.error("unsupported ALTER action"));
            };
            actions.push(action);
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        if !(self.at_end() || self.peek_punct(Punct::Semicolon)) {
            return Err(self.error("unsupported ALTER clause"));
        }
        Ok(Statement::AlterTable(Box::new(AlterTable {
            object_type,
            if_exists,
            name,
            actions,
        })))
    }

    fn parse_declare(&mut self) -> Result<Statement> {
        self.expect_keyword("DECLARE")?;
        let names = self.parse_identifier_list()?;
        let data_type =
            if self.peek_keyword("DEFAULT") || self.at_end() || self.peek_punct(Punct::Semicolon) {
                None
            } else {
                Some(self.parse_data_type()?)
            };
        let default = if self.parse_keyword("DEFAULT") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Declare {
            names,
            data_type,
            default,
        })
    }

    fn parse_set(&mut self) -> Result<Statement> {
        self.expect_keyword("SET")?;
        let targets = if self.consume_punct(Punct::LParen) {
            let mut out = vec![self.parse_set_target()?];
            while self.consume_punct(Punct::Comma) {
                out.push(self.parse_set_target()?);
            }
            self.expect_punct(Punct::RParen)?;
            out
        } else {
            vec![self.parse_set_target()?]
        };
        self.expect_punct(Punct::Eq)?;
        let value = self.parse_expr()?;
        Ok(Statement::Set { targets, value })
    }

    fn parse_set_target(&mut self) -> Result<Expr> {
        let start = self.pos;
        let target = self.parse_set_target_path()?;
        // the tree visits the targets like any expression, so they need their own records or an
        // equal value (`SET x = x`) would be paired with the wrong one
        self.note_expr(start, &target);
        Ok(target)
    }

    fn parse_set_target_path(&mut self) -> Result<Expr> {
        if let Some(TokenKind::SystemVariable(name)) = self.peek().map(|t| t.kind.clone()) {
            self.pos += 1;
            return Ok(Expr::Parameter(Parameter::System(name)));
        }
        let first = self.parse_identifier()?;
        let mut parts = vec![first];
        while self.consume_punct(Punct::Dot) {
            parts.push(self.parse_path_part()?);
        }
        Ok(if parts.len() == 1 {
            Expr::Identifier(parts.remove(0))
        } else {
            Expr::CompoundIdentifier(parts)
        })
    }

    fn parse_begin(&mut self, label: Option<Ident>) -> Result<Statement> {
        self.expect_keyword("BEGIN")?;
        if self.parse_keyword("TRANSACTION") || self.at_end() || self.peek_punct(Punct::Semicolon) {
            if label.is_some() {
                return Err(self.error("a label must precede a block or loop"));
            }
            return Ok(Statement::Transaction(TransactionKind::Begin));
        }
        let body = self.parse_block(&["END", "EXCEPTION"])?;
        let exception = self.parse_exception_handler()?;
        self.expect_keyword("END")?;
        self.skip_end_label(&label);
        Ok(Statement::BeginEnd {
            label,
            body,
            exception,
        })
    }

    fn parse_if(&mut self) -> Result<Statement> {
        self.expect_keyword("IF")?;
        let mut branches = Vec::new();
        let condition = self.parse_expr()?;
        self.expect_keyword("THEN")?;
        let body = self.parse_block(&["ELSEIF", "ELSE", "END"])?;
        branches.push(ConditionalBlock { condition, body });
        let mut else_branch = None;
        loop {
            if self.parse_keyword("ELSEIF") {
                let condition = self.parse_expr()?;
                self.expect_keyword("THEN")?;
                let body = self.parse_block(&["ELSEIF", "ELSE", "END"])?;
                branches.push(ConditionalBlock { condition, body });
            } else if self.parse_keyword("ELSE") {
                else_branch = Some(self.parse_block(&["END"])?);
            } else {
                break;
            }
        }
        self.expect_keywords(&["END", "IF"])?;
        Ok(Statement::If {
            branches,
            else_branch,
        })
    }

    fn parse_case_statement(&mut self) -> Result<Statement> {
        self.expect_keyword("CASE")?;
        let operand = if self.peek_keyword("WHEN") {
            None
        } else {
            Some(self.parse_expr()?)
        };
        let mut branches = Vec::new();
        while self.parse_keyword("WHEN") {
            let condition = self.parse_expr()?;
            self.expect_keyword("THEN")?;
            let body = self.parse_block(&["WHEN", "ELSE", "END"])?;
            branches.push(ConditionalBlock { condition, body });
        }
        let else_branch = if self.parse_keyword("ELSE") {
            Some(self.parse_block(&["END"])?)
        } else {
            None
        };
        self.expect_keywords(&["END", "CASE"])?;
        Ok(Statement::Case {
            operand,
            branches,
            else_branch,
        })
    }

    fn parse_execute(&mut self) -> Result<Statement> {
        self.expect_keywords(&["EXECUTE", "IMMEDIATE"])?;
        let sql = self.parse_expr()?;
        let into = if self.parse_keyword("INTO") {
            self.parse_identifier_list()?
        } else {
            Vec::new()
        };
        let mut using = Vec::new();
        if self.parse_keyword("USING") {
            loop {
                let expr = self.parse_expr()?;
                let alias = if self.parse_keyword("AS") {
                    Some(self.parse_identifier()?)
                } else {
                    None
                };
                using.push(ExprWithAlias { expr, alias });
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
        }
        Ok(Statement::ExecuteImmediate { sql, into, using })
    }

    fn parse_export(&mut self) -> Result<Statement> {
        self.expect_keywords(&["EXPORT", "DATA"])?;
        let connection = if self.parse_keywords(&["WITH", "CONNECTION"]) {
            Some(self.parse_object_name(true)?)
        } else {
            None
        };
        let options = self.parse_optional_options()?;
        self.expect_keyword("AS")?;
        let query = self.parse_query()?;
        Ok(Statement::ExportData(Box::new(ExportData {
            connection,
            options,
            query: Box::new(query),
        })))
    }

    fn parse_load(&mut self, start: usize) -> Result<Statement> {
        self.expect_keywords(&["LOAD", "DATA"])?;
        let overwrite = if self.parse_keyword("OVERWRITE") {
            true
        } else if self.parse_keyword("INTO") {
            false
        } else {
            return self.parse_raw(start);
        };
        let temporary = if self.parse_keyword("TEMP") || self.parse_keyword("TEMPORARY") {
            self.expect_keyword("TABLE")?;
            true
        } else {
            false
        };
        let table = self.parse_object_name(true)?;
        let rest_start = self.peek().map(|t| t.span.start);
        let mut depth = 0usize;
        let mut end = rest_start.unwrap_or(self.src.len());
        while let Some(token) = self.peek() {
            match token.kind {
                TokenKind::Punct(Punct::LParen) => depth += 1,
                TokenKind::Punct(Punct::RParen) => depth = depth.saturating_sub(1),
                TokenKind::Punct(Punct::Semicolon) if depth == 0 => break,
                _ => {}
            }
            end = token.span.end;
            self.pos += 1;
        }
        let rest = rest_start
            .map(|s| self.src[s..end].to_string())
            .unwrap_or_default();
        Ok(Statement::LoadData(Box::new(LoadData {
            overwrite,
            temporary,
            table,
            rest,
        })))
    }

    // ------------------------------------------------------------------ queries

    /// Whether the `(` at the current position opens a query rather than an expression or join.
    fn paren_starts_query(&self) -> bool {
        let mut n = 0;
        while self.peek_nth_punct(n, Punct::LParen) {
            n += 1;
        }
        n > 0
            && self.peek_nth(n).is_some_and(|t| {
                t.is_keyword("SELECT") || t.is_keyword("WITH") || t.is_keyword("FROM")
            })
    }

    fn peek_query_start(&self) -> bool {
        self.peek_keyword("SELECT") || self.peek_keyword("WITH") || self.peek_keyword("FROM")
    }

    /// Parse a query at the current position.
    pub fn parse_query(&mut self) -> Result<Query> {
        self.enter()?;
        let result = self.parse_query_inner();
        self.leave();
        result
    }

    fn parse_query_inner(&mut self) -> Result<Query> {
        let with = if self.peek_keyword("WITH") && !self.peek_nth_punct(1, Punct::LParen) {
            Some(self.parse_with()?)
        } else {
            None
        };
        let body = self.parse_set_expr()?;
        let order_by = if self.parse_keywords(&["ORDER", "BY"]) {
            self.parse_order_by_list()?
        } else {
            Vec::new()
        };
        let limit = if self.parse_keyword("LIMIT") {
            Some(self.parse_limit_body()?)
        } else {
            None
        };
        let mut pipes = Vec::new();
        while self.consume_punct(Punct::Pipe) {
            pipes.push(self.parse_pipe_operator()?);
        }
        Ok(Query {
            with,
            body,
            order_by,
            limit,
            pipes,
        })
    }

    fn parse_limit_body(&mut self) -> Result<Limit> {
        let count = self.parse_expr()?;
        let offset = if self.parse_keyword("OFFSET") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Limit { count, offset })
    }

    fn parse_with(&mut self) -> Result<With> {
        self.expect_keyword("WITH")?;
        let recursive = self.parse_keyword("RECURSIVE");
        let mut ctes = Vec::new();
        loop {
            let name = self.parse_identifier()?;
            self.expect_keyword("AS")?;
            self.expect_punct(Punct::LParen)?;
            let query = self.parse_query()?;
            self.expect_punct(Punct::RParen)?;
            ctes.push(Cte {
                name,
                query: Box::new(query),
            });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        Ok(With { recursive, ctes })
    }

    fn parse_set_expr(&mut self) -> Result<SetExpr> {
        let mut left = self.parse_set_operand()?;
        while let Some((op, quantifier, mode, corresponding)) = self.parse_set_operator()? {
            let right = self.parse_set_operand()?;
            left = SetExpr::SetOperation {
                op,
                quantifier,
                mode,
                corresponding,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    /// A set operator with its quantifier and column matching, if one starts here.
    #[allow(clippy::type_complexity)]
    fn parse_set_operator(
        &mut self,
    ) -> Result<
        Option<(
            SetOperator,
            SetQuantifier,
            Option<SetOpMode>,
            Option<Corresponding>,
        )>,
    > {
        let is_op = |p: &Self, n: usize| {
            p.peek_nth_keyword(n, "UNION")
                || p.peek_nth_keyword(n, "INTERSECT")
                || p.peek_nth_keyword(n, "EXCEPT")
        };
        let mode = if (self.peek_keyword("FULL") || self.peek_keyword("LEFT"))
            && (is_op(self, 1) || (self.peek_nth_keyword(1, "OUTER") && is_op(self, 2)))
        {
            let mode = if self.parse_keyword("FULL") {
                SetOpMode::Full
            } else {
                self.parse_keyword("LEFT");
                SetOpMode::Left
            };
            self.parse_keyword("OUTER");
            Some(mode)
        } else if self.peek_keyword("INNER") && is_op(self, 1) {
            self.parse_keyword("INNER");
            Some(SetOpMode::Inner)
        } else {
            None
        };
        let op = if self.parse_keyword("UNION") {
            SetOperator::Union
        } else if self.parse_keyword("INTERSECT") {
            SetOperator::Intersect
        } else if self.parse_keyword("EXCEPT") {
            SetOperator::Except
        } else {
            return Ok(None);
        };
        let quantifier = if self.parse_keyword("ALL") {
            SetQuantifier::All
        } else if self.parse_keyword("DISTINCT") {
            SetQuantifier::Distinct
        } else {
            SetQuantifier::None
        };
        let corresponding = self.parse_corresponding()?;
        Ok(Some((op, quantifier, mode, corresponding)))
    }

    fn parse_corresponding(&mut self) -> Result<Option<Corresponding>> {
        if self.parse_keywords(&["BY", "NAME"]) {
            let on = if self.parse_keyword("ON") {
                self.parse_parenthesized_identifiers()?
            } else {
                Vec::new()
            };
            return Ok(Some(Corresponding::ByName(on)));
        }
        let strict = self.parse_keyword("STRICT");
        if self.parse_keyword("CORRESPONDING") {
            let by = if self.parse_keyword("BY") {
                self.parse_parenthesized_identifiers()?
            } else {
                Vec::new()
            };
            return Ok(Some(Corresponding::Corresponding { strict, by }));
        }
        if strict {
            return Err(self.error("expected CORRESPONDING"));
        }
        Ok(None)
    }

    fn parse_set_operand(&mut self) -> Result<SetExpr> {
        if self.peek_keyword("SELECT") {
            return Ok(SetExpr::Select(Box::new(self.parse_select()?)));
        }
        if self.peek_keyword("FROM") {
            self.parse_keyword("FROM");
            return Ok(SetExpr::From(self.parse_from_list()?));
        }
        if self.consume_punct(Punct::LParen) {
            let query = self.parse_query()?;
            self.expect_punct(Punct::RParen)?;
            return Ok(SetExpr::Query(Box::new(query)));
        }
        Err(self.error("expected SELECT, FROM or '('"))
    }

    fn parse_select(&mut self) -> Result<Select> {
        let select_start = self.pos;
        self.expect_keyword("SELECT")?;
        let distinct = if self.parse_keyword("DISTINCT") {
            true
        } else {
            self.parse_keyword("ALL");
            false
        };
        let select_as = self.parse_select_as();
        let projection = self.parse_select_items()?;
        // taken now: a subquery further on would overwrite the pending list
        let item_records = self
            .recorder
            .as_deref_mut()
            .map(|r| std::mem::take(&mut r.pending_items));
        let mut select = Select::new(projection);
        select.distinct = distinct;
        select.select_as = select_as;
        if self.parse_keyword("FROM") {
            select.from = self.parse_from_list()?;
        }
        if self.parse_keyword("WHERE") {
            select.where_clause = Some(self.parse_expr()?);
        }
        if self.parse_keywords(&["GROUP", "BY"]) {
            select.group_by = Some(self.parse_group_by()?);
        }
        if self.parse_keyword("HAVING") {
            select.having = Some(self.parse_expr()?);
        }
        if self.parse_keyword("QUALIFY") {
            select.qualify = Some(self.parse_expr()?);
        }
        if self.parse_keyword("WINDOW") {
            loop {
                let name = self.parse_identifier()?;
                self.expect_keyword("AS")?;
                let spec = if self.peek_punct(Punct::LParen) {
                    self.parse_window_spec()?
                } else {
                    WindowSpec {
                        base: Some(self.parse_identifier()?),
                        ..WindowSpec::default()
                    }
                };
                select.window.push(NamedWindow { name, spec });
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
        }
        if let (Some(items), Some(recorder)) = (item_records, self.recorder.as_deref_mut()) {
            let span = Span::new(
                self.tokens[select_start].span.start,
                self.tokens[self.pos - 1].span.end,
            );
            recorder.push_select(span, items);
        }
        Ok(select)
    }

    fn parse_select_as(&mut self) -> Option<SelectAs> {
        if self.parse_keywords(&["AS", "STRUCT"]) {
            Some(SelectAs::Struct)
        } else if self.parse_keywords(&["AS", "VALUE"]) {
            Some(SelectAs::Value)
        } else {
            None
        }
    }

    /// Whether the current token ends a list of select items (so a trailing comma before it is allowed).
    fn at_select_list_end(&self) -> bool {
        match self.peek() {
            None => true,
            Some(t)
                if t.is_punct(Punct::RParen)
                    || t.is_punct(Punct::Semicolon)
                    || t.is_punct(Punct::Pipe) =>
            {
                true
            }
            Some(t) => [
                "FROM",
                "WHERE",
                "GROUP",
                "HAVING",
                "QUALIFY",
                "WINDOW",
                "ORDER",
                "LIMIT",
                "UNION",
                "INTERSECT",
                "EXCEPT",
            ]
            .iter()
            .any(|k| t.is_keyword(k)),
        }
    }

    fn parse_select_items(&mut self) -> Result<Vec<SelectItem>> {
        let mut items = Vec::new();
        let mut recorded = self.recorder.is_some().then(Vec::new);
        loop {
            let start = self.pos;
            let item = self.parse_select_item()?;
            if let Some(recorded) = recorded.as_mut() {
                recorded.push(self.item_record(start, &item));
            }
            items.push(item);
            if !self.consume_punct(Punct::Comma) || self.at_select_list_end() {
                break; // the end of the list, or a trailing comma
            }
        }
        if let (Some(recorded), Some(recorder)) = (recorded, self.recorder.as_deref_mut()) {
            recorder.pending_items = recorded;
        }
        Ok(items)
    }

    fn parse_select_item(&mut self) -> Result<SelectItem> {
        if self.consume_punct(Punct::Star) {
            return Ok(SelectItem::Wildcard(self.parse_wildcard_options()?));
        }
        let expr = self.parse_expr()?;
        if self.peek_punct(Punct::Dot) && self.peek_nth_punct(1, Punct::Star) {
            self.pos += 2;
            return Ok(SelectItem::QualifiedWildcard {
                qualifier: expr,
                options: self.parse_wildcard_options()?,
            });
        }
        let alias = self.parse_optional_alias(false)?;
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_wildcard_options(&mut self) -> Result<WildcardOptions> {
        let mut options = WildcardOptions::default();
        if self.peek_keyword("EXCEPT") && self.peek_nth_punct(1, Punct::LParen) {
            self.parse_keyword("EXCEPT");
            options.except = self.parse_parenthesized_identifiers()?;
        }
        if self.peek_keyword("REPLACE") && self.peek_nth_punct(1, Punct::LParen) {
            self.parse_keyword("REPLACE");
            self.expect_punct(Punct::LParen)?;
            loop {
                let expr = self.parse_expr()?;
                self.expect_keyword("AS")?;
                let alias = self.parse_identifier()?;
                options.replace.push(ExprWithAlias {
                    expr,
                    alias: Some(alias),
                });
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RParen)?;
        }
        Ok(options)
    }

    fn parse_group_by(&mut self) -> Result<GroupBy> {
        if self.parse_keyword("ALL") {
            return Ok(GroupBy::All);
        }
        let mut items = vec![self.parse_group_by_item()?];
        while self.consume_punct(Punct::Comma) {
            items.push(self.parse_group_by_item()?);
        }
        Ok(GroupBy::Items(items))
    }

    fn parse_group_by_item(&mut self) -> Result<GroupByItem> {
        if self.peek_keyword("ROLLUP") || self.peek_keyword("CUBE") {
            let rollup = self.parse_keyword("ROLLUP");
            if !rollup {
                self.parse_keyword("CUBE");
            }
            self.expect_punct(Punct::LParen)?;
            let mut exprs = vec![self.parse_expr()?];
            while self.consume_punct(Punct::Comma) {
                exprs.push(self.parse_expr()?);
            }
            self.expect_punct(Punct::RParen)?;
            return Ok(if rollup {
                GroupByItem::Rollup(exprs)
            } else {
                GroupByItem::Cube(exprs)
            });
        }
        if self.parse_keywords(&["GROUPING", "SETS"]) {
            self.expect_punct(Punct::LParen)?;
            let mut sets = vec![self.parse_group_by_item()?];
            while self.consume_punct(Punct::Comma) {
                sets.push(self.parse_group_by_item()?);
            }
            self.expect_punct(Punct::RParen)?;
            return Ok(GroupByItem::GroupingSets(sets));
        }
        if self.peek_punct(Punct::LParen) && self.peek_nth_punct(1, Punct::RParen) {
            self.pos += 2;
            return Ok(GroupByItem::Empty);
        }
        Ok(GroupByItem::Expr(self.parse_expr()?))
    }

    fn parse_order_by_list(&mut self) -> Result<Vec<OrderByExpr>> {
        let mut items = vec![self.parse_order_by_expr()?];
        while self.consume_punct(Punct::Comma) {
            items.push(self.parse_order_by_expr()?);
        }
        Ok(items)
    }

    fn parse_order_by_expr(&mut self) -> Result<OrderByExpr> {
        let expr = self.parse_expr()?;
        let collate = if self.parse_keyword("COLLATE") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let (asc, nulls_first) = self.parse_order_spec();
        Ok(OrderByExpr {
            expr,
            collate,
            asc,
            nulls_first,
        })
    }

    fn parse_order_spec(&mut self) -> (Option<bool>, Option<bool>) {
        let asc = if self.parse_keyword("ASC") {
            Some(true)
        } else if self.parse_keyword("DESC") {
            Some(false)
        } else {
            None
        };
        let nulls_first = if self.parse_keywords(&["NULLS", "FIRST"]) {
            Some(true)
        } else if self.parse_keywords(&["NULLS", "LAST"]) {
            Some(false)
        } else {
            None
        };
        (asc, nulls_first)
    }

    // ------------------------------------------------------------------ FROM

    fn parse_from_list(&mut self) -> Result<Vec<TableWithJoins>> {
        let mut items = vec![self.parse_table_with_joins()?];
        while self.consume_punct(Punct::Comma) {
            items.push(self.parse_table_with_joins()?);
        }
        Ok(items)
    }

    fn parse_table_with_joins(&mut self) -> Result<TableWithJoins> {
        let mut relation = self.parse_table_factor()?;
        let mut joins = Vec::new();
        loop {
            if self.extended
                && self.peek_keyword("LEFT")
                && (self.peek_nth_keyword(1, "SEMI") || self.peek_nth_keyword(1, "ANTI"))
                && self.peek_nth_keyword(2, "JOIN")
            {
                if !joins.is_empty() {
                    return Err(
                        self.error("LEFT SEMI/ANTI JOIN after other joins is not supported")
                    );
                }
                self.pos += 1;
                let anti = self.peek_keyword("ANTI");
                self.pos += 2;
                let right = self.parse_table_factor()?;
                self.expect_keyword("ON")?;
                let on = self.parse_expr()?;
                relation = self.semi_join_factor(relation, right, on, anti)?;
                continue;
            }
            match self.parse_join()? {
                Some(join) => joins.push(join),
                None => break,
            }
        }
        Ok(TableWithJoins { relation, joins })
    }

    /// `left LEFT SEMI|ANTI JOIN right ON on` as `(SELECT * FROM left WHERE [NOT] EXISTS (SELECT 1
    /// FROM right WHERE on)) AS <left's name>`.
    fn semi_join_factor(
        &self,
        left: TableFactor,
        right: TableFactor,
        mut on: Expr,
        anti: bool,
    ) -> Result<TableFactor> {
        fn relation_name(factor: &TableFactor) -> Option<&Ident> {
            match factor {
                TableFactor::Table { alias: Some(a), .. }
                | TableFactor::Derived { alias: Some(a), .. } => Some(a),
                TableFactor::Table {
                    name, alias: None, ..
                } => name.0.last(),
                _ => None,
            }
        }
        fn relation_columns(factor: &TableFactor) -> Option<Vec<String>> {
            let TableFactor::Derived { subquery, .. } = factor else {
                return None;
            };
            match &subquery.body {
                SetExpr::Select(select) if select.select_as.is_none() => subquery.output_names(),
                _ => None,
            }
        }
        let (Some(left_name), Some(right_name)) = (relation_name(&left), relation_name(&right))
        else {
            return Err(self.error("a semi or anti join needs named relations"));
        };
        if left_name.value.eq_ignore_ascii_case(&right_name.value) {
            return Err(self.error("a semi or anti join needs distinct relation names"));
        }
        let name = left_name.clone();
        struct JoinScope<'a> {
            names: [&'a Ident; 2],
            columns: [Option<Vec<String>>; 2],
            valid: bool,
        }
        impl JoinScope<'_> {
            fn owner(&self, column: &str) -> Option<&Ident> {
                let [Some(left), Some(right)] = &self.columns else {
                    return None;
                };
                let count = |names: &[String]| {
                    names
                        .iter()
                        .filter(|name| name.eq_ignore_ascii_case(column))
                        .count()
                };
                match (count(left), count(right)) {
                    (1, 0) => Some(self.names[0]),
                    (0, 1) => Some(self.names[1]),
                    _ => None,
                }
            }
        }
        impl Visitor for JoinScope<'_> {
            fn visit_expr(&mut self, expr: &Expr) {
                if let Some(parts) = expr.column_parts() {
                    self.valid &= match parts.as_slice() {
                        [column] => self.owner(column).is_some(),
                        [qualifier, _] => self
                            .names
                            .iter()
                            .any(|name| name.value.eq_ignore_ascii_case(qualifier)),
                        _ => false,
                    };
                }
            }

            fn visit_query(&mut self, _query: &Query) {
                self.valid = false;
            }
        }
        // Moving ON into EXISTS creates an inner scope. Resolve unqualified names only when
        // both projections establish exactly one owner, then qualify them before moving ON.
        let mut scope = JoinScope {
            names: [left_name, right_name],
            columns: [relation_columns(&left), relation_columns(&right)],
            valid: true,
        };
        walk_expr(&on, &mut scope);
        if !scope.valid {
            return Err(self.error(
                "a semi or anti join ON needs unambiguous columns from either side and no subqueries",
            ));
        }
        walk_expr_mut(&mut on, false, &mut |expr| {
            if let Expr::Identifier(column) = expr {
                if let Some(owner) = scope.owner(&column.value) {
                    *expr = Expr::CompoundIdentifier(vec![owner.clone(), column.clone()]);
                }
            }
        });
        let mut inner = Select::new(vec![SelectItem::expr(Expr::Literal(Literal::int(1)), None)]);
        inner.from = vec![TableWithJoins {
            relation: right,
            joins: Vec::new(),
        }];
        inner.where_clause = Some(on);
        let exists = Expr::Exists(Box::new(Query::from_select(inner)));
        let mut outer = Select::new(vec![SelectItem::Wildcard(WildcardOptions::default())]);
        outer.from = vec![TableWithJoins {
            relation: left,
            joins: Vec::new(),
        }];
        outer.where_clause = Some(if anti {
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: Box::new(exists),
            }
        } else {
            exists
        });
        Ok(TableFactor::Derived {
            subquery: Box::new(Query::from_select(outer)),
            alias: Some(name),
            sample: None,
        })
    }

    /// `(VALUES (a, b), (c, d)) [AS t [(x, y)]]` as a union of selects.
    fn parse_values_factor(&mut self) -> Result<TableFactor> {
        self.expect_punct(Punct::LParen)?;
        self.expect_keyword("VALUES")?;
        let mut rows: Vec<Vec<Expr>> = Vec::new();
        loop {
            self.expect_punct(Punct::LParen)?;
            let mut row = vec![self.parse_expr()?];
            while self.consume_punct(Punct::Comma) {
                row.push(self.parse_expr()?);
            }
            self.expect_punct(Punct::RParen)?;
            if rows.first().is_some_and(|first| first.len() != row.len()) {
                return Err(self.error("VALUES rows have different widths"));
            }
            rows.push(row);
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RParen)?;
        let alias = self.parse_optional_alias(true)?;
        let width = rows[0].len();
        let names: Vec<Ident> = if alias.is_some() && self.peek_punct(Punct::LParen) {
            self.parse_parenthesized_identifiers()?
        } else {
            (0..width)
                .map(|i| Ident::new(format!("EXPR${i}")))
                .collect()
        };
        if names.len() != width {
            return Err(self.error("the VALUES column list does not match its rows"));
        }
        let mut body: Option<SetExpr> = None;
        for (i, row) in rows.into_iter().enumerate() {
            let projection = row
                .into_iter()
                .enumerate()
                .map(|(c, e)| SelectItem::Expr {
                    expr: e,
                    alias: (i == 0).then(|| names[c].clone()),
                })
                .collect();
            let select = SetExpr::Select(Box::new(Select::new(projection)));
            body = Some(match body {
                None => select,
                Some(left) => SetExpr::SetOperation {
                    op: SetOperator::Union,
                    quantifier: SetQuantifier::All,
                    mode: None,
                    corresponding: None,
                    left: Box::new(left),
                    right: Box::new(select),
                },
            });
        }
        Ok(TableFactor::Derived {
            subquery: Box::new(Query::from_body(body.expect("a row"))),
            alias,
            sample: None,
        })
    }

    /// A join operator and its right side, if one starts here.
    fn parse_join(&mut self) -> Result<Option<Join>> {
        let start = self.pos;
        let natural = self.parse_keyword("NATURAL");
        let kind = if self.parse_keyword("CROSS") {
            Some(JoinKind::Cross)
        } else if self.parse_keyword("INNER") {
            Some(JoinKind::Inner)
        } else if self.parse_keyword("LEFT") {
            self.parse_keyword("OUTER");
            Some(JoinKind::Left)
        } else if self.parse_keyword("RIGHT") {
            self.parse_keyword("OUTER");
            Some(JoinKind::Right)
        } else if self.parse_keyword("FULL") {
            self.parse_keyword("OUTER");
            Some(JoinKind::Full)
        } else {
            None
        };
        if !self.peek_keyword("JOIN") {
            // `LEFT UNION ALL ...` (a set operation mode) or nothing at all
            for role in &mut self.roles[start..self.pos] {
                *role = TokenRole::Other;
            }
            self.pos = start;
            return Ok(None);
        }
        self.parse_keyword("JOIN");
        let kind = kind.unwrap_or(JoinKind::Inner);
        let relation = self.parse_table_factor()?;
        let constraint = self.parse_join_constraint()?;
        Ok(Some(Join {
            kind,
            natural,
            relation,
            constraint,
        }))
    }

    fn parse_join_constraint(&mut self) -> Result<JoinConstraint> {
        if self.parse_keyword("ON") {
            Ok(JoinConstraint::On(self.parse_expr()?))
        } else if self.parse_keyword("USING") {
            Ok(JoinConstraint::Using(
                self.parse_parenthesized_identifiers()?,
            ))
        } else {
            Ok(JoinConstraint::None)
        }
    }

    /// One FROM item: a table, subquery, `UNNEST`, table function or parenthesized join, with
    /// any `PIVOT`, `UNPIVOT` and `TABLESAMPLE` after it.
    pub fn parse_table_factor(&mut self) -> Result<TableFactor> {
        self.enter()?;
        let result = self.parse_table_factor_inner();
        self.leave();
        result
    }

    fn parse_table_factor_inner(&mut self) -> Result<TableFactor> {
        if self.extended && self.peek_punct(Punct::LParen) && self.peek_nth_keyword(1, "VALUES") {
            return self.parse_values_factor();
        }
        let mut factor = if self.peek_punct(Punct::LParen) {
            let as_query = if self.paren_starts_query() {
                self.attempt(|p| {
                    p.expect_punct(Punct::LParen)?;
                    let q = p.parse_query()?;
                    p.expect_punct(Punct::RParen)?;
                    Ok(q)
                })
            } else {
                None
            };
            match as_query {
                Some(query) => {
                    let alias = self.parse_optional_alias(true)?;
                    TableFactor::Derived {
                        subquery: Box::new(query),
                        alias,
                        sample: None,
                    }
                }
                None => {
                    self.expect_punct(Punct::LParen)?;
                    let table = self.parse_table_with_joins()?;
                    self.expect_punct(Punct::RParen)?;
                    let alias = self.parse_optional_alias(true)?;
                    TableFactor::NestedJoin {
                        table: Box::new(table),
                        alias,
                    }
                }
            }
        } else if self.peek_keyword("UNNEST") && self.peek_nth_punct(1, Punct::LParen) {
            self.parse_keyword("UNNEST");
            self.expect_punct(Punct::LParen)?;
            let array = self.parse_expr()?;
            self.expect_punct(Punct::RParen)?;
            let alias = self.parse_optional_alias(true)?;
            let with_offset = if self.parse_keywords(&["WITH", "OFFSET"]) {
                Some(self.parse_optional_alias(true)?)
            } else {
                None
            };
            TableFactor::Unnest {
                array: Box::new(array),
                alias,
                with_offset,
            }
        } else {
            let name = self.parse_object_name(true)?;
            if self.peek_punct(Punct::LParen) {
                let function = self.parse_function_call(name, self.pos.saturating_sub(1))?;
                let alias = self.parse_optional_alias(true)?;
                TableFactor::TableFunction { function, alias }
            } else {
                let mut system_time = self.parse_system_time()?;
                let alias = self.parse_optional_alias(true)?;
                if system_time.is_none() {
                    system_time = self.parse_system_time()?;
                }
                TableFactor::Table {
                    name,
                    alias,
                    system_time,
                    sample: None,
                }
            }
        };
        loop {
            if self.peek_keyword("PIVOT") && self.peek_nth_punct(1, Punct::LParen) {
                self.parse_keyword("PIVOT");
                let (aggregates, value_column, values) = self.parse_pivot_body()?;
                let alias = self.parse_optional_alias(true)?;
                factor = TableFactor::Pivot {
                    table: Box::new(factor),
                    aggregates,
                    value_column: Box::new(value_column),
                    values,
                    alias,
                };
            } else if self.peek_keyword("UNPIVOT")
                && (self.peek_nth_punct(1, Punct::LParen)
                    || self.peek_nth_keyword(1, "INCLUDE")
                    || self.peek_nth_keyword(1, "EXCLUDE"))
            {
                self.parse_keyword("UNPIVOT");
                let (include_nulls, value_columns, name_column, columns) =
                    self.parse_unpivot_body()?;
                let alias = self.parse_optional_alias(true)?;
                factor = TableFactor::Unpivot {
                    table: Box::new(factor),
                    include_nulls,
                    value_columns,
                    name_column,
                    columns,
                    alias,
                };
            } else if self.peek_keyword("MATCH_RECOGNIZE") && self.peek_nth_punct(1, Punct::LParen)
            {
                self.parse_keyword("MATCH_RECOGNIZE");
                let spec = self.parse_match_recognize_body()?;
                let alias = self.parse_optional_alias(true)?;
                factor = TableFactor::MatchRecognize {
                    table: Box::new(factor),
                    spec: Box::new(spec),
                    alias,
                };
            } else if self.peek_keyword("ALIGN") && self.peek_nth_punct(1, Punct::LParen) {
                self.parse_keyword("ALIGN");
                let spec = self.parse_align_body()?;
                let alias = self.parse_optional_alias(true)?;
                factor = TableFactor::Align {
                    table: Box::new(factor),
                    spec: Box::new(spec),
                    alias,
                };
            } else {
                break;
            }
        }
        if self.peek_keyword("TABLESAMPLE") {
            let parsed = self.parse_tablesample()?;
            match &mut factor {
                TableFactor::Table { sample, .. } | TableFactor::Derived { sample, .. } => {
                    *sample = Some(parsed)
                }
                _ => return Err(self.error("TABLESAMPLE applies to a table or subquery")),
            }
        }
        Ok(factor)
    }

    fn parse_tablesample(&mut self) -> Result<TableSample> {
        self.expect_keyword("TABLESAMPLE")?;
        let method = self.parse_identifier()?;
        self.set_role(self.pos - 1, TokenRole::Keyword);
        self.expect_punct(Punct::LParen)?;
        let size = self.parse_expr()?;
        let unit = if self.parse_keyword("PERCENT") {
            SampleUnit::Percent
        } else {
            self.expect_keyword("ROWS")?;
            SampleUnit::Rows
        };
        self.expect_punct(Punct::RParen)?;
        Ok(TableSample { method, size, unit })
    }

    fn parse_expr_with_alias_list(&mut self) -> Result<Vec<ExprWithAlias>> {
        let mut out = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let alias = self.parse_optional_alias(false)?;
            out.push(ExprWithAlias { expr, alias });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        Ok(out)
    }

    #[allow(clippy::type_complexity)]
    fn parse_pivot_body(&mut self) -> Result<(Vec<ExprWithAlias>, Expr, Vec<ExprWithAlias>)> {
        self.expect_punct(Punct::LParen)?;
        let aggregates = self.parse_expr_with_alias_list()?;
        self.expect_keyword("FOR")?;
        let column_start = self.tokens[self.pos].span.start;
        let before_column = self.recorder.as_deref().map(Recorder::mark);
        let value_column = self.parse_subexpr(COMPARISON_PRECEDENCE)?;
        let after_column = self.recorder.as_deref().map(Recorder::mark);
        self.expect_keyword("IN")?;
        self.expect_punct(Punct::LParen)?;
        let values = self.parse_expr_with_alias_list()?;
        // The tree visits the `FOR` column after the `IN` values, though the source has it before
        // them: sort its records as if they sat at the end of the values (the `)` that closes them).
        if let (Some(recorder), Some(from), Some(to)) =
            (self.recorder.as_deref_mut(), before_column, after_column)
        {
            let anchor = self.tokens[self.pos].span.start;
            recorder.visit_later(from.0..to.0, column_start, anchor);
        }
        self.expect_punct(Punct::RParen)?;
        self.expect_punct(Punct::RParen)?;
        Ok((aggregates, value_column, values))
    }

    #[allow(clippy::type_complexity)]
    fn parse_unpivot_body(
        &mut self,
    ) -> Result<(Option<bool>, Vec<Ident>, Ident, Vec<UnpivotColumns>)> {
        let include_nulls = if self.parse_keywords(&["INCLUDE", "NULLS"]) {
            Some(true)
        } else if self.parse_keywords(&["EXCLUDE", "NULLS"]) {
            Some(false)
        } else {
            None
        };
        self.expect_punct(Punct::LParen)?;
        let value_columns = if self.peek_punct(Punct::LParen) {
            self.parse_parenthesized_identifiers()?
        } else {
            vec![self.parse_identifier()?]
        };
        self.expect_keyword("FOR")?;
        let name_column = self.parse_identifier()?;
        self.expect_keyword("IN")?;
        self.expect_punct(Punct::LParen)?;
        let mut columns = Vec::new();
        loop {
            let cols = if self.peek_punct(Punct::LParen) {
                self.parse_parenthesized_identifiers()?
            } else {
                vec![self.parse_identifier()?]
            };
            let alias = if self.parse_keyword("AS") {
                // the tree never visits these keys, so a record of them would only be a
                // stray that a later expression of the same text could be paired with
                let recorded = self.recorder.as_deref().map(Recorder::mark);
                let key = self.parse_prefix()?;
                if let (Some(recorder), Some(mark)) = (self.recorder.as_deref_mut(), recorded) {
                    recorder.rewind(mark);
                }
                Some(key)
            } else {
                None
            };
            columns.push(UnpivotColumns {
                columns: cols,
                alias,
            });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RParen)?;
        self.expect_punct(Punct::RParen)?;
        Ok((include_nulls, value_columns, name_column, columns))
    }

    // ------------------------------------------------------------------ MATCH_RECOGNIZE and ALIGN

    /// An alias that must be written with `AS` (inside clauses whose next word could pass for one).
    fn parse_as_alias(&mut self) -> Result<Option<Ident>> {
        if self.parse_keyword("AS") {
            Ok(Some(self.parse_identifier()?))
        } else {
            Ok(None)
        }
    }

    /// `( [PARTITION BY ...] ORDER BY ... MEASURES ... [AFTER MATCH SKIP ...] PATTERN (...) [DEFINE ...]
    /// [OPTIONS (...)] )`, the parentheses included.
    fn parse_match_recognize_body(&mut self) -> Result<MatchRecognize> {
        self.expect_punct(Punct::LParen)?;
        let mut partition_by = Vec::new();
        if self.parse_keywords(&["PARTITION", "BY"]) {
            loop {
                partition_by.push(self.parse_expr()?);
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_keywords(&["ORDER", "BY"])?;
        let order_by = self.parse_order_by_list()?;
        self.expect_keyword("MEASURES")?;
        let mut measures = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            self.expect_keyword("AS")?;
            measures.push((expr, self.parse_identifier()?));
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        let after_match = if self.parse_keywords(&["AFTER", "MATCH", "SKIP"]) {
            if self.parse_keywords(&["PAST", "LAST", "ROW"]) {
                Some(AfterMatchSkip::PastLastRow)
            } else {
                self.expect_keywords(&["TO", "NEXT", "ROW"])?;
                Some(AfterMatchSkip::ToNextRow)
            }
        } else {
            None
        };
        self.expect_keyword("PATTERN")?;
        self.expect_punct(Punct::LParen)?;
        let pattern = if self.peek_punct(Punct::RParen) {
            RowPattern::Empty
        } else {
            self.parse_row_pattern()?
        };
        self.expect_punct(Punct::RParen)?;
        let mut define = Vec::new();
        if self.parse_keyword("DEFINE") {
            loop {
                let symbol = self.parse_identifier()?;
                self.expect_keyword("AS")?;
                define.push((symbol, self.parse_expr()?));
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
        }
        let options = if self.parse_keyword("OPTIONS") {
            self.parse_options_body()?
        } else {
            Vec::new()
        };
        self.expect_punct(Punct::RParen)?;
        Ok(MatchRecognize {
            partition_by,
            order_by,
            measures,
            after_match,
            pattern,
            define,
            options,
        })
    }

    /// `a | b c+`: alternation of concatenations of quantified primaries.
    fn parse_row_pattern(&mut self) -> Result<RowPattern> {
        let mut branches = vec![self.parse_row_pattern_concat()?];
        while self.consume_punct(Punct::Bar) {
            branches.push(self.parse_row_pattern_concat()?);
        }
        Ok(if branches.len() == 1 {
            branches.pop().unwrap()
        } else {
            RowPattern::Alternation(branches)
        })
    }

    fn parse_row_pattern_concat(&mut self) -> Result<RowPattern> {
        let mut items = Vec::new();
        while !(self.at_end() || self.peek_punct(Punct::Bar) || self.peek_punct(Punct::RParen)) {
            let mut item = if self.consume_punct(Punct::LParen) {
                let inner = if self.peek_punct(Punct::RParen) {
                    RowPattern::Empty
                } else {
                    self.parse_row_pattern()?
                };
                self.expect_punct(Punct::RParen)?;
                RowPattern::Group(Box::new(inner))
            } else if self.consume_punct(Punct::Caret) {
                RowPattern::Start
            } else {
                RowPattern::Symbol(self.parse_identifier()?)
            };
            while let Some(quantifier) = self.parse_pattern_quantifier()? {
                let reluctant = self.consume_punct(Punct::Question);
                item = RowPattern::Quantified {
                    pattern: Box::new(item),
                    quantifier,
                    reluctant,
                };
            }
            items.push(item);
        }
        if items.is_empty() {
            return Err(self.error("expected a row pattern"));
        }
        Ok(if items.len() == 1 {
            items.pop().unwrap()
        } else {
            RowPattern::Concat(items)
        })
    }

    fn parse_pattern_bound(&mut self) -> Result<Option<u64>> {
        match self.peek().map(|t| t.kind.clone()) {
            Some(TokenKind::Integer) => {
                let text = self.peek().unwrap().text.clone();
                let value = text
                    .parse::<u64>()
                    .map_err(|_| self.error("expected a whole number in a pattern quantifier"))?;
                self.pos += 1;
                Ok(Some(value))
            }
            _ => Ok(None),
        }
    }

    fn parse_pattern_quantifier(&mut self) -> Result<Option<PatternQuantifier>> {
        if self.consume_punct(Punct::Star) {
            return Ok(Some(PatternQuantifier::ZeroOrMore));
        }
        if self.consume_punct(Punct::Plus) {
            return Ok(Some(PatternQuantifier::OneOrMore));
        }
        if self.consume_punct(Punct::Question) {
            return Ok(Some(PatternQuantifier::ZeroOrOne));
        }
        if !self.consume_punct(Punct::LBrace) {
            return Ok(None);
        }
        let min = self.parse_pattern_bound()?;
        let quantifier = if self.consume_punct(Punct::Comma) {
            let max = self.parse_pattern_bound()?;
            if let (Some(lo), Some(hi)) = (min, max) {
                if lo > hi {
                    return Err(self.error("a pattern quantifier's minimum is above its maximum"));
                }
            }
            PatternQuantifier::Range { min, max }
        } else {
            match min {
                Some(n) => PatternQuantifier::Exactly(n),
                None => return Err(self.error("expected a number in a pattern quantifier")),
            }
        };
        self.expect_punct(Punct::RBrace)?;
        Ok(Some(quantifier))
    }

    /// The source text of the tokens from `start` up to (not including) the current one.
    fn source_between(&self, start: usize) -> String {
        if start >= self.pos {
            return String::new();
        }
        let from = self.tokens[start].span.start;
        let to = self.tokens[self.pos - 1].span.end;
        self.src[from..to].to_string()
    }

    /// Skip a balanced token run up to a top-level word of `stops` or the closing parenthesis.
    fn skip_until_clause(&mut self, stops: &[&str]) -> Result<()> {
        let mut depth = 0usize;
        while let Some(token) = self.peek() {
            if token.is_punct(Punct::LParen) {
                depth += 1;
            } else if token.is_punct(Punct::RParen) {
                if depth == 0 {
                    return Ok(());
                }
                depth -= 1;
            } else if depth == 0 && stops.iter().any(|s| token.is_keyword(s)) {
                return Ok(());
            }
            self.pos += 1;
        }
        Err(self.error("unclosed parenthesis"))
    }

    /// `( [TIMESTAMP column [AS name]] PERIOD interval [ORIGIN ...] [OUTPUT ...] [PARTITION BY ...]
    /// [METRICS ...] )`, the parentheses included.
    fn parse_align_body(&mut self) -> Result<Align> {
        self.expect_punct(Punct::LParen)?;
        let (timestamp, timestamp_alias) = if self.peek_keyword("TIMESTAMP")
            && self.peek_nth(1).is_some_and(Self::is_identifier_token)
            && !self.peek_nth_keyword(1, "PERIOD")
        {
            self.parse_keyword("TIMESTAMP");
            let column = self.parse_identifier()?;
            (Some(column), self.parse_as_alias()?)
        } else {
            (None, None)
        };
        self.expect_keyword("PERIOD")?;
        let period = self.parse_expr()?;
        let origin = if self.parse_keyword("ORIGIN") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let output = if self.parse_keyword("OUTPUT") {
            let start = self.pos;
            self.skip_until_clause(&["PARTITION", "METRICS"])?;
            if start == self.pos {
                return Err(self.error("expected the OUTPUT of ALIGN"));
            }
            Some(self.source_between(start))
        } else {
            None
        };
        let mut partition_by = Vec::new();
        if self.parse_keywords(&["PARTITION", "BY"]) {
            loop {
                let expr = self.parse_expr()?;
                let alias = self.parse_as_alias()?;
                partition_by.push(ExprWithAlias { expr, alias });
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
        }
        let mut metrics = Vec::new();
        if self.parse_keyword("METRICS") {
            loop {
                let expr = self.parse_expr()?;
                let within = if self.parse_keyword("WITHIN") {
                    if !matches!(expr, Expr::Function(_)) {
                        return Err(self.error("WITHIN follows an aggregate call"));
                    }
                    self.expect_punct(Punct::LParen)?;
                    let start = self.pos;
                    self.skip_until_clause(&[])?;
                    let text = self.source_between(start);
                    self.expect_punct(Punct::RParen)?;
                    Some(text)
                } else {
                    None
                };
                let alias = self.parse_as_alias()?;
                metrics.push(AlignMetric {
                    expr,
                    within,
                    alias,
                });
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
        }
        self.expect_punct(Punct::RParen)?;
        Ok(Align {
            timestamp,
            timestamp_alias,
            period,
            origin,
            output,
            partition_by,
            metrics,
        })
    }

    // ------------------------------------------------------------------ pipe syntax

    fn parse_pipe_expr_items(&mut self) -> Result<Vec<PipeExprItem>> {
        let mut out = Vec::new();
        loop {
            let expr = self.parse_expr()?;
            let alias = self.parse_optional_alias(false)?;
            let (asc, nulls_first) = self.parse_order_spec();
            out.push(PipeExprItem {
                expr,
                alias,
                asc,
                nulls_first,
            });
            if !self.consume_punct(Punct::Comma) || self.peek_keyword("GROUP") || self.at_pipe_end()
            {
                break;
            }
        }
        Ok(out)
    }

    fn at_pipe_end(&self) -> bool {
        self.at_end()
            || self.peek_punct(Punct::Pipe)
            || self.peek_punct(Punct::RParen)
            || self.peek_punct(Punct::Semicolon)
    }

    fn parse_pipe_operator(&mut self) -> Result<PipeOperator> {
        if self.parse_keyword("WHERE") {
            return Ok(PipeOperator::Where(self.parse_expr()?));
        }
        if self.parse_keyword("SELECT") {
            let distinct = if self.parse_keyword("DISTINCT") {
                true
            } else {
                self.parse_keyword("ALL");
                false
            };
            let select_as = self.parse_select_as();
            return Ok(PipeOperator::Select {
                distinct,
                select_as,
                items: self.parse_select_items()?,
            });
        }
        if self.parse_keyword("EXTEND") {
            return Ok(PipeOperator::Extend(self.parse_select_items()?));
        }
        if self.parse_keyword("WINDOW") {
            return Ok(PipeOperator::Window(self.parse_select_items()?));
        }
        if self.parse_keyword("SET") {
            return Ok(PipeOperator::Set(self.parse_assignments()?));
        }
        if self.parse_keyword("DROP") {
            let mut cols = vec![self.parse_identifier()?];
            while self.consume_punct(Punct::Comma) {
                if self.at_pipe_end() {
                    break;
                }
                cols.push(self.parse_identifier()?);
            }
            return Ok(PipeOperator::Drop(cols));
        }
        if self.parse_keyword("RENAME") {
            let mut pairs = Vec::new();
            loop {
                let from = self.parse_identifier()?;
                self.parse_keyword("AS");
                let to = self.parse_identifier()?;
                pairs.push((from, to));
                if !self.consume_punct(Punct::Comma) || self.at_pipe_end() {
                    break;
                }
            }
            return Ok(PipeOperator::Rename(pairs));
        }
        if self.parse_keyword("AS") {
            return Ok(PipeOperator::As(self.parse_identifier()?));
        }
        if self.parse_keyword("AGGREGATE") {
            let items = if self.peek_keyword("GROUP") || self.at_pipe_end() {
                Vec::new()
            } else {
                self.parse_pipe_expr_items()?
            };
            let mut group_by = Vec::new();
            let mut group_and_order = false;
            if self.parse_keywords(&["GROUP", "AND", "ORDER", "BY"]) {
                group_and_order = true;
                group_by = self.parse_pipe_expr_items()?;
            } else if self.parse_keywords(&["GROUP", "BY"]) {
                group_by = self.parse_pipe_expr_items()?;
            }
            return Ok(PipeOperator::Aggregate {
                items,
                group_by,
                group_and_order,
            });
        }
        if self.parse_keywords(&["ORDER", "BY"]) {
            return Ok(PipeOperator::OrderBy(self.parse_order_by_list()?));
        }
        if self.parse_keyword("LIMIT") {
            return Ok(PipeOperator::Limit(self.parse_limit_body()?));
        }
        if self.parse_keyword("DISTINCT") {
            return Ok(PipeOperator::Distinct);
        }
        if self.peek_keyword("TABLESAMPLE") {
            return Ok(PipeOperator::TableSample(self.parse_tablesample()?));
        }
        if self.parse_keyword("CALL") {
            let name = self.parse_object_name(true)?;
            let function = self.parse_function_call(name, self.pos.saturating_sub(1))?;
            let alias = self.parse_optional_alias(true)?;
            return Ok(PipeOperator::Call { function, alias });
        }
        if self.parse_keyword("PIVOT") {
            let (aggregates, value_column, values) = self.parse_pivot_body()?;
            let alias = self.parse_optional_alias(true)?;
            return Ok(PipeOperator::Pivot {
                aggregates,
                value_column: Box::new(value_column),
                values,
                alias,
            });
        }
        if self.parse_keyword("UNPIVOT") {
            let (include_nulls, value_columns, name_column, columns) = self.parse_unpivot_body()?;
            let alias = self.parse_optional_alias(true)?;
            return Ok(PipeOperator::Unpivot {
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            });
        }
        if self.peek_keyword("MATCH_RECOGNIZE") && self.peek_nth_punct(1, Punct::LParen) {
            self.parse_keyword("MATCH_RECOGNIZE");
            let spec = Box::new(self.parse_match_recognize_body()?);
            let alias = self.parse_optional_alias(true)?;
            return Ok(PipeOperator::MatchRecognize { spec, alias });
        }
        if self.peek_keyword("ALIGN") && self.peek_nth_punct(1, Punct::LParen) {
            self.parse_keyword("ALIGN");
            let spec = Box::new(self.parse_align_body()?);
            let alias = self.parse_optional_alias(true)?;
            return Ok(PipeOperator::Align { spec, alias });
        }
        if self.parse_keyword("ASSERT") {
            let condition = self.parse_expr()?;
            let mut payload = Vec::new();
            while self.consume_punct(Punct::Comma) {
                payload.push(self.parse_expr()?);
            }
            return Ok(PipeOperator::Assert { condition, payload });
        }
        if let Some((op, quantifier, mode, corresponding)) = self.parse_set_operator()? {
            let mut queries = Vec::new();
            loop {
                self.expect_punct(Punct::LParen)?;
                queries.push(self.parse_query()?);
                self.expect_punct(Punct::RParen)?;
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
            return Ok(PipeOperator::SetOperation {
                op,
                quantifier,
                mode,
                corresponding,
                queries,
            });
        }
        if let Some(join) = self.parse_join()? {
            return Ok(PipeOperator::Join(join));
        }
        Err(self.error("expected a pipe operator"))
    }

    // ------------------------------------------------------------------ expressions

    /// Parse a full expression.
    pub fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_subexpr(0)
    }

    fn parse_subexpr(&mut self, min_precedence: u8) -> Result<Expr> {
        self.enter()?;
        let result = (|| {
            let start = self.pos;
            let mut left = self.parse_prefix()?;
            loop {
                let precedence = self.infix_precedence();
                if precedence == 0 || precedence <= min_precedence {
                    break;
                }
                let hint = self.recorder.as_deref().and_then(Recorder::last_hint);
                left = self.parse_infix(left, precedence)?;
                self.note_built(start, &left, hint);
            }
            Ok(left)
        })();
        self.leave();
        result
    }

    fn infix_precedence(&self) -> u8 {
        let Some(token) = self.peek() else {
            return 0;
        };
        match &token.kind {
            TokenKind::Word => match token.upper().as_str() {
                "OR" => 1,
                "AND" => 2,
                "NOT" => {
                    if ["IN", "LIKE", "BETWEEN"]
                        .iter()
                        .any(|k| self.peek_nth_keyword(1, k))
                    {
                        COMPARISON_PRECEDENCE
                    } else {
                        0
                    }
                }
                "IS" | "IN" | "LIKE" | "BETWEEN" => COMPARISON_PRECEDENCE,
                _ => 0,
            },
            TokenKind::Punct(p) => match p {
                Punct::Eq
                | Punct::NotEq
                | Punct::LtGt
                | Punct::Lt
                | Punct::LtEq
                | Punct::Gt
                | Punct::GtEq => COMPARISON_PRECEDENCE,
                Punct::Bar => 5,
                Punct::Caret => 6,
                Punct::Ampersand => 7,
                Punct::ShiftLeft | Punct::ShiftRight => 8,
                Punct::Plus | Punct::Minus => 9,
                Punct::Star | Punct::Slash | Punct::Concat => 10,
                _ => 0,
            },
            _ => 0,
        }
    }

    fn parse_infix(&mut self, left: Expr, precedence: u8) -> Result<Expr> {
        let token = self
            .peek()
            .cloned()
            .ok_or_else(|| self.error("expected an operator"))?;
        if let TokenKind::Punct(p) = token.kind {
            let op = match p {
                Punct::Eq => BinaryOperator::Eq,
                Punct::NotEq | Punct::LtGt => BinaryOperator::NotEq,
                Punct::Lt => BinaryOperator::Lt,
                Punct::LtEq => BinaryOperator::LtEq,
                Punct::Gt => BinaryOperator::Gt,
                Punct::GtEq => BinaryOperator::GtEq,
                Punct::Bar => BinaryOperator::BitOr,
                Punct::Caret => BinaryOperator::BitXor,
                Punct::Ampersand => BinaryOperator::BitAnd,
                Punct::ShiftLeft => BinaryOperator::ShiftLeft,
                Punct::ShiftRight => BinaryOperator::ShiftRight,
                Punct::Plus => BinaryOperator::Plus,
                Punct::Minus => BinaryOperator::Minus,
                Punct::Star => BinaryOperator::Multiply,
                Punct::Slash => BinaryOperator::Divide,
                Punct::Concat => BinaryOperator::Concat,
                _ => return Err(self.error("expected an operator")),
            };
            self.pos += 1;
            let right = self.parse_subexpr(precedence)?;
            return Ok(Expr::binary(left, op, right));
        }
        let upper = token.upper();
        match upper.as_str() {
            "OR" | "AND" => {
                self.parse_keyword(&upper);
                let op = if upper == "OR" {
                    BinaryOperator::Or
                } else {
                    BinaryOperator::And
                };
                let right = self.parse_subexpr(precedence)?;
                Ok(Expr::binary(left, op, right))
            }
            "IS" => {
                self.parse_keyword("IS");
                let negated = self.parse_keyword("NOT");
                if self.parse_keyword("NULL") {
                    self.set_role(self.pos - 1, TokenRole::Literal);
                    return Ok(Expr::IsNull {
                        expr: Box::new(left),
                        negated,
                    });
                }
                if self.parse_keyword("TRUE")
                    || self.parse_keyword("FALSE")
                    || self.parse_keyword("UNKNOWN")
                {
                    let word = self.tokens[self.pos - 1].upper();
                    self.set_role(self.pos - 1, TokenRole::Literal);
                    let value = match word.as_str() {
                        "TRUE" => Some(true),
                        "FALSE" => Some(false),
                        _ => None,
                    };
                    return Ok(Expr::IsBool {
                        expr: Box::new(left),
                        value,
                        negated,
                    });
                }
                if self.parse_keywords(&["DISTINCT", "FROM"]) {
                    let right = self.parse_subexpr(COMPARISON_PRECEDENCE)?;
                    return Ok(Expr::IsDistinctFrom {
                        left: Box::new(left),
                        right: Box::new(right),
                        negated,
                    });
                }
                Err(self.error("expected NULL, TRUE, FALSE, UNKNOWN or DISTINCT FROM after IS"))
            }
            _ => {
                let negated = self.parse_keyword("NOT");
                if self.parse_keyword("IN") {
                    return self.parse_in(left, negated);
                }
                if self.parse_keyword("LIKE") {
                    return self.parse_like(left, negated);
                }
                if self.parse_keyword("BETWEEN") {
                    let low = self.parse_subexpr(COMPARISON_PRECEDENCE)?;
                    self.expect_keyword("AND")?;
                    let high = self.parse_subexpr(COMPARISON_PRECEDENCE)?;
                    return Ok(Expr::Between {
                        expr: Box::new(left),
                        negated,
                        low: Box::new(low),
                        high: Box::new(high),
                    });
                }
                Err(self.error("expected an operator"))
            }
        }
    }

    fn parse_in(&mut self, left: Expr, negated: bool) -> Result<Expr> {
        if self.parse_keyword("UNNEST") {
            self.expect_punct(Punct::LParen)?;
            let array = self.parse_expr()?;
            self.expect_punct(Punct::RParen)?;
            return Ok(Expr::InUnnest {
                expr: Box::new(left),
                array: Box::new(array),
                negated,
            });
        }
        if let Some(query) = self.attempt_parenthesized_query() {
            return Ok(Expr::InSubquery {
                expr: Box::new(left),
                subquery: Box::new(query),
                negated,
            });
        }
        self.expect_punct(Punct::LParen)?;
        let mut list = vec![self.parse_expr()?];
        while self.consume_punct(Punct::Comma) {
            list.push(self.parse_expr()?);
        }
        self.expect_punct(Punct::RParen)?;
        Ok(Expr::InList {
            expr: Box::new(left),
            list,
            negated,
        })
    }

    /// `( query )` when the parenthesis opens a query; nothing consumed otherwise.
    fn attempt_parenthesized_query(&mut self) -> Option<Query> {
        if !self.paren_starts_query() {
            return None;
        }
        self.attempt(|p| {
            p.expect_punct(Punct::LParen)?;
            let query = p.parse_query()?;
            p.expect_punct(Punct::RParen)?;
            Ok(query)
        })
    }

    fn parse_like(&mut self, left: Expr, negated: bool) -> Result<Expr> {
        let quantifier = if self.parse_keyword("ANY") {
            Some(LikeQuantifier::Any)
        } else if self.parse_keyword("SOME") {
            Some(LikeQuantifier::Some)
        } else if self.parse_keyword("ALL") {
            Some(LikeQuantifier::All)
        } else {
            None
        };
        let Some(quantifier) = quantifier else {
            let pattern = self.parse_subexpr(COMPARISON_PRECEDENCE)?;
            return Ok(Expr::Like {
                expr: Box::new(left),
                negated,
                pattern: Box::new(pattern),
            });
        };
        let patterns = if self.parse_keyword("UNNEST") {
            self.expect_punct(Punct::LParen)?;
            let array = self.parse_expr()?;
            self.expect_punct(Punct::RParen)?;
            LikePatterns::Unnest(Box::new(array))
        } else if let Some(query) = self.attempt_parenthesized_query() {
            LikePatterns::Subquery(Box::new(query))
        } else {
            self.expect_punct(Punct::LParen)?;
            let mut list = vec![self.parse_expr()?];
            while self.consume_punct(Punct::Comma) {
                list.push(self.parse_expr()?);
            }
            self.expect_punct(Punct::RParen)?;
            LikePatterns::List(list)
        };
        Ok(Expr::LikeQuantified {
            expr: Box::new(left),
            negated,
            quantifier,
            patterns,
        })
    }

    /// A primary expression with its postfix field accesses and subscripts.
    fn parse_prefix(&mut self) -> Result<Expr> {
        let start = self.pos;
        let mut expr = self.parse_primary()?;
        self.note_expr(start, &expr);
        loop {
            if self.peek_punct(Punct::LBracket) {
                self.pos += 1;
                let (kind, index) = self.parse_subscript()?;
                self.expect_punct(Punct::RBracket)?;
                expr = Expr::Subscript {
                    expr: Box::new(expr),
                    kind,
                    index: Box::new(index),
                };
                self.note_expr(start, &expr);
            } else if self.peek_punct(Punct::Dot)
                && self.peek_nth(1).is_some_and(|t| {
                    matches!(
                        t.kind,
                        TokenKind::Word | TokenKind::QuotedIdentifier(_) | TokenKind::Integer
                    )
                })
            {
                self.pos += 1;
                let field = self.parse_path_part()?;
                expr = match expr {
                    Expr::Identifier(first) => {
                        self.unnote_last_expr();
                        Expr::CompoundIdentifier(vec![first, field])
                    }
                    Expr::CompoundIdentifier(mut parts) => {
                        self.unnote_last_expr();
                        parts.push(field);
                        Expr::CompoundIdentifier(parts)
                    }
                    other => Expr::FieldAccess {
                        expr: Box::new(other),
                        field,
                    },
                };
                self.note_expr(start, &expr);
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_subscript(&mut self) -> Result<(SubscriptKind, Expr)> {
        let kinds = [
            ("OFFSET", SubscriptKind::Offset),
            ("ORDINAL", SubscriptKind::Ordinal),
            ("SAFE_OFFSET", SubscriptKind::SafeOffset),
            ("SAFE_ORDINAL", SubscriptKind::SafeOrdinal),
        ];
        for (word, kind) in kinds {
            if self.peek_keyword(word) && self.peek_nth_punct(1, Punct::LParen) {
                self.parse_keyword(word);
                self.expect_punct(Punct::LParen)?;
                let index = self.parse_expr()?;
                self.expect_punct(Punct::RParen)?;
                return Ok((kind, index));
            }
        }
        Ok((SubscriptKind::Plain, self.parse_expr()?))
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        let Some(token) = self.peek().cloned() else {
            return Err(self.error("expected an expression"));
        };
        match &token.kind {
            TokenKind::Integer => {
                self.pos += 1;
                Ok(Expr::Literal(Literal::Int(token.text)))
            }
            TokenKind::Float => {
                self.pos += 1;
                Ok(Expr::Literal(Literal::Float(token.text)))
            }
            TokenKind::String { value, raw, quote } => {
                self.pos += 1;
                Ok(Expr::Literal(Literal::String(StringLiteral {
                    value: value.clone(),
                    raw: *raw,
                    quote: *quote,
                })))
            }
            TokenKind::Bytes { value, raw, quote } => {
                self.pos += 1;
                Ok(Expr::Literal(Literal::Bytes(BytesLiteral {
                    value: value.clone(),
                    raw: *raw,
                    quote: *quote,
                })))
            }
            TokenKind::Parameter(name) => {
                self.pos += 1;
                Ok(Expr::Parameter(Parameter::Named(name.clone())))
            }
            TokenKind::SystemVariable(name) => {
                self.pos += 1;
                Ok(Expr::Parameter(Parameter::System(name.clone())))
            }
            TokenKind::Punct(Punct::Question) => {
                self.pos += 1;
                Ok(Expr::Parameter(Parameter::Positional))
            }
            TokenKind::Punct(p @ (Punct::Minus | Punct::Plus | Punct::Tilde)) => {
                self.pos += 1;
                let op = match p {
                    Punct::Minus => UnaryOperator::Minus,
                    Punct::Plus => UnaryOperator::Plus,
                    _ => UnaryOperator::BitNot,
                };
                let expr = self.parse_subexpr(UNARY_PRECEDENCE)?;
                Ok(Expr::UnaryOp {
                    op,
                    expr: Box::new(expr),
                })
            }
            TokenKind::Punct(Punct::LParen) => self.parse_parenthesized(),
            TokenKind::Punct(Punct::LBracket) => {
                self.pos += 1;
                let elements = self.parse_array_elements()?;
                Ok(Expr::Array {
                    elements,
                    element_type: None,
                    keyword: false,
                })
            }
            TokenKind::QuotedIdentifier(_) => self.parse_identifier_chain(),
            TokenKind::Word => self.parse_word_expr(&token),
            _ => Err(self.error("expected an expression")),
        }
    }

    fn parse_parenthesized(&mut self) -> Result<Expr> {
        if let Some(query) = self.attempt_parenthesized_query() {
            return Ok(Expr::Subquery(Box::new(query)));
        }
        self.expect_punct(Punct::LParen)?;
        let first = self.parse_expr()?;
        if self.consume_punct(Punct::Comma) {
            let mut items = vec![first];
            loop {
                items.push(self.parse_expr()?);
                if !self.consume_punct(Punct::Comma) {
                    break;
                }
            }
            self.expect_punct(Punct::RParen)?;
            return Ok(Expr::Tuple(items));
        }
        self.expect_punct(Punct::RParen)?;
        Ok(Expr::Nested(Box::new(first)))
    }

    fn parse_array_elements(&mut self) -> Result<Vec<Expr>> {
        let mut elements = Vec::new();
        while !self.peek_punct(Punct::RBracket) {
            elements.push(self.parse_expr()?);
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RBracket)?;
        Ok(elements)
    }

    fn parse_identifier_chain(&mut self) -> Result<Expr> {
        let start = self.pos;
        let first = self.parse_identifier()?;
        let mut parts = vec![first];
        while self.peek_punct(Punct::Dot)
            && self.peek_nth(1).is_some_and(|t| {
                matches!(
                    t.kind,
                    TokenKind::Word | TokenKind::QuotedIdentifier(_) | TokenKind::Integer
                )
            })
        {
            self.pos += 1;
            parts.push(self.parse_path_part()?);
        }
        if self.peek_punct(Punct::LParen) {
            let function = self.parse_function_call(ObjectName(parts), self.pos - 1)?;
            return Ok(Expr::Function(Box::new(function)));
        }
        if parts.len() == 1 {
            let name = parts[0].value.to_ascii_uppercase();
            if !parts[0].quoted && NO_PAREN_FUNCTIONS.contains(&name.as_str()) {
                self.set_role(start, TokenRole::Function);
                let mut function = Function::new(&parts[0].value, Vec::new());
                function.no_parens = true;
                return Ok(Expr::Function(Box::new(function)));
            }
            return Ok(Expr::Identifier(parts.remove(0)));
        }
        Ok(Expr::CompoundIdentifier(parts))
    }

    fn parse_word_expr(&mut self, token: &Token) -> Result<Expr> {
        let upper = token.upper();
        let next_is_string = matches!(
            self.peek_nth(1).map(|t| &t.kind),
            Some(TokenKind::String { .. })
        );
        let next_paren = self.peek_nth_punct(1, Punct::LParen);
        match upper.as_str() {
            "NOT" => {
                self.parse_keyword("NOT");
                let expr = self.parse_subexpr(NOT_PRECEDENCE)?;
                return Ok(Expr::UnaryOp {
                    op: UnaryOperator::Not,
                    expr: Box::new(expr),
                });
            }
            "NULL" => {
                self.set_role(self.pos, TokenRole::Literal);
                self.pos += 1;
                return Ok(Expr::null());
            }
            "TRUE" | "FALSE" => {
                self.set_role(self.pos, TokenRole::Literal);
                self.pos += 1;
                return Ok(Expr::Literal(Literal::Bool(upper == "TRUE")));
            }
            "DEFAULT" => {
                self.parse_keyword("DEFAULT");
                return Ok(Expr::Default);
            }
            "CASE" => return self.parse_case_expr(),
            "CAST" | "SAFE_CAST" if next_paren => return self.parse_cast(upper == "SAFE_CAST"),
            "EXTRACT" if next_paren => return self.parse_extract(),
            "EXISTS" if next_paren => {
                self.parse_keyword("EXISTS");
                self.expect_punct(Punct::LParen)?;
                let query = self.parse_query()?;
                self.expect_punct(Punct::RParen)?;
                return Ok(Expr::Exists(Box::new(query)));
            }
            "ARRAY" => return self.parse_array_expr(),
            "STRUCT" => return self.parse_struct_expr(),
            "INTERVAL" => return self.parse_interval(),
            "WITH" if next_paren => return self.parse_scalar_with(),
            "RANGE" if self.peek_nth_punct(1, Punct::Lt) => {
                self.parse_keyword("RANGE");
                self.set_role(self.pos - 1, TokenRole::Type);
                self.expect_punct(Punct::Lt)?;
                let element = self.parse_data_type()?;
                self.expect_gt()?;
                let value = self.expect_string()?;
                return Ok(Expr::Literal(Literal::Range {
                    element: Box::new(element),
                    value,
                }));
            }
            "DATE" | "DATETIME" | "TIME" | "TIMESTAMP" | "NUMERIC" | "BIGNUMERIC" | "DECIMAL"
            | "BIGDECIMAL" | "JSON"
                if next_is_string =>
            {
                self.set_role(self.pos, TokenRole::Keyword);
                self.pos += 1;
                let value = self.expect_string()?;
                let literal = match upper.as_str() {
                    "DATE" => Literal::Date(value),
                    "DATETIME" => Literal::Datetime(value),
                    "TIME" => Literal::Time(value),
                    "TIMESTAMP" => Literal::Timestamp(value),
                    "NUMERIC" | "DECIMAL" => Literal::Numeric(value),
                    "BIGNUMERIC" | "BIGDECIMAL" => Literal::BigNumeric(value),
                    _ => Literal::Json(value),
                };
                return Ok(Expr::Literal(literal));
            }
            _ => {}
        }
        if is_reserved_keyword(&upper) {
            if next_paren && RESERVED_FUNCTIONS.contains(&upper.as_str()) {
                self.pos += 1;
                let name = ObjectName(vec![Ident::new(token.text.clone())]);
                let function = self.parse_function_call(name, self.pos - 1)?;
                return Ok(Expr::Function(Box::new(function)));
            }
            return Err(self.error("expected an expression"));
        }
        self.parse_identifier_chain()
    }

    fn expect_string(&mut self) -> Result<String> {
        match self.peek().map(|t| t.kind.clone()) {
            Some(TokenKind::String { value, .. }) => {
                self.pos += 1;
                Ok(value)
            }
            _ => Err(self.error("expected a string literal")),
        }
    }

    fn parse_case_expr(&mut self) -> Result<Expr> {
        self.expect_keyword("CASE")?;
        let operand = if self.peek_keyword("WHEN") {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };
        let mut branches = Vec::new();
        while self.parse_keyword("WHEN") {
            let condition = self.parse_expr()?;
            self.expect_keyword("THEN")?;
            let result = self.parse_expr()?;
            branches.push(CaseWhen { condition, result });
        }
        if branches.is_empty() {
            return Err(self.error("expected WHEN"));
        }
        let else_result = if self.parse_keyword("ELSE") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_keyword("END")?;
        Ok(Expr::Case {
            operand,
            branches,
            else_result,
        })
    }

    fn parse_cast(&mut self, safe: bool) -> Result<Expr> {
        self.set_role(self.pos, TokenRole::Function);
        self.pos += 1;
        self.expect_punct(Punct::LParen)?;
        let expr = self.parse_expr()?;
        self.expect_keyword("AS")?;
        let data_type = self.parse_data_type()?;
        let format = if self.parse_keyword("FORMAT") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        let time_zone = if self.parse_keywords(&["AT", "TIME", "ZONE"]) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_punct(Punct::RParen)?;
        Ok(Expr::Cast {
            expr: Box::new(expr),
            data_type,
            safe,
            format,
            time_zone,
        })
    }

    fn parse_extract(&mut self) -> Result<Expr> {
        self.set_role(self.pos, TokenRole::Function);
        self.pos += 1;
        self.expect_punct(Punct::LParen)?;
        let part_start = self.pos;
        let part = self.parse_expr()?;
        if part_start + 1 == self.pos {
            self.set_role(part_start, TokenRole::Keyword);
        }
        self.expect_keyword("FROM")?;
        let expr = self.parse_expr()?;
        let time_zone = if self.parse_keywords(&["AT", "TIME", "ZONE"]) {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_punct(Punct::RParen)?;
        Ok(Expr::Extract {
            part: Box::new(part),
            expr: Box::new(expr),
            time_zone,
        })
    }

    fn parse_array_expr(&mut self) -> Result<Expr> {
        self.set_role(self.pos, TokenRole::Keyword);
        self.pos += 1;
        if self.peek_punct(Punct::LParen) {
            self.set_role(self.pos - 1, TokenRole::Function);
            self.pos += 1;
            let query = self.parse_query()?;
            self.expect_punct(Punct::RParen)?;
            return Ok(Expr::ArraySubquery(Box::new(query)));
        }
        let element_type = if self.consume_punct(Punct::Lt) {
            self.set_role(self.pos - 2, TokenRole::Type);
            let ty = self.parse_data_type()?;
            self.expect_gt()?;
            Some(Box::new(ty))
        } else {
            None
        };
        self.expect_punct(Punct::LBracket)?;
        let elements = self.parse_array_elements()?;
        Ok(Expr::Array {
            elements,
            element_type,
            keyword: true,
        })
    }

    fn parse_struct_expr(&mut self) -> Result<Expr> {
        self.set_role(self.pos, TokenRole::Keyword);
        self.pos += 1;
        let typed = if self.consume_punct(Punct::Lt) {
            self.set_role(self.pos - 2, TokenRole::Type);
            Some(self.parse_struct_fields()?)
        } else {
            None
        };
        self.expect_punct(Punct::LParen)?;
        let mut fields = Vec::new();
        while !self.peek_punct(Punct::RParen) {
            let expr = self.parse_expr()?;
            let alias = if self.parse_keyword("AS") {
                Some(self.parse_identifier()?)
            } else {
                None
            };
            fields.push(StructExprField { expr, alias });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_punct(Punct::RParen)?;
        Ok(Expr::Struct { fields, typed })
    }

    fn parse_interval(&mut self) -> Result<Expr> {
        self.expect_keyword("INTERVAL")?;
        let value = self.parse_subexpr(UNARY_PRECEDENCE)?;
        let leading = self.parse_date_part()?;
        let trailing = if self.parse_keyword("TO") {
            Some(self.parse_date_part()?)
        } else {
            None
        };
        Ok(Expr::Literal(Literal::Interval(IntervalLiteral {
            value: Box::new(value),
            leading,
            trailing,
        })))
    }

    fn parse_date_part(&mut self) -> Result<String> {
        match self.peek() {
            Some(t) if t.is_word() => {
                let part = t.upper();
                self.set_role(self.pos, TokenRole::Keyword);
                self.pos += 1;
                Ok(part)
            }
            _ => Err(self.error("expected a date part")),
        }
    }

    fn parse_scalar_with(&mut self) -> Result<Expr> {
        self.parse_keyword("WITH");
        self.expect_punct(Punct::LParen)?;
        let mut bindings = Vec::new();
        loop {
            if self.peek_identifier() && self.peek_nth_keyword(1, "AS") {
                let name = self.parse_identifier()?;
                self.expect_keyword("AS")?;
                let value = self.parse_expr()?;
                bindings.push((name, value));
                self.expect_punct(Punct::Comma)?;
            } else {
                let body = self.parse_expr()?;
                self.expect_punct(Punct::RParen)?;
                return Ok(Expr::ScalarWith {
                    bindings,
                    body: Box::new(body),
                });
            }
        }
    }

    /// The call after its name; `name_token` is the index of the name's last token.
    fn parse_function_call(&mut self, name: ObjectName, name_token: usize) -> Result<Function> {
        self.set_role(name_token, TokenRole::Function);
        self.expect_punct(Punct::LParen)?;
        let mut function = Function {
            name,
            args: Vec::new(),
            distinct: false,
            null_treatment: None,
            having: None,
            order_by: Vec::new(),
            limit: None,
            over: None,
            no_parens: false,
        };
        function.distinct = self.parse_keyword("DISTINCT");
        while !self.peek_punct(Punct::RParen) && !self.peek_function_modifier() {
            function.args.push(self.parse_function_arg()?);
            // `SUBSTRING(x FROM a [FOR b])`
            if self.extended
                && function.args.len() == 1
                && function.name.0.len() == 1
                && (function.name.0[0].value.eq_ignore_ascii_case("SUBSTRING")
                    || function.name.0[0].value.eq_ignore_ascii_case("SUBSTR"))
                && self.parse_keyword("FROM")
            {
                function.args.push(self.parse_function_arg()?);
                if self.parse_keyword("FOR") {
                    function.args.push(self.parse_function_arg()?);
                }
                break;
            }
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        if self.parse_keywords(&["IGNORE", "NULLS"]) {
            function.null_treatment = Some(NullTreatment::IgnoreNulls);
        } else if self.parse_keywords(&["RESPECT", "NULLS"]) {
            function.null_treatment = Some(NullTreatment::RespectNulls);
        }
        if self.parse_keyword("HAVING") {
            let max = if self.parse_keyword("MAX") {
                true
            } else {
                self.expect_keyword("MIN")?;
                false
            };
            function.having = Some(HavingBound {
                max,
                expr: Box::new(self.parse_expr()?),
            });
        }
        if self.parse_keywords(&["ORDER", "BY"]) {
            function.order_by = self.parse_order_by_list()?;
        }
        if self.parse_keyword("LIMIT") {
            function.limit = Some(Box::new(self.parse_expr()?));
        }
        self.expect_punct(Punct::RParen)?;
        if self.parse_keyword("OVER") {
            function.over = Some(if self.peek_punct(Punct::LParen) {
                WindowType::Spec(self.parse_window_spec()?)
            } else {
                WindowType::Named(self.parse_identifier()?)
            });
        }
        Ok(function)
    }

    fn peek_function_modifier(&self) -> bool {
        (self.peek_keyword("IGNORE") || self.peek_keyword("RESPECT"))
            && self.peek_nth_keyword(1, "NULLS")
            || self.peek_keyword("HAVING")
            || (self.peek_keyword("ORDER") && self.peek_nth_keyword(1, "BY"))
            || self.peek_keyword("LIMIT")
    }

    fn parse_function_arg(&mut self) -> Result<FunctionArg> {
        let start = self.pos;
        let arg = self.parse_function_arg_unrecorded()?;
        // lambdas and named arguments are built here, not by `parse_expr`, so they are recorded here
        if let FunctionArg::Expr(expr @ (Expr::Lambda { .. } | Expr::NamedArg { .. })) = &arg {
            self.note_expr(start, expr);
        }
        Ok(arg)
    }

    fn parse_function_arg_unrecorded(&mut self) -> Result<FunctionArg> {
        if self.peek_punct(Punct::Star)
            && (self.peek_nth_punct(1, Punct::RParen) || self.peek_nth_punct(1, Punct::Comma))
        {
            self.pos += 1;
            return Ok(FunctionArg::Wildcard);
        }
        if (self.peek_keyword("TABLE") || self.peek_keyword("MODEL"))
            && self.peek_nth(1).is_some_and(|t| {
                Self::is_identifier_token(t) || matches!(t.kind, TokenKind::QuotedIdentifier(_))
            })
            && !self.peek_nth_punct(1, Punct::LParen)
        {
            let table = self.parse_keyword("TABLE");
            if !table {
                self.parse_keyword("MODEL");
            }
            let name = self.parse_object_name(true)?;
            return Ok(if table {
                FunctionArg::Table(name)
            } else {
                FunctionArg::Model(name)
            });
        }
        // `x -> body`
        if self.peek_identifier() && self.peek_nth_punct(1, Punct::Arrow) {
            let param = self.parse_identifier()?;
            self.pos += 1;
            let body = self.parse_expr()?;
            return Ok(FunctionArg::Expr(Expr::Lambda {
                params: vec![param],
                body: Box::new(body),
            }));
        }
        // `(a, b) -> body`
        if self.peek_punct(Punct::LParen) {
            if let Some(lambda) = self.attempt(|p| {
                let params = p.parse_parenthesized_identifiers()?;
                p.expect_punct(Punct::Arrow)?;
                let body = p.parse_expr()?;
                Ok(Expr::Lambda {
                    params,
                    body: Box::new(body),
                })
            }) {
                return Ok(FunctionArg::Expr(lambda));
            }
        }
        // `name => value`
        if self.peek_identifier() && self.peek_nth_punct(1, Punct::FatArrow) {
            let name = self.parse_identifier()?;
            self.pos += 1;
            let value = self.parse_expr()?;
            return Ok(FunctionArg::Expr(Expr::NamedArg {
                name,
                value: Box::new(value),
            }));
        }
        Ok(FunctionArg::Expr(self.parse_expr()?))
    }

    fn parse_window_spec(&mut self) -> Result<WindowSpec> {
        self.expect_punct(Punct::LParen)?;
        let mut spec = WindowSpec::default();
        if self.peek_identifier()
            && !self.peek_keyword("PARTITION")
            && !self.peek_keyword("ORDER")
            && !self.peek_keyword("ROWS")
            && !self.peek_keyword("RANGE")
        {
            spec.base = Some(self.parse_identifier()?);
        }
        if self.parse_keywords(&["PARTITION", "BY"]) {
            spec.partition_by.push(self.parse_expr()?);
            while self.consume_punct(Punct::Comma) {
                spec.partition_by.push(self.parse_expr()?);
            }
        }
        if self.parse_keywords(&["ORDER", "BY"]) {
            spec.order_by = self.parse_order_by_list()?;
        }
        if self.peek_keyword("ROWS") || self.peek_keyword("RANGE") {
            let units = if self.parse_keyword("ROWS") {
                FrameUnits::Rows
            } else {
                self.parse_keyword("RANGE");
                FrameUnits::Range
            };
            let (start, end) = if self.parse_keyword("BETWEEN") {
                let start = self.parse_frame_bound()?;
                self.expect_keyword("AND")?;
                let end = self.parse_frame_bound()?;
                (start, Some(end))
            } else {
                (self.parse_frame_bound()?, None)
            };
            spec.frame = Some(WindowFrame { units, start, end });
        }
        self.expect_punct(Punct::RParen)?;
        Ok(spec)
    }

    fn parse_frame_bound(&mut self) -> Result<FrameBound> {
        if self.parse_keywords(&["UNBOUNDED", "PRECEDING"]) {
            return Ok(FrameBound::UnboundedPreceding);
        }
        if self.parse_keywords(&["UNBOUNDED", "FOLLOWING"]) {
            return Ok(FrameBound::UnboundedFollowing);
        }
        if self.parse_keywords(&["CURRENT", "ROW"]) {
            return Ok(FrameBound::CurrentRow);
        }
        let expr = self.parse_subexpr(COMPARISON_PRECEDENCE)?;
        if self.parse_keyword("PRECEDING") {
            Ok(FrameBound::Preceding(Box::new(expr)))
        } else {
            self.expect_keyword("FOLLOWING")?;
            Ok(FrameBound::Following(Box::new(expr)))
        }
    }

    // ------------------------------------------------------------------ data types

    /// Parse a data type at the current position.
    pub fn parse_data_type(&mut self) -> Result<DataType> {
        self.enter()?;
        let result = self.parse_data_type_inner();
        self.leave();
        result
    }

    fn parse_data_type_inner(&mut self) -> Result<DataType> {
        let Some(token) = self.peek().cloned() else {
            return Err(self.error("expected a data type"));
        };
        let name = match &token.kind {
            TokenKind::Word => token.upper(),
            TokenKind::QuotedIdentifier(v) => {
                self.pos += 1;
                return Ok(DataType::Other(v.clone()));
            }
            _ => return Err(self.error("expected a data type")),
        };
        self.set_role(self.pos, TokenRole::Type);
        self.pos += 1;
        match name.as_str() {
            "ARRAY" => {
                self.expect_punct(Punct::Lt)?;
                let inner = self.parse_data_type()?;
                self.expect_gt()?;
                Ok(DataType::Array(Box::new(inner)))
            }
            "RANGE" => {
                self.expect_punct(Punct::Lt)?;
                let inner = self.parse_data_type()?;
                self.expect_gt()?;
                Ok(DataType::Range(Box::new(inner)))
            }
            "STRUCT" => {
                self.expect_punct(Punct::Lt)?;
                Ok(DataType::Struct(self.parse_struct_fields()?))
            }
            _ => {
                let base =
                    DataType::from_name(&name).unwrap_or_else(|| DataType::Other(name.clone()));
                match base {
                    DataType::Numeric(_) | DataType::BigNumeric(_)
                        if self.peek_punct(Punct::LParen) =>
                    {
                        self.pos += 1;
                        let precision = self.parse_u64()? as u32;
                        let scale = if self.consume_punct(Punct::Comma) {
                            Some(self.parse_u64()? as u32)
                        } else {
                            None
                        };
                        self.expect_punct(Punct::RParen)?;
                        Ok(if matches!(base, DataType::Numeric(_)) {
                            DataType::Numeric(Some((precision, scale)))
                        } else {
                            DataType::BigNumeric(Some((precision, scale)))
                        })
                    }
                    DataType::String(_) | DataType::Bytes(_) if self.peek_punct(Punct::LParen) => {
                        self.pos += 1;
                        let length = self.parse_u64()?;
                        self.expect_punct(Punct::RParen)?;
                        Ok(if matches!(base, DataType::String(_)) {
                            DataType::String(Some(length))
                        } else {
                            DataType::Bytes(Some(length))
                        })
                    }
                    other => Ok(other),
                }
            }
        }
    }

    fn parse_u64(&mut self) -> Result<u64> {
        match self.peek() {
            Some(t) if t.kind == TokenKind::Integer => {
                let value = t
                    .text
                    .parse::<u64>()
                    .map_err(|_| self.error("expected a number"))?;
                self.pos += 1;
                Ok(value)
            }
            _ => Err(self.error("expected a number")),
        }
    }

    /// Fields up to and including the closing `>` (the `<` already consumed).
    fn parse_struct_fields(&mut self) -> Result<Vec<StructField>> {
        let mut fields = Vec::new();
        if self.peek_punct(Punct::Gt) || self.peek_punct(Punct::ShiftRight) {
            self.expect_gt()?;
            return Ok(fields);
        }
        loop {
            let named = self.peek().is_some_and(|t| {
                matches!(t.kind, TokenKind::Word | TokenKind::QuotedIdentifier(_))
            }) && self.peek_nth(1).is_some_and(|t| {
                matches!(t.kind, TokenKind::Word | TokenKind::QuotedIdentifier(_))
            });
            let name = if named {
                Some(self.parse_path_part()?)
            } else {
                None
            };
            let data_type = self.parse_data_type()?;
            let not_null = self.parse_keywords(&["NOT", "NULL"]);
            let options = self.parse_optional_options()?;
            fields.push(StructField {
                name,
                data_type,
                not_null,
                options,
            });
            if !self.consume_punct(Punct::Comma) {
                break;
            }
        }
        self.expect_gt()?;
        Ok(fields)
    }
}

fn describe(token: &Token) -> String {
    match &token.kind {
        TokenKind::Word => format!("'{}'", token.text),
        TokenKind::QuotedIdentifier(_) => "a quoted identifier".to_string(),
        TokenKind::String { .. } => "a string literal".to_string(),
        TokenKind::Bytes { .. } => "a bytes literal".to_string(),
        TokenKind::Integer | TokenKind::Float => "a number".to_string(),
        TokenKind::Parameter(_) | TokenKind::SystemVariable(_) => "a parameter".to_string(),
        TokenKind::Punct(p) => format!("'{}'", p.as_str()),
        TokenKind::Comment(_) => "a comment".to_string(),
        TokenKind::Whitespace => "whitespace".to_string(),
    }
}

/// [`parse_statement`] that also records source spans (see [`crate::source_map`]).
pub(crate) fn parse_statement_recorded(sql: &str) -> Result<(Statement, Recorder)> {
    let tokens = sqlx_input::tokens(sql, tokenize)?;
    let mut parser = Parser::new(sql, tokens).with_recorder();
    let statement = one_statement(sql, parser.parse_statement_list()?.0)?;
    Ok((statement, parser.take_recorder()))
}

/// [`parse_expr`] that also records source spans (see [`crate::source_map`]).
pub(crate) fn parse_expr_recorded(sql: &str) -> Result<(Expr, Recorder)> {
    let tokens = sqlx_input::tokens(sql, tokenize)?;
    let mut parser = Parser::new(sql, tokens).with_recorder();
    let expr = parser.parse_expr()?;
    parser.expect_end()?;
    Ok((expr, parser.take_recorder()))
}
