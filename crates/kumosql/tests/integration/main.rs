#[cfg(feature = "local")]
mod check_mining_roundtrip;
#[cfg(feature = "local")]
mod computed_row_conditions;
#[cfg(feature = "rewrite")]
mod editor;
#[cfg(feature = "local")]
#[path = "../four_mode_harness/mod.rs"]
mod four_mode_harness;
#[cfg(feature = "refactor")]
mod incremental_execution_paths;
#[cfg(feature = "local")]
mod join_removal_walkthrough;
#[cfg(feature = "rewrite")]
mod project_session_facade;
#[cfg(feature = "local")]
#[path = "../proof_challenge/mod.rs"]
mod proof_challenge;
#[cfg(feature = "rewrite")]
mod query_facade;
#[cfg(feature = "local")]
mod sqlx_public_api;
#[cfg(feature = "local")]
#[path = "../upstream_intake/mod.rs"]
mod upstream_intake;
