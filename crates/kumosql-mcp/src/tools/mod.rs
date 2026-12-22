//! The questions, in the order `tools/list` gives them.
//!
//! Each tool is one function that takes the loaded [`Project`] and the checked [`Args`] and
//! returns an [`Answer`]; the registry bounds its size. A tool never writes into the project and
//! never reaches a database unless its arguments ask for it. What it cannot determine goes under
//! `unknown` with the reason, and the last thing in an answer is a next step. The asset-index
//! questions ([`assets`]) can also answer from an index file alone, with no project loaded.
//!
//! [`Project`]: crate::project::Project
//! [`Args`]: crate::registry::Args
//! [`Answer`]: crate::answer::Answer

use kumosql_pipeline::{ColumnFilter, FilterEffect, FilterKind};

use crate::answer::clip;
use crate::registry::Tool;

pub mod assets;
mod boundary;
pub mod check_query;
pub mod clean;
pub mod compare;
pub mod cube_plan;
pub mod deployed;
pub mod describe;
pub mod find_existing;
pub mod find_tables;
pub mod impact;
pub mod join_profile;
pub mod list;
pub mod malloy;
pub mod metric_consistency;
pub mod profile;
pub mod project_checks;
pub mod reconcile;
pub mod report_map;
pub mod rows;
pub mod semantic_contracts;
pub mod semantic_files;
pub mod shared_core;
pub mod suggest_tests;
pub mod to_sqlx;
pub mod trace;

/// Most items one call hands to the size bound.
pub const PAGE: usize = 200;

/// Every tool, in `tools/list` order (the order of the reference's `TOOL_MODULES`).
pub fn all() -> Vec<Tool> {
    let mut tools = vec![
        describe::tool(),
        trace::tool(),
        impact::tool(),
        find_existing::tool(),
        find_tables::tool(),
        compare::tool(),
        check_query::tool(),
        profile::tool(),
        list::tool(),
        clean::tool(),
        clean::rewrite_tool(),
        clean::fix_tool(),
        clean::format_tool(),
        to_sqlx::tool(),
        project_checks::tool(),
        join_profile::tool(),
        rows::tool(),
        deployed::tool(),
    ];
    tools.extend(assets::tools());
    tools.push(malloy::tool());
    tools.extend(reconcile::tools());
    tools.push(metric_consistency::tool());
    tools.extend(semantic_contracts::tools());
    tools.push(suggest_tests::tool());
    tools.push(shared_core::tool());
    tools.push(report_map::tool());
    tools.push(cube_plan::tool());
    tools
}

pub fn kind_name(kind: FilterKind) -> &'static str {
    match kind {
        FilterKind::Where => "where",
        FilterKind::Join => "join",
        FilterKind::Having => "having",
        FilterKind::Qualify => "qualify",
        FilterKind::Exists => "exists",
        FilterKind::InSubquery => "in_subquery",
    }
}

pub fn effect_name(effect: FilterEffect) -> &'static str {
    match effect {
        FilterEffect::LimitsRows => "limits_rows",
        FilterEffect::MatchesOnly => "matches_only",
        FilterEffect::ExcludesRows => "excludes_rows",
        FilterEffect::FeedsValue => "feeds_value",
    }
}

/// `where [cte x] (matches_only): status = 'paid'`, said once per model.
pub fn filter_text(found: &ColumnFilter) -> String {
    let scope = if found.scope != "main" {
        format!(" [{}]", found.scope)
    } else {
        String::new()
    };
    let effect = if found.effect != FilterEffect::LimitsRows {
        format!(" ({})", effect_name(found.effect))
    } else {
        String::new()
    };
    clip(
        &format!(
            "{}{scope}{effect}: {}",
            kind_name(found.kind),
            found.condition
        ),
        150,
    )
}

pub const TABLE_ARG: &str = "A table of the project: full key, dataset.table or the table name.";
