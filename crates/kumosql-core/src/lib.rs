//! Foundational types, errors, table identity normalization, path safety,
//! redaction, timing, and persistent local state for KumoSQL-Rust.

pub mod ci_output;
pub mod date;
pub mod error;
pub mod fs;
pub mod fs_paths;
pub mod glob;
pub mod hash;
pub mod identity;
pub mod names;
pub mod num;
pub mod panic_report;
pub mod parallel;
pub mod paths;
pub mod redact;
pub mod state;
pub mod text;
pub mod version;

pub use error::{KumoError, Result};
pub use fs::{write_atomic, write_atomic_with, AtomicWriteOptions};
pub use glob::glob_match;
pub use hash::{
    sha256_bytes_hex, sha256_domain_prefix, sha256_file_hex, sha256_hex, sha256_prefix,
};
pub use identity::{normalize_table_reference, IdentityResolution, NodeIdentity};
pub use text::{clip_ellipsis, truncate_chars};
pub use version::{VERSION, VERSION_COMMIT};
