//! Compatibility re-exports for downstream users of the command library.
//! New hosts can depend directly on kumosql-api without argument parsing.
pub use kumosql_api::*;

#[cfg(feature = "lsp")]
pub mod lsp;
