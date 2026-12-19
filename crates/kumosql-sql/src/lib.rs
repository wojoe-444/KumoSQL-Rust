//! BigQuery / GoogleSQL language support for KumoSQL-Rust.
//!
//! * [`token`]: the lexer (strings, raw/bytes prefixes, quoted names, numbers, comments, operators).
//! * [`ast`]: the syntax tree, with traversal helpers.
//! * [`parser`]: a recursive-descent parser for statements, queries, pipe syntax and expressions.
//! * [`printer`]: a deterministic printer whose output parses back to an equal tree.
//! * [`formatting`]: the formatter (comments kept, meaning checked) and structural complexity scoring.
//! * [`validation`]: the read-only query check and strict table path quoting.
//! * [`sqlfluff_config`]: a project's `.sqlfluff` read into formatter settings, listing what it cannot honor.
//! * [`sqlx`]: Dataform SQLX sections, config blocks, interpolation masking and restoring.
//! * [`scripts`]: BigQuery script splitting and data-flow analysis (temp tables, variables, MERGE, procedures).
//! * [`source_map`]: opt-in sidecar from AST expressions back to their exact source byte spans.
//! * [`js`]: plain data read out of Dataform JavaScript without running it.
//! * [`udf`]: scalar SQL user-defined functions: definitions and safe inlining of their calls.

pub mod ast;
pub mod error;
pub mod formatting;
pub mod js;
pub mod parser;
pub mod printer;
pub mod scripts;
pub mod source_map;
pub mod splice;
pub mod sqlfluff_config;
pub mod sqlx;
pub mod token;
pub mod udf;
pub mod validation;

pub use ast::*;
pub use error::{Result, SqlError};
pub use formatting::{complexity, format_sql, Complexity, ComplexityBand, FormatPreferences};
pub use parser::{
    parse_data_type, parse_expr, parse_query, parse_query_extended, parse_script, parse_statement,
    parse_statements, parse_statements_extended,
};
pub use printer::{expr_to_sql, query_to_sql, to_sql, to_sql_compact};
pub use scripts::{analyse_script, split_script, ScriptAnalysis, ScriptStatement};
pub use source_map::{
    parse_expr_with_spans, parse_query_with_spans, parse_statement_with_spans, BoundSourceMap,
    ExprKey, ItemSpans, SourceMap, SpanUnavailable, Spanned,
};
pub use sqlx::{
    decode_sqlx_bytes, looks_like_sqlx, mask_sqlx, parse_sqlx_config, restore_sqlx,
    split_sqlx_sections, MaskedSqlx, RefCall, SqlxAssertionItem, SqlxAssertionKind, SqlxConfig,
    SqlxSection,
};
pub use token::{tokenize, tokenize_with_trivia, Span, Token, TokenKind};
pub use validation::{quote_table_path, validate_readonly_query, validate_readonly_query_with_max};
