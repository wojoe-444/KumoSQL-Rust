//! Feasibility study for issue #311: can a small, reproducible import from pinned GoogleSQL sources
//! replace hand-maintained type rules in `kumosql-types`?
//!
//! * [`generate`]: reads hash-pinned upstream C++ files ([`extract`]) into a deterministic table
//!   ([`model`]).
//! * [`resolve`]: a hand-written port of GoogleSQL's overload resolution and supertype rules that
//!   runs on the generated table.
//! * [`drift`]: a semantic diff between two generated tables, for refresh review.
//! * [`cases`], [`rust_side`], [`compare`]: the same inputs given to the generated table and to
//!   KumoSQL's current rules, scored against recorded analyzer output (#310) and compliance-fixture
//!   labels (#305).
//!
//! Development tooling only: no shipped crate depends on it, and it never runs during a normal
//! build. The generator reads only the files given to it and writes only the paths given to it.

pub mod cases;
pub mod compare;
pub mod drift;
pub mod extract;
pub mod generate;
pub mod model;
pub mod pin;
pub mod resolve;
pub mod rust_side;

use std::sync::OnceLock;

use model::Table;

/// The committed table for the primary pin.
pub const PRIMARY_TABLE: &str = include_str!("../generated/googlesql-2026.12.2.json");

/// The committed primary table, parsed once.
pub fn primary_table() -> &'static Table {
    static TABLE: OnceLock<Table> = OnceLock::new();
    TABLE.get_or_init(|| {
        generate::from_bytes(PRIMARY_TABLE.as_bytes()).expect("committed table parses")
    })
}
