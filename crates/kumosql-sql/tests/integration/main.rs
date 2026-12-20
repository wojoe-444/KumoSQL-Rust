#[path = "../common/mod.rs"]
mod common;

mod dynamic_sql;
mod extended_syntax;
mod formatting;
mod parser_roundtrip;
mod scripts;
mod source_spans;
mod sqlfluff_layout;
mod sqlx_adversarial;
mod sqlx_parser;

mod lean_literals;
mod lean_operators;
mod lean_sentinels;
