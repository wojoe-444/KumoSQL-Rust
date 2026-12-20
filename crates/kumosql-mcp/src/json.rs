//! Ordered JSON values for answers, re-exported from [`kumosql_assets::json`].

pub use kumosql_assets::json::*;

/// Build an ordered object: `obj! { "check" => "types", "what" => text }`.
#[macro_export]
macro_rules! obj {
    ($($tt:tt)*) => {
        ::kumosql_assets::obj!($($tt)*)
    };
}
