//! Foundational types, errors, table identity normalization, path safety,
//! redaction, timing, and persistent local state for KumoSQL-Rust.

pub mod ci_output;
pub mod error;
pub mod fs_paths;
pub mod identity;
pub mod paths;
pub mod redact;
pub mod state;
pub mod version;

pub use error::{KumoError, Result};
pub use identity::{normalize_table_reference, IdentityResolution, NodeIdentity};
pub use version::{VERSION, VERSION_COMMIT};
