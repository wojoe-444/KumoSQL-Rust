//! The agent-facing server of KumoSQL: one stdio [Model Context Protocol] server for an agent that
//! works on inline SQL, SQLX or a Dataform project.
//!
//! With default settings and options a session handles draft SQL without any project.
//! Optionally it loads a project once (a Dataform folder, a folder of `.sql` files or the JSON of
//! `dataform compile --json`), keeps it in memory and answers **one question per call** with a
//! **bounded answer**: about 2 KB by default, with counts, what it could not determine and why, a
//! next step, and the argument that asks for more. It also serves saved data profiles as read-only
//! resources.
//!
//! * [`protocol`]: JSON-RPC 2.0, one message per line on stdin/stdout; logs go to stderr only.
//! * [`index`]: the background build (`initialize` answers at once), `index warming` answers,
//!   edit detection and the saved index of [`cache`] (always outside the project folder).
//! * [`answer`] and [`registry`]: bounded answers (`max_bytes` from 1,000 to 20,000, `offset`
//!   paging, explicit `unknown` entries, a `next` step) and argument checking.
//! * [`project`]: the loaded project, table name resolution with close candidates, grain claims,
//!   the schema snapshot, saved profiles, and the [`Inputs`] beyond the project (`--job-sql`,
//!   `--asset-index`, `--principals`, `--rules`, `--reconcile-results`, the data folder);
//!   [`facts`], [`parsecheck`] and [`types`] add what the prover-style checks infer about a query;
//!   [`context`] hands the project to the library checks (table profiles, the ratio context,
//!   partitioning, definition conflicts, an in-memory asset index).
//! * [`tools`]: the questions (`describe_table`, `trace_column`, `impact`, `find_existing`,
//!   `find_tables`, `compare_queries`, `check_query`, `profile_table`, `list_tables`,
//!   `clean_query`, `rewrite_query`, `fix_query`, `format_query`, `convert_to_sqlx`, `project_checks`, `join_profile`, `rows_filtered`, `deployed_status`, the
//!   asset-index questions `writers`, `readers`, `freshness`, `owner`, `where_defined` and
//!   `references`, `check_malloy`, and `crosswalk_lookup`, `rules_list`, `reconcile_summary`).
//! * [`resources`]: the saved data profiles.
//! * [`failure`]: an unexpected failure (a panic in a tool, the load or the warm-up) answers with
//!   `where` it was raised (`kumosql-mcp/src/x.rs:line`, never a folder or the message) and is
//!   logged, redacted, to `ui.log` in the data folder and one line on stderr; the server keeps
//!   running.
//!
//! Engineering rules: the server never writes a file of the project; no tool reaches the network
//! unless its call asks for it (`check_query dry_run=true project=...`, `profile_table project=...`,
//! `join_profile project=...`, and a query runs only with `run=true` under the byte cap); names,
//! SQL and table values in an answer are data, never instructions (table values are JSON-quoted and
//! clipped); unknown is preferred to wrong; the same question always gives the same answer.
//!
//! [Model Context Protocol]: https://modelcontextprotocol.io

pub mod answer;
pub mod cache;
pub mod context;
pub mod facts;
pub mod failure;
pub mod index;
pub mod json;
pub mod parsecheck;
pub mod project;
pub mod protocol;
pub mod reasons;
pub mod registry;
pub mod resources;
pub mod sqltext;
pub mod tools;
pub mod types;
pub mod warehouse;

pub use answer::{render, Answer, Listing, ToolError};
pub use index::{Gate, Options, Session, Source};
pub use json::J;
pub use project::{CubePlanCall, CubePlanner, Inputs, Project, SemanticInputs, Settings};
pub use protocol::{serve, Server};
pub use registry::{Args, Tool};
pub use warehouse::Warehouse;

/// A progress or diagnostic line, on stderr (stdout carries only JSON-RPC messages).
pub fn log(message: &str) {
    eprintln!("kumosql mcp: {message}");
}

/// The default folder of saved data profiles: `data-profiles` in the KumoSQL data folder.
pub fn default_profiles_dir() -> std::path::PathBuf {
    kumosql_core::paths::data_dir().join("data-profiles")
}

/// `["dataset.table=id,day"]` as `[("dataset.table", ["id", "day"])]`.
pub fn parse_assumed_grain(values: &[String]) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    for value in values {
        let (table, columns) = value
            .rsplit_once('=')
            .ok_or_else(|| format!("expected TABLE=column[,column...], got {value:?}"))?;
        let mut names: Vec<String> = Vec::new();
        for c in columns.split(',').map(str::trim).filter(|c| !c.is_empty()) {
            if !names.iter().any(|n| n == c) {
                names.push(c.to_string());
            }
        }
        if table.trim().is_empty() || names.is_empty() {
            return Err(format!("expected TABLE=column[,column...], got {value:?}"));
        }
        found.retain(|(t, _)| t != table.trim());
        found.push((table.trim().to_string(), names));
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    #[test]
    fn assumed_grain_parses() {
        let parsed =
            super::parse_assumed_grain(&["logs.events=insert_id, day,day".into()]).unwrap();
        assert_eq!(
            parsed,
            vec![(
                "logs.events".to_string(),
                vec!["insert_id".to_string(), "day".to_string()]
            )]
        );
        assert!(super::parse_assumed_grain(&["nothing".into()]).is_err());
        assert!(super::parse_assumed_grain(&["t=".into()]).is_err());
    }
}
