//! What is wrong with the repository itself, before any warehouse is asked.
//!
//! Mirrors `kumosql.project_checks`. Four checks that need only the loaded project:
//!
//! * `declared_and_built`: a name declared as a source that the project also builds as a model.
//!   Dataform rejects the duplicate, and the warehouse table may come from either definition.
//! * `disabled_read_by_enabled`: a `disabled: true` model that an enabled model reads. Dataform
//!   compiles a disabled action but never runs it, so its table may never have been built or be stale.
//! * `declared_in_several_datasets`: one table name declared in two or more datasets; a
//!   one-argument `ref("name")` to it is ambiguous.
//! * `defined_twice`: two files publish the same table (the loader kept the later one).
//! * `partition_not_pruned`: a model that filters a partitioned table in a way BigQuery cannot
//!   prune with (`CAST(d AS STRING) IN (...)`, a function or arithmetic on the column, a subquery,
//!   an `OR` with another column), so every run reads the whole table; `partition_filter_required`:
//!   the same for a table that requires a partition filter, which BigQuery refuses to run. The
//!   partitioning is the repository's (`partitionBy`, `requirePartitionFilter`) and, through
//!   [`ProjectFacts::partitioning`], the schema snapshot's and saved table metadata's; a table whose
//!   partitioning none of them gives is not judged ([`kumosql_types::partition_pruning`]). Each
//!   way a model runs is checked ([`crate::Model::execution_paths`]): the full refresh and, for an
//!   incremental table, its incremental query with that run's own operations and script
//!   variables. A finding on an incremental table names the run (`on incremental runs`), and one
//!   found on both runs is listed once (`on full-refresh and incremental runs`). Disabled models
//!   are not checked.
//! * `partition_check_incomplete`: a run of a model that reads a partitioned table, but whose query
//!   could not be read (or whose filter has a shape nothing settles), so the two checks above say
//!   nothing about that run.
//! * `ratio_reaggregated`: a model that averages or sums a ratio computed upstream (in another
//!   model, a CTE or a subquery). A caution: the right roll-up is `SUM(numerator) /
//!   SUM(denominator)` ([`kumosql_types::ratio_check`]).
//! * `definition_conflicts`: one column name that models (or Malloy fields) define differently
//!   ([`crate::definition_conflicts`]); it needs the table profiles, given through
//!   [`ProjectFacts::profiles`].
//!
//! What this cannot see is the warehouse: whether a table exists there, how old it is, and the
//! partitioning of a table neither the repository nor a snapshot describes.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_types::partition_pruning::{self, Partitioning};
use serde::{Deserialize, Serialize};

use crate::incremental_execution::ExecutionPathKind;
use crate::pipeline::Pipeline;
use crate::types::ModelKind;

/// Examples shown per check.
pub const EXAMPLES: usize = 3;
/// The most bytes of examples one check lists, so a long list still leaves room for the counts,
/// the fix and the names of every check.
pub const EXAMPLE_BYTES: usize = 700;

/// Every check: code, what it means, how to fix it.
pub const CHECKS: &[(&str, &str, &str)] = &[
    (
        "declared_and_built",
        "name is declared as a source and also built as a model",
        "Keep one: delete the declaration if the project builds the table, or delete the model if something outside the project writes it.",
    ),
    (
        "disabled_read_by_enabled",
        "disabled model is read by an enabled model",
        "Enable the model (remove disabled: true), or stop reading it; until then readers see a table that may never have been built.",
    ),
    (
        "declared_in_several_datasets",
        "table name is declared in several datasets",
        "Refer to it with the dataset too, ref(\"dataset\", \"name\"); a one-argument ref(\"name\") is ambiguous.",
    ),
    (
        "defined_twice",
        "two files publish the same table",
        "Give one of the files another name or schema; only one definition is kept.",
    ),
    (
        "partition_filter_required",
        "model reads a table that requires a partition filter without one BigQuery accepts",
        "Filter the partition column with constants (column >= DATE '...'); check_query on the model's SQL names the rewrite.",
    ),
    (
        "partition_not_pruned",
        "model filters a partitioned table in a way BigQuery cannot prune",
        "Compare the partition column itself (or through DATE, DATE_TRUNC, TIMESTAMP_TRUNC) with constants; check_query on the model's SQL names the rewrite.",
    ),
    (
        "partition_check_incomplete",
        "model has a run whose partition filters could not be checked",
        "Make that run's query readable (literal config values, no computed interpolation, SQL the parser reads); until then a missing or unprunable partition filter on it is not reported.",
    ),
    (
        "ratio_reaggregated",
        "model averages or sums a ratio computed upstream (a caution)",
        "Sum the numerator and the denominator at the new grain, then divide: SUM(numerator) / SUM(denominator), not an AVG or SUM of the ratio.",
    ),
    (
        "join_key_type_mismatch",
        "join, IN or EXISTS compares columns of different types, or casts one side only",
        "Give both sides one type: cast both sides to the same type, or fix the column type upstream; a cast on one side only can drop matches with leading zeros or padding.",
    ),
    (
        "definition_conflicts",
        "column name is defined differently in several models",
        "Rename the columns that mean something else (revenue_paid), or share one definition; find_existing term=NAME shows how they differ.",
    ),
];

type PartitionHook<'a> = Box<dyn Fn(&str) -> Option<Partitioning> + 'a>;

/// What the checks may read besides the loaded project. Everything is optional: without it the
/// partition checks read the repository's config only, the ratio check has no column meanings (its
/// parts are named `unknown`), and the definition conflicts are not computed.
#[derive(Default)]
pub struct ProjectFacts<'a> {
    /// The partitioning of a table key (combining the schema snapshot, the model's config and the
    /// saved table metadata, as [`partition_pruning::combine`] does).
    pub partitioning: Option<PartitionHook<'a>>,
    /// The project as the ratio check sees it, table profiles included.
    pub ratio_context: Option<&'a dyn kumosql_types::ratio_check::RatioContext>,
    /// The table profiles, for the definition conflicts.
    pub profiles: Option<&'a dyn crate::definition_conflicts::Profiles>,
    /// Malloy sources whose fields are definitions too.
    pub malloy: Vec<(String, crate::malloy::MalloySource)>,
    /// Saved equivalence entries shown on the conflicts they concern.
    pub equivalences: Vec<serde_json::Value>,
    /// The schema file (`--schema`): where each column type came from, for `join_key_type_mismatch`.
    pub schema: Option<&'a crate::schema_file::SchemaFile>,
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub check: String,
    /// The table it is about (a project key), or `""` when it is about a name.
    pub table: String,
    /// One example line.
    pub line: String,
    /// Other tables it concerns (readers of a disabled model, keys of a declaration).
    pub related: Vec<String>,
    /// The two sides of a `join_key_type_mismatch` finding, with where each type came from and
    /// the file and line of the condition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub join_key: Option<crate::join_types::JoinKeyDetail>,
    /// The project-relative file of the model the finding is about (forward slashes), when it
    /// has one. A join-key finding names the file of its condition in `join_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// The last two parts of a key.
pub fn short(key: &str) -> String {
    let parts: Vec<&str> = key.split('.').collect();
    parts[parts.len().saturating_sub(2)..].join(".")
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_string()
    } else {
        format!(
            "{}...",
            text.chars()
                .take(limit.saturating_sub(3))
                .collect::<String>()
        )
    }
}

/// Replace internal SQLX placeholder tokens and lifted subquery CTE names with readable labels.
fn humanize_tokens(text: &str) -> String {
    use std::sync::OnceLock;
    static SQLX_TOKEN: OnceLock<regex::Regex> = OnceLock::new();
    static LIFTED_CTE: OnceLock<regex::Regex> = OnceLock::new();
    static LIFTED_NAME: OnceLock<regex::Regex> = OnceLock::new();

    let sqlx =
        SQLX_TOKEN.get_or_init(|| regex::Regex::new(r"`?__sqlx_token_\d+__`?").expect("valid"));
    let lifted_cte = LIFTED_CTE.get_or_init(|| {
        regex::Regex::new(r"(?i)\bCTE\s+`?__lifted_subquery_[A-Za-z0-9_]*`?").expect("valid")
    });
    let lifted_name = LIFTED_NAME
        .get_or_init(|| regex::Regex::new(r"`?__lifted_subquery_[A-Za-z0-9_]*`?").expect("valid"));

    let out = sqlx.replace_all(text, "<template>");
    let out = lifted_cte.replace_all(&out, "a subquery");
    lifted_name.replace_all(&out, "a subquery").into_owned()
}

/// Every finding of the project the loaded project alone gives, in a fixed order: the static
/// checks, the partition checks (from the repository's config) and the ratio check.
pub fn findings(pipeline: &Pipeline) -> Vec<Finding> {
    findings_with(pipeline, &ProjectFacts::default())
}

/// [`findings`] with more facts: partitioning from a snapshot or saved metadata, table profiles
/// for the ratio check and the definition conflicts, Malloy sources.
pub fn findings_with(pipeline: &Pipeline, facts: &ProjectFacts<'_>) -> Vec<Finding> {
    let mut found = static_findings(pipeline);
    found.extend(partition_findings(pipeline, facts));
    found.extend(ratio_findings(pipeline, facts));
    found.extend(crate::join_types::join_key_findings(pipeline, facts.schema));
    if let Some(profiles) = facts.profiles {
        found.extend(definition_findings(pipeline, profiles, facts));
    }
    found
}

fn static_findings(pipeline: &Pipeline) -> Vec<Finding> {
    let mut found = Vec::new();
    for key in pipeline.sources.keys() {
        if let Some(model) = pipeline.models.get(key) {
            if model.builds_a_table() {
                let place = model
                    .path
                    .as_ref()
                    .map(|p| format!(" ({p})"))
                    .unwrap_or_default();
                found.push(Finding {
                    check: "declared_and_built".into(),
                    table: key.clone(),
                    line: format!(
                        "{} is declared as a source and built as a {}{place}",
                        short(key),
                        model.kind
                    ),
                    related: Vec::new(),
                    join_key: None,
                    file: None,
                });
            }
        }
    }
    let downstream = pipeline.downstream();
    for (key, model) in &pipeline.models {
        if !model.disabled || !model.builds_a_table() {
            continue;
        }
        let readers: Vec<String> = downstream
            .get(key)
            .into_iter()
            .flatten()
            .filter(|r| *r != key && pipeline.models.get(*r).is_some_and(|m| !m.disabled))
            .cloned()
            .collect();
        if readers.is_empty() {
            continue;
        }
        let mut names = readers
            .iter()
            .take(EXAMPLES)
            .map(|r| short(r))
            .collect::<Vec<_>>()
            .join(", ");
        if readers.len() > EXAMPLES {
            names.push_str(", ...");
        }
        found.push(Finding {
            check: "disabled_read_by_enabled".into(),
            table: key.clone(),
            line: format!(
                "{} is disabled and read by {} enabled: {names}",
                short(key),
                readers.len()
            ),
            related: readers,
            join_key: None,
            file: None,
        });
    }
    let mut by_name: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, target) in &pipeline.sources {
        by_name
            .entry(target.name.clone())
            .or_default()
            .push(key.clone());
    }
    for (name, keys) in &by_name {
        if keys.len() < 2 || name.is_empty() {
            continue;
        }
        let mut keys = keys.clone();
        keys.sort();
        let datasets: std::collections::BTreeSet<String> = keys
            .iter()
            .filter_map(|k| {
                let parts: Vec<&str> = k.split('.').collect();
                (parts.len() >= 2).then(|| parts[parts.len() - 2].to_string())
            })
            .collect();
        let shown = clip(&datasets.into_iter().collect::<Vec<_>>().join(", "), 80);
        found.push(Finding {
            check: "declared_in_several_datasets".into(),
            table: String::new(),
            line: format!("{name} is declared in {} places ({shown})", keys.len()),
            related: keys,
            join_key: None,
            file: None,
        });
    }
    for item in &pipeline.diagnostics {
        if item.code == "duplicate_model" {
            found.push(Finding {
                check: "defined_twice".into(),
                table: String::new(),
                line: clip(&format!("{} {}", item.model, item.message), 150),
                related: Vec::new(),
                join_key: None,
                file: None,
            });
        }
    }
    found
}

/// The partitioning the repository gives a model: its `partitionBy` and `requirePartitionFilter`
/// (tables and incremental tables only).
pub fn config_partitioning(pipeline: &Pipeline, key: &str) -> Option<Partitioning> {
    let model = pipeline.models.get(key)?;
    if !matches!(model.kind, ModelKind::Table | ModelKind::Incremental) {
        return None;
    }
    let expression = model.partition_by.as_deref()?;
    if expression.contains("${") {
        return None; // computed: not known without running the project
    }
    let mut found = partition_pruning::partitioning_from_expression(expression, &|_| None)?;
    found.require_filter = model.require_partition_filter;
    found.source = "Dataform config".into();
    Some(found)
}

/// Every model that reads a partitioned table without a filter BigQuery prunes with.
pub fn partition_findings(pipeline: &Pipeline, facts: &ProjectFacts<'_>) -> Vec<Finding> {
    let partitioning = |key: &str| -> Option<Partitioning> {
        match &facts.partitioning {
            Some(hook) => hook(key),
            None => config_partitioning(pipeline, key),
        }
    };
    let parsed = pipeline.parsed_queries();
    let reads = pipeline.table_reads();
    let mut found = Vec::new();
    for (key, model) in &pipeline.models {
        if model.disabled {
            continue;
        }
        if let Some(upstream) = reads.get(key) {
            let any = upstream.iter().any(|k| {
                k != key
                    && (pipeline.models.contains_key(k) || pipeline.sources.contains_key(k))
                    && partitioning(k).is_some()
            });
            // An unreadable incremental branch may be missing from the read graph.
            if !any && model.kind != ModelKind::Incremental {
                continue;
            }
        }
        let lookup = |table: &kumosql_sql::ast::TableName| -> Option<Partitioning> {
            let target = pipeline.resolve(&table.dotted())?;
            if target == *key {
                return None;
            }
            partitioning(&target)
        };
        let paths = model.execution_paths();
        let several = paths.len() > 1;
        // Each distinct issue (or gap) once, with the runs it is found on.
        let mut issues: Vec<(partition_pruning::Issue, Vec<ExecutionPathKind>)> = Vec::new();
        let mut unchecked: Vec<(String, Vec<ExecutionPathKind>)> = Vec::new();
        let note = |list: &mut Vec<(String, Vec<ExecutionPathKind>)>, what: String, kind| match list
            .iter_mut()
            .find(|(w, _)| *w == what)
        {
            Some((_, kinds)) if !kinds.contains(&kind) => kinds.push(kind),
            Some(_) => {}
            None => list.push((what, vec![kind])),
        };
        for path in &paths {
            let same_as_full = path.kind == ExecutionPathKind::FullRefresh
                || path.query.trim() == model.sql.trim();
            let own;
            let tree = if path.query.trim().is_empty() {
                None
            } else if same_as_full {
                parsed.get(key)
            } else {
                own = crate::analysis::query_of_text(path.query);
                own.as_ref()
            };
            let Some(tree) = tree else {
                let why = if path.query.trim().is_empty() && !path.unread.is_empty() {
                    path.unread.join("; ")
                } else {
                    "its query could not be read".to_string()
                };
                note(&mut unchecked, why, path.kind);
                continue;
            };
            // Script variables a filter may compare with: this run's statements only.
            let texts = std::iter::once(path.query)
                .chain(path.pre_operations.iter().map(String::as_str))
                .chain(path.post_operations.iter().map(String::as_str));
            let variables = partition_pruning::declared_variables(texts);
            let (found_issues, gaps) = partition_pruning::check_query(tree, &lookup, &variables);
            for issue in found_issues {
                let same = |i: &partition_pruning::Issue| {
                    i.table == issue.table
                        && i.rule == issue.rule
                        && i.filter == issue.filter
                        && i.level == issue.level
                };
                match issues.iter_mut().find(|(i, _)| same(i)) {
                    Some((_, kinds)) => kinds.push(path.kind),
                    None => issues.push((issue, vec![path.kind])),
                }
            }
            for (what, _reason) in gaps {
                note(&mut unchecked, format!("{what} is not settled"), path.kind);
            }
        }
        let on = |kinds: &[ExecutionPathKind]| -> String {
            if !several {
                return String::new();
            }
            let words: Vec<&str> = kinds.iter().map(|k| k.describe()).collect();
            if words.len() > 1 {
                " on full-refresh and incremental runs".to_string()
            } else {
                format!(" on {}", words[0])
            }
        };
        for (issue, kinds) in issues {
            let code = if issue.level == "error" {
                "partition_filter_required"
            } else {
                "partition_not_pruned"
            };
            let suffix = on(&kinds);
            let raw_filter = issue
                .filter
                .as_deref()
                .map(humanize_tokens)
                .unwrap_or_else(|| "no filter".into());
            let prefix = format!(
                "{} reads {} (partitioned on {}): ",
                short(key),
                issue.table,
                issue.partitioning.column,
            );
            let tail = format!(" ({}){suffix}", issue.rule);
            let budget = 150usize
                .saturating_sub(prefix.chars().count() + tail.chars().count())
                .clamp(12, 70);
            let shown = clip(&raw_filter, budget);
            let line = format!("{prefix}{shown}{tail}");
            found.push(Finding {
                check: code.into(),
                table: key.clone(),
                line,
                related: vec![issue.table.clone()],
                join_key: None,
                file: None,
            });
        }
        for (why, kinds) in unchecked {
            let line = format!(
                "{}{}: not checked for partition filters: {}",
                short(key),
                on(&kinds),
                clip(&humanize_tokens(&why), 90)
            );
            found.push(Finding {
                check: "partition_check_incomplete".into(),
                table: key.clone(),
                line: clip(&line, 150),
                related: Vec::new(),
                join_key: None,
                file: None,
            });
        }
    }
    found
}

/// Models that average or sum a ratio computed upstream (same-grain cases left out).
pub fn ratio_findings(pipeline: &Pipeline, facts: &ProjectFacts<'_>) -> Vec<Finding> {
    let own = crate::ratios::PipelineRatios::new(pipeline);
    let context: &dyn kumosql_types::ratio_check::RatioContext = match facts.ratio_context {
        Some(c) => c,
        None => &own,
    };
    let keys: Vec<&str> = pipeline
        .models
        .iter()
        .filter(|(_, m)| m.kind != ModelKind::Assertion)
        .map(|(k, _)| k.as_str())
        .collect();
    kumosql_types::ratio_check::project_findings(context, keys)
        .into_iter()
        .map(|f| Finding {
            check: kumosql_types::ratio_check::PROJECT_CHECK.into(),
            table: f.model,
            line: humanize_tokens(&f.line),
            related: f
                .related
                .into_iter()
                .filter(|r| !r.contains("__lifted_subquery_") && !r.contains("__sqlx_token_"))
                .collect(),
            join_key: None,
            file: None,
        })
        .collect()
}

/// One finding per business term defined differently in several models, the conflicts that
/// matter most first.
pub fn definition_findings(
    pipeline: &Pipeline,
    profiles: &dyn crate::definition_conflicts::Profiles,
    facts: &ProjectFacts<'_>,
) -> Vec<Finding> {
    let options = crate::definition_conflicts::Options {
        equivalences: facts.equivalences.clone(),
        ..Default::default()
    };
    let report =
        crate::definition_conflicts::check_project(pipeline, profiles, &facts.malloy, &options);
    report
        .conflicts()
        .into_iter()
        .map(|term| {
            let related: BTreeSet<String> = term
                .definitions
                .iter()
                .flat_map(|e| e.members())
                .map(|m| m.table.clone())
                .collect();
            Finding {
                check: "definition_conflicts".into(),
                table: String::new(),
                line: term.summary(),
                related: related.into_iter().collect(),
                join_key: None,
                file: None,
            }
        })
        .collect()
}

/// One check's summary row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSummary {
    pub check: String,
    pub count: usize,
    pub what: String,
    pub examples: Vec<String>,
    pub fix: String,
}

/// Counts per check with examples and the fix (only checks with findings, or only `wanted`).
pub fn summarize_checks(pipeline: &Pipeline, wanted: Option<&str>) -> Vec<CheckSummary> {
    summarize_findings(&findings(pipeline), wanted)
}

/// [`summarize_checks`] over findings computed with more facts ([`findings_with`]).
pub fn summarize_findings(items: &[Finding], wanted: Option<&str>) -> Vec<CheckSummary> {
    CHECKS
        .iter()
        .filter(|(code, _, _)| wanted.is_none_or(|w| w == *code))
        .filter_map(|(code, what, fix)| {
            let about: Vec<&Finding> = items.iter().filter(|i| i.check == *code).collect();
            if about.is_empty() {
                return None;
            }
            let limit = if wanted.is_some() { 20 } else { EXAMPLES };
            Some(CheckSummary {
                check: code.to_string(),
                count: about.len(),
                what: what.to_string(),
                examples: {
                    // one check asked for lists as many as fit beside the rest of the answer
                    let mut examples: Vec<String> = Vec::new();
                    for item in about.iter().take(limit) {
                        let line = if matches!(
                            item.check.as_str(),
                            "partition_not_pruned" | "partition_filter_required"
                        ) {
                            item.line.clone()
                        } else {
                            clip(&item.line, 150)
                        };
                        let used: usize = examples.iter().map(|e| e.len() + 3).sum();
                        if !examples.is_empty() && used + line.len() > EXAMPLE_BYTES {
                            break;
                        }
                        examples.push(line);
                    }
                    examples
                },
                fix: fix.to_string(),
            })
        })
        .collect()
}

/// What the checks say about one table, one phrase each.
pub fn table_notes(pipeline: &Pipeline, key: &str) -> Vec<String> {
    let mut notes = Vec::new();
    for item in findings(pipeline) {
        match item.check.as_str() {
            "declared_and_built" if item.table == key => notes.push(
                "declared as a source and also built as a model: Dataform rejects the duplicate name, and the warehouse table may come from either"
                    .to_string(),
            ),
            "disabled_read_by_enabled" if item.table == key => notes.push(format!(
                "disabled (disabled: true), so Dataform never runs it, yet {} enabled model{} read it: the table may never have been built or may be stale",
                item.related.len(),
                if item.related.len() == 1 { "" } else { "s" }
            )),
            "disabled_read_by_enabled" if item.related.iter().any(|r| r == key) => notes.push(format!(
                "reads the disabled model {}, which Dataform never runs: its table may be missing or stale",
                short(&item.table)
            )),
            "declared_in_several_datasets" if item.related.iter().any(|r| r == key) => notes.push(format!(
                "{} is declared in {} datasets: a one-argument ref() to it is ambiguous",
                key.rsplit('.').next().unwrap_or(key),
                item.related.len()
            )),
            _ => {}
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn humanize_tokens_replaces_internal_placeholders_and_lifted_subqueries() {
        assert_eq!(
            humanize_tokens("event_date >= __sqlx_token_000__"),
            "event_date >= <template>"
        );
        assert_eq!(
            humanize_tokens("AVG(rate) from CTE __lifted_subquery_2"),
            "AVG(rate) from a subquery"
        );
        assert_eq!(
            humanize_tokens("AVG(rate) from `__lifted_subquery_0`"),
            "AVG(rate) from a subquery"
        );
    }

    #[test]
    fn partition_not_pruned_preserves_rule_tag_and_hides_sqlx_token() {
        let mut files = std::collections::BTreeMap::new();
        files.insert(
            "workflow_settings.yaml".to_string(),
            "defaultProject: very_long_project_name\ndefaultDataset: analytics_reporting_dataset\n"
                .to_string(),
        );
        files.insert(
            "definitions/very_long_source_events_table.sqlx".to_string(),
            "config { type: \"table\", bigquery: { partitionBy: \"event_date\" } }\n\
             SELECT event_date, user_id, payload_column_alpha_beta_gamma FROM `very_long_project_name.raw.orders`\n"
                .to_string(),
        );
        files.insert(
            "definitions/very_long_downstream_summary_model.sqlx".to_string(),
            "config { type: \"table\" }\n\
             SELECT user_id FROM ${ref(\"very_long_source_events_table\")}\n\
             WHERE CAST(event_date AS STRING) IN ('2026-01-01', '2026-01-02', '2026-01-03', '2026-01-04', '2026-01-05')\n"
                .to_string(),
        );
        let pipeline = crate::loader::load_from_files(&files, None).unwrap();
        let found = findings(&pipeline);
        let part = found
            .iter()
            .find(|f| f.check == "partition_not_pruned")
            .expect("expected partition_not_pruned finding");
        assert!(
            part.line.trim_end().ends_with(')'),
            "trailing (rule) tag was clipped: {}",
            part.line
        );
        assert!(!part.line.contains("__sqlx_token_"), "{}", part.line);
    }
}
