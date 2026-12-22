//! The grouping, scoring and noise-control inputs of `untangle`: validation and application.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::{Baseline, GateOptions};
use kumosql_analysis::untangle::{UntangleConfig, UntangleReport, FINDING_KINDS};
use kumosql_analysis::untangle_groups::{GroupBy, AXES};
use kumosql_analysis::untangle_noise::{
    apply_noise_control, parse_date, today_utc, NaiveDate, NoiseOptions, SuppressionFile,
    DEFAULT_TOP,
};

use crate::{display_name, require_file, CliError, ErrorKind};

/// What `untangle` does beyond scoring: groups, axis weights and noise control.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UntangleOptions {
    /// `--group-by`: report scores and findings by these groupings, in order.
    pub group_by: Vec<GroupBy>,
    /// `tag_groups` of the config: group name to tags.
    pub tag_groups: BTreeMap<String, Vec<String>>,
    /// `score_weights` of the config: a multiplier per axis (see
    /// [`kumosql_analysis::untangle_groups::AXES`]).
    pub score_weights: BTreeMap<String, f64>,
    /// `--endpoint`: models made for a reader outside the project. Such a model may be a plain
    /// wrapper, and it ends a report chain.
    pub endpoint_models: Vec<String>,
    /// `--generated-model`: models that a generator writes, beside those of a tag or a path.
    pub generated_models: Vec<String>,
    /// `--top N`: list N findings. `None` lists 50; `Some(0)` (`--all`) lists every finding.
    pub top: Option<usize>,
    /// `--min-nodes N`: hide duplicate and repeated-code findings smaller than N AST nodes.
    pub min_nodes: Option<usize>,
    /// `--kinds`: list only these finding kinds (empty: all).
    pub kinds: Vec<String>,
    /// `--suppressions FILE`: a local YAML or JSON file of suppressions.
    pub suppressions: Option<PathBuf>,
    /// `--today DATE` (`YYYY-MM-DD`): the date expiries are compared with. `None` reads the
    /// system date.
    pub today: Option<String>,
    /// `--stats`, `--dry-run-bytes` and the rates: add the estimated bytes, slot time and money
    /// of each model next to its score (`model_costs`). No score changes.
    pub cost: crate::CostOptions,
    /// `--baseline` and the gates that compare the run with it.
    pub gates: UntangleGates,
}

/// The CI gates of `untangle`: a stored baseline and what may differ from it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UntangleGates {
    /// `--baseline FILE`: a `kumosql/baseline/v1` file (`kumosql baseline write`).
    pub baseline: Option<PathBuf>,
    /// The gates asked for. Each needs the baseline.
    pub gates: GateOptions,
}

impl UntangleGates {
    /// Read the baseline when gates are asked for. A gate flag without `--baseline`, and
    /// `--baseline` without a gate flag, are argument errors.
    pub(crate) fn load(&self) -> Result<Option<Baseline>, CliError> {
        let tolerance = self.gates.tolerance;
        if !tolerance.is_finite() || tolerance < 0.0 {
            return Err(bad_args(
                "--tolerance must be a finite number, not below 0".into(),
            ));
        }
        if self.gates.max_score_delta.is_some_and(|n| !n.is_finite()) {
            return Err(bad_args("--max-score-delta must be a finite number".into()));
        }
        for kind in self.gates.new_findings.iter().flatten() {
            if !FINDING_KINDS.contains(&kind.as_str()) {
                return Err(bad_args(format!(
                    "unknown finding kind '{kind}' in --fail-on new-findings:{kind} (use {})",
                    FINDING_KINDS.join(", ")
                )));
            }
        }
        match (&self.baseline, self.gates.is_empty()) {
            (None, true) => Ok(None),
            (None, false) => Err(bad_args(
                "a gate flag needs --baseline FILE (write one with `kumosql baseline write`)"
                    .into(),
            )),
            (Some(_), true) => Err(bad_args(
                "--baseline needs a gate: --fail-on-regression, --max-score-delta N or --fail-on new-findings"
                    .into(),
            )),
            (Some(path), false) => crate::baseline::read_baseline(path).map(Some),
        }
    }
}

// Weights are checked finite before use, so equality is reflexive for every accepted value.
impl Eq for UntangleOptions {}

/// Options after validation, with the suppression file read.
pub(crate) struct Prepared {
    pub config: UntangleConfig,
    top: Option<usize>,
    min_nodes: usize,
    kinds: BTreeSet<String>,
    suppressions: Option<SuppressionFile>,
    today: NaiveDate,
}

fn bad_args(message: String) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

/// Check score weights (axis names, finite and not below 0); the error says which axis.
pub fn check_score_weights(weights: &BTreeMap<String, f64>) -> Result<(), String> {
    for (axis, weight) in weights {
        if !AXES.contains(&axis.as_str()) {
            return Err(format!(
                "score_weights.{axis} is not a score axis (use {})",
                AXES.join(", ")
            ));
        }
        if !weight.is_finite() || *weight < 0.0 {
            return Err(format!(
                "score_weights.{axis} must be a finite number, not below 0"
            ));
        }
    }
    Ok(())
}

impl UntangleOptions {
    pub(crate) fn prepare(
        &self,
        generated_tags: &[String],
        generated_paths: &[String],
    ) -> Result<Prepared, CliError> {
        check_score_weights(&self.score_weights).map_err(bad_args)?;
        let mut kinds = BTreeSet::new();
        for kind in &self.kinds {
            let kind = kind.trim();
            if !FINDING_KINDS.contains(&kind) {
                return Err(bad_args(format!(
                    "unknown finding kind '{kind}' (use {})",
                    FINDING_KINDS.join(", ")
                )));
            }
            kinds.insert(kind.to_string());
        }
        if self.today.is_some() && self.suppressions.is_none() {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "--today is the date that --suppressions expire by: give --suppressions",
            ));
        }
        let today = match &self.today {
            Some(text) => parse_date(text)
                .ok_or_else(|| bad_args("--today must be an ISO date (YYYY-MM-DD)".to_string()))?,
            None => today_utc(),
        };
        let suppressions = match &self.suppressions {
            Some(path) => Some(load_suppressions(path)?),
            None => None,
        };
        let mut config = UntangleConfig::default();
        config.generated_tags.extend(generated_tags.iter().cloned());
        config
            .generated_paths
            .extend(generated_paths.iter().cloned());
        config
            .endpoint_models
            .extend(self.endpoint_models.iter().cloned());
        config
            .generated_models
            .extend(self.generated_models.iter().cloned());
        config.tag_groups = self.tag_groups.clone();
        config.score_weights = self.score_weights.clone();
        config.group_by = self.group_by.clone();
        Ok(Prepared {
            config,
            top: match self.top {
                None => Some(DEFAULT_TOP),
                Some(0) => None,
                Some(n) => Some(n),
            },
            min_nodes: self.min_nodes.unwrap_or(0),
            kinds,
            suppressions,
            today,
        })
    }
}

fn load_suppressions(path: &Path) -> Result<SuppressionFile, CliError> {
    require_file(path, "suppressions file")?;
    SuppressionFile::load(path).map_err(|e| {
        CliError::new(
            ErrorKind::BadInput,
            format!(
                "the suppressions file {} could not be used: {e}",
                display_name(path)
            ),
        )
    })
}

impl Prepared {
    /// The findings a gate looks at: every finding of the scored project, whatever `--kinds`,
    /// `--min-nodes` and `--top` hide, except the ones a live suppression covers.
    pub fn gate_view(&self, report: &UntangleReport) -> UntangleReport {
        let mut view = report.clone();
        apply_noise_control(
            &mut view,
            &NoiseOptions {
                top: None,
                min_nodes: 0,
                kinds: BTreeSet::new(),
                suppressions: self.suppressions.as_ref(),
                today: self.today,
            },
        );
        view
    }

    /// Filter, suppress and cut the findings of `report`.
    pub fn apply(&self, report: &mut UntangleReport) {
        apply_noise_control(
            report,
            &NoiseOptions {
                top: self.top,
                min_nodes: self.min_nodes,
                kinds: self.kinds.clone(),
                suppressions: self.suppressions.as_ref(),
                today: self.today,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_name_axes_and_are_not_negative() {
        let ok = BTreeMap::from([("duplication".to_string(), 2.0)]);
        assert!(check_score_weights(&ok).is_ok());
        let unknown = BTreeMap::from([("style".to_string(), 1.0)]);
        assert!(check_score_weights(&unknown).unwrap_err().contains("style"));
        let negative = BTreeMap::from([("depth".to_string(), -1.0)]);
        assert!(check_score_weights(&negative).is_err());
        let nan = BTreeMap::from([("depth".to_string(), f64::NAN)]);
        assert!(check_score_weights(&nan).is_err());
    }

    #[test]
    fn bad_kinds_and_dates_are_argument_errors() {
        let kinds = UntangleOptions {
            kinds: vec!["nope".to_string()],
            ..Default::default()
        };
        assert!(kinds.prepare(&[], &[]).is_err());
        let today = UntangleOptions {
            today: Some("tomorrow".to_string()),
            ..Default::default()
        };
        assert!(today.prepare(&[], &[]).is_err());
    }

    #[test]
    fn top_defaults_to_fifty_and_zero_means_all() {
        let default = UntangleOptions::default().prepare(&[], &[]).unwrap();
        assert_eq!(default.top, Some(50));
        let all = UntangleOptions {
            top: Some(0),
            ..Default::default()
        };
        assert_eq!(all.prepare(&[], &[]).unwrap().top, None);
    }
}
