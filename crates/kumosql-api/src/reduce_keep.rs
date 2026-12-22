//! The keep-set inputs of `reduce`: usage exports (also a `kumosql assets` report), protected
//! patterns, a saved keep-set, per-action overrides and the preview switch. Reads the files the
//! caller names and nothing else.

use std::path::{Path, PathBuf};

use kumosql_analysis::untangle::{UsageTable, MAX_USAGE_BYTES};
use kumosql_refactor::project_reduction::keep_set::{KeepPolicy, KeepSet, UsageRef};
use serde_json::Value;

use crate::parity_analysis::FloatArg;
use crate::{display_name, CliError, ErrorKind};

/// The schema id of a `kumosql assets` report, accepted as a usage export.
const ASSETS_SCHEMA: &str = "kumosql/assets/v1";

/// What `reduce` adds to its plain keep list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReduceKeepArgs {
    /// Usage exports (`untangle --usage` files, or `kumosql assets` reports). Every table they
    /// name stays.
    pub usage: Vec<PathBuf>,
    /// A keep-set saved from an earlier run (`keep_set` of its output).
    pub keep_file: Option<PathBuf>,
    /// Actions that may be deleted although a usage export or protected pattern names them.
    pub allow_delete: Vec<String>,
    /// Schema name globs that stay (config `protected.schemas`).
    pub protect_schemas: Vec<String>,
    /// Table or action name globs that stay (config `protected.names`).
    pub protect_names: Vec<String>,
    /// Never drop any assertion (`--keep-assertions strict`). Without it an assertion goes only
    /// when it checks nothing a kept action reads, and the output says why.
    pub strict_assertions: bool,
    /// `--migrate-assertions`: let an intermediate table with inline `assertions` (`uniqueKey`,
    /// `nonNull`, `rowConditions`) be folded away by moving its checks into the config of a table
    /// that stays and is proved to return the same rows, or into new standalone assertion files
    /// over its own query. Without it such a table goes only when a table that stays already
    /// states its checks on proved-equal rows. Ignored with `strict_assertions`.
    pub migrate_assertions: bool,
    /// Plan only: list deletions and folds, prove nothing.
    pub preview: bool,
    /// Moves the rewrite search must not take, by id (a `move_details` entry of an earlier
    /// run) or by the text of the move. The search goes on without them and the result is
    /// proved as always.
    pub exclude_moves: Vec<String>,
    /// Actions that stay exactly as written, with everything they read.
    pub pin: Vec<String>,
    /// `--score-weight AXIS=N` (and the `score_weights` config key): a multiplier per axis
    /// (`complexity`, `duplication`, `depth`; the other axes of `untangle` do not apply to a
    /// move). Giving any switches the weighted objective on: the search takes a move only when the
    /// weighted change of the axes is below 0.
    pub score_weights: std::collections::BTreeMap<String, FloatArg>,
    /// `--max-axis-worsening N` (config `max_axis_worsening`): refuse a move that improves one axis
    /// while worsening another by more than this, in weighted units.
    pub max_axis_worsening: Option<FloatArg>,
    /// `--allow-worsening`: take such moves anyway (they stay flagged).
    pub allow_worsening: bool,
    /// `--stats`, `--dry-run-bytes` and the rates: add the estimated scan bytes as an axis of each
    /// move.
    pub cost: crate::CostOptions,
    /// `--admit` (see [`crate::project_edit_admission`]): the assumption categories a rewrite or
    /// a kept output may rest on. With `execution`, models whose only nondeterminism is
    /// stable-per-query calls (`CURRENT_DATE()`, `SESSION_USER()`, ...) may be rewritten, and
    /// outputs proved under the `stable_query` assumption list it. Applies to `reduce`, `verify`
    /// and `apply-plan` (its reduce steps and its final proof). The default admits none.
    pub admit: crate::CategorySet,
    /// `--same-tie-breaking`: tied rows are assumed to be broken alike before and after, so an
    /// edit that leaves every tie-dependent window as it was may be proven, and lists the
    /// premise. Applies to `reduce`, `verify`, `apply-plan` and `plan-refactor`.
    pub same_tie_breaking: bool,
    /// `--congruence` and `--shared-choice`: also prove a rewrite or a kept output by
    /// congruence. Applies to `reduce`, `verify`, `apply-plan` and `plan-refactor`.
    pub congruence: crate::CongruenceArgs,
    /// `--stand-ins` (config `stand_ins`, and the stand-in contracts among `semantic.contracts`):
    /// typed `kumosql/stand-in/v1` contract files or folders of them (see
    /// [`crate::load_stand_in_contracts`]). A reader of a contract's `stand_in` table that complies with it
    /// is rewritten onto its `canonical` table through `column_map`, so a stand-in nothing kept
    /// reads any more is dropped. The rewrite rests on the contract (a `data` assumption): only
    /// with `data` in [`ReduceKeepArgs::admit`]; otherwise every rewrite is refused and reported
    /// with the contract's read-only check SQL. Applies to `reduce`; `verify`, `apply-plan` and
    /// `plan-refactor` take theirs in [`crate::StackArgs::stand_ins`].
    pub stand_ins: Vec<PathBuf>,
    /// `--logical-tables`: files or folders of logical table names, which a contract of
    /// [`ReduceKeepArgs::stand_ins`] may use. Empty: the `semantic.logical_tables` of the run's
    /// `kumosql.yaml`. Applies to `reduce`; the others take theirs in
    /// [`crate::StackArgs::logical_tables`].
    pub logical_tables: Vec<PathBuf>,
}

/// How a rewrite search weighs the axes of its moves (`reduce` and `minimize`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveAxes {
    /// `--score-weight AXIS=N`: see [`ReduceKeepArgs::score_weights`].
    pub score_weights: std::collections::BTreeMap<String, FloatArg>,
    /// `--max-axis-worsening N`: see [`ReduceKeepArgs::max_axis_worsening`].
    pub max_axis_worsening: Option<FloatArg>,
    /// `--allow-worsening`: see [`ReduceKeepArgs::allow_worsening`].
    pub allow_worsening: bool,
}

impl MoveAxes {
    /// Whether no flag was given: the search then measures no axes.
    pub fn is_empty(&self) -> bool {
        let Self {
            score_weights,
            max_axis_worsening,
            allow_worsening,
        } = self;
        score_weights.is_empty() && max_axis_worsening.is_none() && !allow_worsening
    }

    pub(crate) fn ranking(
        &self,
        cost: &crate::CostOptions,
    ) -> Result<kumosql_refactor::table_minimizer::RankingConfig, CliError> {
        let weights: std::collections::BTreeMap<String, f64> = self
            .score_weights
            .iter()
            .map(|(axis, weight)| (axis.clone(), weight.get()))
            .collect();
        crate::check_score_weights(&weights)
            .map_err(|detail| CliError::new(ErrorKind::BadArguments, detail))?;
        if let Some(axis) = weights
            .keys()
            .find(|a| !kumosql_refactor::table_minimizer::OBJECTIVE_AXES.contains(&a.as_str()))
        {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                format!(
                    "score_weights.{axis} does not apply to a move (use {})",
                    kumosql_refactor::table_minimizer::OBJECTIVE_AXES.join(", ")
                ),
            ));
        }
        let max_worsening = self.max_axis_worsening.map(FloatArg::get);
        if max_worsening.is_some_and(|v| v < 0.0) {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--max-axis-worsening must be a finite number, not below 0",
            ));
        }
        Ok(kumosql_refactor::table_minimizer::RankingConfig {
            weights,
            max_worsening,
            allow_worsening: self.allow_worsening,
            cost: cost.context()?.map(std::sync::Arc::new),
            usage: Vec::new(),
        })
    }
}

fn refs_of(tables: impl IntoIterator<Item = String>, source: &str) -> Vec<UsageRef> {
    tables
        .into_iter()
        .map(|table| UsageRef {
            table,
            source: source.to_string(),
        })
        .collect()
}

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

pub(crate) fn read_text(path: &Path, role: &str) -> Result<String, CliError> {
    let limit = MAX_USAGE_BYTES as u64;
    crate::input::read_text_file(path, role, limit, ErrorKind::BadInput)
}

/// The tables one export names. A `kumosql assets` report names the tables its workbooks and
/// notebooks read or write; a consumer export (`kumosql/usage/v1`, job history, a workbook or
/// notebook file) names every table a consumer reads; anything else is parsed as a flat usage
/// table.
pub(crate) fn usage_refs(path: &Path) -> Result<Vec<UsageRef>, CliError> {
    let source = display_name(path);
    let direct = matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("twb" | "twbx" | "ipynb")
    );
    if direct {
        return Ok(refs_of(crate::load_usage_file(path)?.tables(), &source));
    }
    let text = read_text(path, "usage file")?;
    if let Ok(Value::Object(report)) = serde_json::from_str::<Value>(&text) {
        if report.get("schema").and_then(Value::as_str) == Some(ASSETS_SCHEMA) {
            return Ok(report
                .get("references")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("table").and_then(Value::as_str))
                .map(|table| UsageRef {
                    table: table.to_string(),
                    source: source.clone(),
                })
                .collect());
        }
    }
    if let Some(consumers) = kumosql_refactor::consumer_usage::parse(&text)
        .map_err(|e| bad_input(format!("the usage file {source} could not be read: {e}")))?
    {
        crate::usage_input::note_skipped(path, &consumers);
        return Ok(refs_of(consumers.tables(), &source));
    }
    let table = UsageTable::parse(&text)
        .map_err(|e| bad_input(format!("the usage file {source} could not be read: {e}")))?;
    Ok(table
        .rows
        .into_iter()
        .map(|row| UsageRef {
            table: row.table,
            source: source.clone(),
        })
        .collect())
}

/// The error of a reduction given no keep root at all.
pub(crate) const NO_KEEP_ROOTS: &str = "give at least one keep root: a --keep output (or `--keep auto`), a --keep-file, a --usage export (or the `usage` config key), or a --protect-schema / --protect-name pattern (or the `protected` config key)";

impl ReduceKeepArgs {
    /// Whether these arguments name keep roots of their own (a keep file, a usage export or a
    /// protected pattern), so that a reduction needs no `keep` list. The roots are only named
    /// here: a usage export that matches no action, or a pattern that matches none, still leaves
    /// the keep-set empty, which the reduction refuses.
    pub fn has_keep_roots(&self) -> bool {
        self.keep_file.is_some()
            || !self.usage.is_empty()
            || !self.protect_schemas.is_empty()
            || !self.protect_names.is_empty()
    }

    /// The stand-in contracts of [`ReduceKeepArgs::stand_ins`].
    pub(crate) fn stand_in_contracts(
        &self,
    ) -> Result<Vec<kumosql_refactor::project_reduction::StandInContract>, CliError> {
        crate::stand_ins::load_stand_ins_with_logical_tables(&self.stand_ins, &self.logical_tables)
    }

    /// The ranking options these arguments give (the usage tables are added by the reduction).
    pub(crate) fn ranking(
        &self,
    ) -> Result<kumosql_refactor::table_minimizer::RankingConfig, CliError> {
        MoveAxes {
            score_weights: self.score_weights.clone(),
            max_axis_worsening: self.max_axis_worsening,
            allow_worsening: self.allow_worsening,
        }
        .ranking(&self.cost)
    }

    /// Read the named files into the policy the reduction takes.
    pub(crate) fn policy(&self) -> Result<KeepPolicy, CliError> {
        let mut usage = Vec::new();
        for path in &self.usage {
            usage.extend(usage_refs(path)?);
        }
        let keep_file =
            match &self.keep_file {
                None => None,
                Some(path) => {
                    let text = read_text(path, "keep file")?;
                    let value: Value = serde_json::from_str(&text).map_err(|_| {
                        bad_input(format!(
                            "the keep file {} is not valid JSON",
                            display_name(path)
                        ))
                    })?;
                    Some(KeepSet::from_json(&value).map_err(|e| {
                        bad_input(format!("the keep file {}: {e}", display_name(path)))
                    })?)
                }
            };
        Ok(KeepPolicy {
            usage,
            protect_schemas: self.protect_schemas.clone(),
            protect_names: self.protect_names.clone(),
            allow_delete: self.allow_delete.clone(),
            keep_file,
            preview: self.preview,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kumosql-reduce-keep-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn a_csv_usage_export_names_its_tables() {
        let path = temp(
            "views.csv",
            "table_name,query_count\nreporting.dash_feed,12\nshop.orders,0\n",
        );
        let policy = ReduceKeepArgs {
            usage: vec![path],
            ..ReduceKeepArgs::default()
        }
        .policy()
        .unwrap();
        let tables: Vec<&str> = policy.usage.iter().map(|u| u.table.as_str()).collect();
        assert_eq!(tables, ["reporting.dash_feed", "shop.orders"]);
        assert_eq!(policy.usage[0].source, "views.csv");
    }

    #[test]
    fn a_consumer_export_keeps_every_table_a_consumer_reads() {
        let path = temp(
            "consumers.csv",
            "consumer,consumer_type,table,columns\nSales board,bi_workbook,reporting.dash_feed,amount\nnightly,scheduled_job,shop.orders,\n",
        );
        let policy = ReduceKeepArgs {
            usage: vec![path],
            ..ReduceKeepArgs::default()
        }
        .policy()
        .unwrap();
        let tables: Vec<&str> = policy.usage.iter().map(|u| u.table.as_str()).collect();
        assert_eq!(tables, ["reporting.dash_feed", "shop.orders"]);
        assert_eq!(policy.usage[0].source, "consumers.csv");
    }

    #[test]
    fn an_assets_report_is_a_usage_export() {
        let path = temp(
            "workbooks.json",
            r#"{"schema":"kumosql/assets/v1","kind":"tableau","files":1,"unknown":[],
                "references":[{"table":"reporting.dash_feed","relation":"reads","file":"a.twb",
                "actor":"Sheet 1","origin":"parsed","confidence":"high"}]}"#,
        );
        let policy = ReduceKeepArgs {
            usage: vec![path],
            ..ReduceKeepArgs::default()
        }
        .policy()
        .unwrap();
        assert_eq!(policy.usage.len(), 1);
        assert_eq!(policy.usage[0].table, "reporting.dash_feed");
    }

    #[test]
    fn a_keep_file_reads_a_whole_report_or_the_set() {
        let set = r#"{"explicit":["a"],"auto_roots":{"no_readers":["b"],"usage_exports":[],"protected":["c"]}}"#;
        for text in [
            set.to_string(),
            format!(r#"{{"keep_set":{set},"other":1}}"#),
        ] {
            let policy = ReduceKeepArgs {
                keep_file: Some(temp("keep.json", &text)),
                preview: true,
                ..ReduceKeepArgs::default()
            }
            .policy()
            .unwrap();
            let file = policy.keep_file.unwrap();
            assert_eq!(file.explicit, ["a"]);
            assert_eq!(file.no_readers, ["b"]);
            assert_eq!(file.protected, ["c"]);
            assert!(policy.preview);
        }
    }

    #[test]
    fn bad_inputs_are_errors_that_name_the_file_only() {
        let bad = temp("bad_keep.json", r#"{"explicit":"a"}"#);
        let error = ReduceKeepArgs {
            keep_file: Some(bad),
            ..ReduceKeepArgs::default()
        }
        .policy()
        .unwrap_err();
        assert!(error.message.contains("bad_keep.json"), "{}", error.message);
        let missing = ReduceKeepArgs {
            usage: vec![PathBuf::from("no_such_usage_file.csv")],
            ..ReduceKeepArgs::default()
        }
        .policy()
        .unwrap_err();
        assert_eq!(missing.kind, ErrorKind::NotFound);
    }

    #[test]
    fn ranking_options_are_checked() {
        let weight = |axis: &str, v: f64| ReduceKeepArgs {
            score_weights: [(axis.to_string(), FloatArg::from_f64(v).unwrap())].into(),
            ..ReduceKeepArgs::default()
        };
        let ok = weight("duplication", 2.5).ranking().unwrap();
        assert_eq!(ok.weights["duplication"], 2.5);
        assert!(ok.max_worsening.is_none() && !ok.allow_worsening && ok.cost.is_none());
        // an axis of untangle that a move does not change, a made-up axis and a negative weight
        assert!(weight("wrappers", 1.0).ranking().is_err());
        assert!(weight("speed", 1.0).ranking().is_err());
        assert!(weight("depth", -1.0).ranking().is_err());
        let limit = ReduceKeepArgs {
            max_axis_worsening: Some(FloatArg::from_f64(-0.5).unwrap()),
            ..ReduceKeepArgs::default()
        };
        assert!(limit.ranking().is_err());
        let limit = ReduceKeepArgs {
            max_axis_worsening: Some(FloatArg::from_f64(1.5).unwrap()),
            allow_worsening: true,
            ..ReduceKeepArgs::default()
        };
        let config = limit.ranking().unwrap();
        assert_eq!(config.max_worsening, Some(1.5));
        assert!(config.allow_worsening);
    }
}
