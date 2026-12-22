//! The project config file, `kumosql.yaml`.
//!
//! One typed struct, [`ProjectConfig`], holds every key the file may carry. Unknown keys are an
//! input error that names the key. A command reads a key through the loaded file
//! ([`LoadedConfig`]); a flag overrides the file value ([`resolve`]). When a file was used, the
//! output document gets a `config` member with its path and hash ([`attach_config_ref`]).
//!
//! # Adding a key
//!
//! 1. Add the field to [`ProjectConfig`] (with `#[serde(default)]`).
//! 2. Add its name to [`KEYS`] and to [`resolve`] (the origin of the value).
//! 3. Add it to the `settings` definition in `schemas/v1/config.schema.json`.
//! 4. Read it from the command that uses it and list it in `docs/config.md`.
//!
//! Paths in the file are relative to the directory of the file. The file is read once, locally.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{CliError, Command, Envelope, ErrorKind, Output};

/// The name looked for at the repository root.
pub const CONFIG_FILE_NAME: &str = "kumosql.yaml";

/// The largest config file read.
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

/// Every key of the file, in the order `kumosql config` prints them.
pub const KEYS: [&str; 28] = [
    "project_dir",
    "ignore",
    "malloy_ignore",
    "semantic",
    "compiled",
    "schema",
    "usage",
    "generated_marker",
    "tag_groups",
    "protected",
    "score_weights",
    "suppressions",
    "known_differences",
    "documented_keys",
    "metrics",
    "conventions",
    "cost_rates",
    "cache",
    "generated_header_lines",
    "existing_cubes",
    "schedules",
    "max_axis_worsening",
    "max_sql_bytes",
    "stand_ins",
    "refactor_admission",
    "functions",
    "views",
    "known_lineage",
];

/// Outputs and names that must not be rewritten.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Protected {
    /// Schema name globs.
    #[serde(default)]
    pub schemas: Vec<String>,
    /// Table or model name globs.
    #[serde(default)]
    pub names: Vec<String>,
}

/// Settings of the metric commands (`metric-candidates`, `metrics consistency`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsConfig {
    /// Abbreviations merged over the built-in list (`cnt`, `amt`, `pct`, `qty`, `num`, `avg`,
    /// `cust`) when comparing metric names: `{rev: revenue}`. One word each.
    #[serde(default)]
    pub abbreviations: BTreeMap<String, String>,
    /// The score (0 to 1) from which two metrics are a candidate pair.
    #[serde(default)]
    pub candidate_threshold: Option<f64>,
    /// The score (0 to 1) below which a pair is a weak link when a group is split.
    #[serde(default)]
    pub split_threshold: Option<f64>,
    /// An acknowledged metric difference (a crosswalk `differs` entry) verified more than this
    /// many days ago is stale: reported, and no longer suppressing (`metrics consistency`,
    /// `--max-age-days`).
    #[serde(default)]
    pub acknowledgement_max_age_days: Option<u32>,
}

impl MetricsConfig {
    fn is_default(&self) -> bool {
        *self == MetricsConfig::default()
    }
}

/// Which models are existing cubes (`cube-plan`): any model whose schema or name matches a glob
/// (`*` and `?`, case-insensitive) or that carries a tag.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExistingCubesConfig {
    /// Schema (dataset) globs.
    #[serde(default)]
    pub schemas: Vec<String>,
    /// Model or table name globs.
    #[serde(default)]
    pub names: Vec<String>,
    /// Tags.
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Semantic layer paths and ignore globs (`semantic:` in `kumosql.yaml`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticConfig {
    /// Directory containing Malloy semantic models (`.malloy`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<String>,
    /// Output-spec files or directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_specs: Vec<String>,
    /// FD and stand-in contract files or directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<String>,
    /// Semantic catalog file or directory (`kumosql/catalog/v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    /// Files or directories of logical table names (semantic source documents with `source` and
    /// `table`, or a mapping of name to table): a contract table written as a logical name
    /// resolves to that table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logical_tables: Vec<String>,
    /// Malloy ignore globs merged with top-level `malloy_ignore`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
}

/// The settings of `kumosql.yaml`. Paths are relative to the config file's folder.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    /// The Dataform project folder (the positional `PROJECT_DIR` of the project commands).
    #[serde(default)]
    pub project_dir: Option<String>,
    /// Folders a project scan leaves out, as globs relative to the given project folder (on top
    /// of `node_modules` and hidden folders): `name` matches a folder name at any depth, `a/b`
    /// and `**/c` match paths.
    #[serde(default)]
    pub ignore: Vec<String>,
    /// Malloy model file paths left out during directory discovery and `check-malloy`, as globs
    /// relative to the models folder (`comparison/**`, `scratch/*.malloy`, `draft`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub malloy_ignore: Vec<String>,
    /// Semantic layer paths (Malloy models, output specs, contracts, catalog) and ignore globs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<SemanticConfig>,
    /// A local `dataform compile --json` graph.
    #[serde(default)]
    pub compiled: Option<String>,
    /// The table schema snapshot (`--schema`; also read by `rewrite`).
    #[serde(default)]
    pub schema: Option<String>,
    /// Usage exports (`--usage` of `untangle`, `reduce`, `consolidate`, `change-report` and
    /// `impact`).
    #[serde(default)]
    pub usage: Vec<String>,
    /// The comment that marks a generated file.
    #[serde(default)]
    pub generated_marker: Option<String>,
    /// Named groups of tags.
    #[serde(default)]
    pub tag_groups: BTreeMap<String, Vec<String>>,
    /// Outputs a rewrite must leave alone.
    #[serde(default)]
    pub protected: Protected,
    /// Weights per score axis.
    #[serde(default)]
    pub score_weights: BTreeMap<String, f64>,
    /// A local YAML or JSON file of finding suppressions (`untangle --suppressions`).
    #[serde(default)]
    pub suppressions: Option<String>,
    /// A local file of accepted differences.
    #[serde(default)]
    pub known_differences: Option<String>,
    /// Files or folders of documentation holding documented table keys (`assertions`).
    #[serde(default)]
    pub documented_keys: Vec<String>,
    /// Settings of the metric commands.
    #[serde(default)]
    pub metrics: MetricsConfig,
    /// A local YAML convention file for new models (`shared-models --conventions`).
    #[serde(default)]
    pub conventions: Option<String>,
    /// Measured rates for cost estimates: `slot_ms_per_gb`, `usd_per_tb`, `usd_per_slot_hour`.
    /// A flag of the same name wins, rate by rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_rates: Option<kumosql_analysis::cost::CostRates>,
    /// Keep an on-disk cache of script readings and column traces between runs
    /// (`--cache` / `--no-cache`; see the analysis cache chapter of the docs). Off when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<bool>,
    /// How many lines at the top of a file are searched for the generated-file marker, not
    /// counting a leading `config { ... }` block (see the generated files chapter of the docs).
    /// The default is 40; the most is 1000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_header_lines: Option<usize>,
    /// The aggregate models `cube-plan` starts from, selected by schema, name or tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing_cubes: Option<ExistingCubesConfig>,
    /// When tags run, for `cube-plan --emit-sqlx`: tag to `HH:MM` or a daily cron expression.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedules: Option<BTreeMap<String, String>>,
    /// `reduce`: refuse a move that improves one of `complexity`, `duplication` and `depth` while
    /// worsening another by more than this (in weighted units, see `score_weights`).
    /// `--max-axis-worsening` wins and `--allow-worsening` turns the refusal off. Absent: no move
    /// is refused for its axes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_axis_worsening: Option<f64>,

    /// The most bytes of SQL one table may reach in the rewrite search of `minimize` and `reduce`
    /// (`--max-sql-bytes`): a whole number from 1 to
    /// [`kumosql_refactor::table_minimizer::MAX_SQL_BYTES_CEILING`]. Absent: the built-in default
    /// of [`kumosql_refactor::table_minimizer::MAX_SQL_CHARS`] bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sql_bytes: Option<usize>,
    /// `kumosql/stand-in/v1` contract files or folders (`--stand-ins` of `reduce`, `verify`,
    /// `apply-plan` and `plan-refactor`). Read locally; a flag replaces the whole list. The
    /// stand-in contracts among `semantic.contracts` are read too. A rewrite under one still
    /// needs `--admit data`.
    #[serde(default)]
    pub stand_ins: Vec<String>,

    /// What `reduce`, `verify`, `apply-plan`, `consolidate` and `model-reuse` let their proofs
    /// rest on: `active_assertions` (the default: a declared key or NOT NULL column that an
    /// enabled, retained assertion states is admitted on the assumption that the assertion
    /// passes, and the proof is reported as conditional) or `strict` (only unconditional
    /// proofs). `--strict-admission` and `--assume-assertions` win.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refactor_admission: Option<String>,
    /// Scalar SQL functions defined outside the project (`--functions`), for every command that
    /// loads one: `.sql` files or folders with `CREATE FUNCTION` statements, or
    /// `INFORMATION_SCHEMA.ROUTINES` exports. A flag replaces the whole list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<String>,
    /// Definitions of views that the project does not define (`--views`), for the commands that
    /// trace columns through a project: `.sql` files or folders with `CREATE VIEW` statements, or
    /// `INFORMATION_SCHEMA.VIEWS` exports. A flag replaces the whole list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub views: Vec<String>,
    /// Column lineage you state for tables whose code KumoSQL cannot read (`--known-lineage`), for
    /// the commands that trace columns: YAML or JSON files with a `tables` mapping, or CSV or JSON
    /// lines rows. A flag replaces the whole list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_lineage: Vec<String>,
}

// Weights are checked finite on load, so equality is reflexive.
impl Eq for ProjectConfig {}

impl ProjectConfig {
    /// Combined Malloy ignore globs from top-level `malloy_ignore` and `semantic.ignore`,
    /// preserving order and removing exact duplicates.
    pub fn effective_malloy_ignore(&self) -> Vec<String> {
        let mut out = Vec::new();
        for g in &self.malloy_ignore {
            if !out.contains(g) {
                out.push(g.clone());
            }
        }
        if let Some(semantic) = &self.semantic {
            for g in &semantic.ignore {
                if !out.contains(g) {
                    out.push(g.clone());
                }
            }
        }
        out
    }
}

/// The `config` member of an output document: which file was used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigRef {
    /// The file's path: its name when it was found by discovery, else as given (relative).
    pub path: String,
    /// SHA-256 of the file's text, line endings normalised to `\n`, in lower-case hex.
    pub sha256: String,
}

/// A parsed config file and where it lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedConfig {
    /// Path and hash, as recorded in output documents.
    pub reference: ConfigRef,
    /// The folder of the file, relative to where the search started (empty for the same folder).
    pub dir: PathBuf,
    pub settings: ProjectConfig,
}

impl LoadedConfig {
    /// Parse `text` as the config file `name` in folder `dir`.
    pub fn parse(name: &str, dir: PathBuf, text: &str) -> Result<LoadedConfig, CliError> {
        let normalised = text.replace("\r\n", "\n");
        let value: serde_yaml::Value = serde_yaml::from_str(&normalised)
            .map_err(|e| bad(name, &e.to_string().replace("unknown field", "unknown key")))?;
        let settings = if value.is_null() {
            ProjectConfig::default()
        } else {
            serde_yaml::from_value(value)
                .map_err(|e| bad(name, &e.to_string().replace("unknown field", "unknown key")))?
        };
        crate::check_score_weights(&settings.score_weights).map_err(|detail| bad(name, &detail))?;
        if let Some(rates) = &settings.cost_rates {
            rates.validate().map_err(|detail| bad(name, &detail))?;
        }
        if let Some(existing) = &settings.existing_cubes {
            for (key, entries) in [
                ("schemas", &existing.schemas),
                ("names", &existing.names),
                ("tags", &existing.tags),
            ] {
                if entries.iter().any(|e| e.trim().is_empty() || e.len() > 256) {
                    return Err(bad(
                        name,
                        &format!(
                            "existing_cubes.{key} must hold non-empty entries of at most 256 bytes"
                        ),
                    ));
                }
            }
            if existing == &ExistingCubesConfig::default() {
                return Err(bad(
                    name,
                    "existing_cubes needs at least one of schemas, names or tags",
                ));
            }
        }
        if let Some(schedules) = &settings.schedules {
            for (tag, when) in schedules {
                if tag.trim().is_empty() || tag.len() > 256 {
                    return Err(bad(name, "schedules must be named by non-empty tags"));
                }
                if let Err(why) = kumosql_analysis::cube_plan::parse_schedule(when) {
                    return Err(bad(name, &format!("schedules.{tag}: {why}")));
                }
            }
        }
        if let Some(limit) = settings.max_axis_worsening {
            if !limit.is_finite() || limit < 0.0 {
                return Err(bad(
                    name,
                    "max_axis_worsening must be a finite number, not below 0",
                ));
            }
        }
        if let Some(marker) = &settings.generated_marker {
            let limit = kumosql_pipeline::generated_files::MAX_MARKER_BYTES;
            if marker.len() > limit {
                return Err(bad(
                    name,
                    &format!("generated_marker must be at most {limit} bytes"),
                ));
            }
        }
        if let Some(lines) = settings.generated_header_lines {
            let limit = kumosql_pipeline::generated_files::MAX_HEADER_LINES;
            if lines == 0 || lines > limit {
                return Err(bad(
                    name,
                    &format!("generated_header_lines must be between 1 and {limit}"),
                ));
            }
        }
        if crate::RefactorAdmission::from_config(settings.refactor_admission.as_deref()).is_err() {
            return Err(bad(
                name,
                "refactor_admission must be 'active_assertions' or 'strict'",
            ));
        }
        if kumosql_refactor::table_minimizer::effective_max_sql_bytes(settings.max_sql_bytes)
            .is_err()
        {
            return Err(bad(
                name,
                &format!(
                    "max_sql_bytes must be a whole number from 1 to {}",
                    kumosql_refactor::table_minimizer::MAX_SQL_BYTES_CEILING
                ),
            ));
        }
        kumosql_pipeline::project_discovery::validate_ignore_globs(&settings.ignore)
            .map_err(|detail| bad(name, &format!("ignore: {detail}")))?;
        kumosql_pipeline::malloy::compile_ignore_globs(&settings.malloy_ignore)
            .map_err(|detail| bad(name, &format!("malloy_ignore: {detail}")))?;
        if let Some(semantic) = &settings.semantic {
            for (field, path) in [("models", &semantic.models), ("catalog", &semantic.catalog)] {
                if let Some(p) = path {
                    if p.trim().is_empty() || p.len() > 1024 {
                        return Err(bad(
                            name,
                            &format!(
                                "semantic.{field} must be a non-empty path of at most 1024 bytes"
                            ),
                        ));
                    }
                }
            }
            for (field, entries) in [
                ("output_specs", &semantic.output_specs),
                ("contracts", &semantic.contracts),
                ("logical_tables", &semantic.logical_tables),
            ] {
                if entries
                    .iter()
                    .any(|e| e.trim().is_empty() || e.len() > 1024)
                {
                    return Err(bad(
                        name,
                        &format!(
                            "semantic.{field} must hold non-empty paths of at most 1024 bytes"
                        ),
                    ));
                }
            }
            kumosql_pipeline::malloy::compile_ignore_globs(&semantic.ignore)
                .map_err(|detail| bad(name, &format!("semantic.ignore: {detail}")))?;
        }
        let metrics = &settings.metrics;
        for (key, value) in [
            ("candidate_threshold", metrics.candidate_threshold),
            ("split_threshold", metrics.split_threshold),
        ] {
            if let Some(v) = value {
                if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                    return Err(bad(
                        name,
                        &format!("metrics.{key} must be a number from 0 to 1"),
                    ));
                }
            }
        }
        if let (Some(pair), Some(split)) = (metrics.candidate_threshold, metrics.split_threshold) {
            if split < pair {
                return Err(bad(
                    name,
                    "metrics.split_threshold must not be below metrics.candidate_threshold",
                ));
            }
        }
        for (word, expansion) in &metrics.abbreviations {
            let one_word = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric());
            let has_words = expansion.chars().any(|c| c.is_ascii_alphanumeric());
            if !one_word || !has_words {
                return Err(bad(
                    name,
                    &format!(
                        "metrics.abbreviations.{word} must be a word (letters and digits) that expands to words"
                    ),
                ));
            }
        }
        let digest = Sha256::digest(normalised.as_bytes());
        Ok(LoadedConfig {
            reference: ConfigRef {
                path: name.to_string(),
                sha256: digest.iter().map(|b| format!("{b:02x}")).collect(),
            },
            dir,
            settings,
        })
    }

    /// Read the config file `path` (a path given by the caller).
    pub fn load_file(path: &Path) -> Result<LoadedConfig, CliError> {
        let name = crate::display_name(path);
        let meta = kumosql_pipeline::fs_paths::metadata(path).map_err(|_| {
            CliError::new(
                ErrorKind::NotFound,
                format!("the config file {name} does not exist"),
            )
        })?;
        if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
            return Err(CliError::new(
                ErrorKind::NotReadable,
                format!("the config file {name} is not a readable file of up to 1 MiB"),
            ));
        }
        let text = kumosql_pipeline::fs_paths::read_to_string(path).map_err(|_| {
            CliError::new(
                ErrorKind::NotReadable,
                format!("cannot read the config file {name} as UTF-8"),
            )
        })?;
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut loaded = LoadedConfig::parse(&name, dir, &text)?;
        if path.is_relative() {
            loaded.reference.path = forward_slashes(path);
        }
        Ok(loaded)
    }

    /// Find `kumosql.yaml` from `start` (default: the current folder): in that folder, then each
    /// parent up to and including the first one that holds `.git`. With no `.git` above, only the
    /// start folder is searched. `Ok(None)` when there is no file.
    pub fn discover(start: &Path) -> Result<Option<LoadedConfig>, CliError> {
        let root = start.ancestors().find(|d| d.join(".git").exists());
        let mut dir = PathBuf::new();
        for here in start.ancestors() {
            let candidate = here.join(CONFIG_FILE_NAME);
            if candidate.is_file() {
                let mut loaded = LoadedConfig::load_file(&candidate)?;
                loaded.reference.path = CONFIG_FILE_NAME.to_string();
                loaded.dir = dir;
                return Ok(Some(loaded));
            }
            if root.is_none() || root == Some(here) {
                break;
            }
            dir.push("..");
        }
        Ok(None)
    }

    /// `value` (a path of the file) as a path usable from the search folder.
    pub fn resolve_path(&self, value: &str) -> PathBuf {
        let path = Path::new(value);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.dir.join(path)
        }
    }

    /// The `functions:` paths of the file, usable from the search folder.
    pub fn function_paths(&self) -> Vec<PathBuf> {
        let paths = self.settings.functions.iter();
        paths.map(|path| self.resolve_path(path)).collect()
    }

    /// The `views:` paths of the file, usable from the search folder.
    pub fn view_paths(&self) -> Vec<PathBuf> {
        let paths = self.settings.views.iter();
        paths.map(|path| self.resolve_path(path)).collect()
    }

    /// The `known_lineage:` paths of the file, usable from the search folder.
    pub fn known_lineage_paths(&self) -> Vec<PathBuf> {
        let paths = self.settings.known_lineage.iter();
        paths.map(|path| self.resolve_path(path)).collect()
    }

    /// The `semantic:` paths of the file, relative to the file's folder resolved as usable from
    /// the search folder, with no flag over them ([`resolve_semantic`]).
    pub fn semantic_paths(&self) -> SemanticPaths {
        resolve_semantic(Some(self), &SemanticOverrides::default())
    }
}

/// The semantic-layer inputs of one run: the `semantic:` key of `kumosql.yaml` with the flags
/// or request fields of the command over it (see [`resolve_semantic`]).
///
/// Paths are usable from the folder the config search started in (the file's own paths are
/// relative to the file's folder). Nothing here is read until a command reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SemanticPaths {
    /// The folder of Malloy models (`semantic.models`; `MODELS_DIR`, `check-malloy PATH`,
    /// `cube-plan --model`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models: Option<PathBuf>,
    /// Output-spec files or folders (`semantic.output_specs`; `cube-plan --outputs`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub output_specs: Vec<PathBuf>,
    /// FD and stand-in contract files or folders (`semantic.contracts`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub contracts: Vec<PathBuf>,
    /// The semantic catalog file or folder (`semantic.catalog`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<PathBuf>,
    /// Files or folders of logical table names (`semantic.logical_tables`): how contract tables
    /// written as semantic source names resolve (`check_fd_contracts`, `check_stand_ins` and the
    /// stand-in contracts of `reduce`, `verify`, `apply-plan` and `plan-refactor`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub logical_tables: Vec<PathBuf>,
    /// Malloy file globs left out of model folders: top-level `malloy_ignore` followed by
    /// `semantic.ignore` (see [`ProjectConfig::effective_malloy_ignore`]).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
}

/// Semantic-layer values given as flags or request fields. Each one that is set replaces the
/// file's value for that key; a list replaces the file's whole list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SemanticOverrides {
    pub models: Option<PathBuf>,
    pub output_specs: Vec<PathBuf>,
    pub contracts: Vec<PathBuf>,
    pub catalog: Option<PathBuf>,
    pub logical_tables: Vec<PathBuf>,
}

/// Combine the `semantic:` key of `file` with `overrides`: a flag or request field beats the
/// file, the file beats nothing. The file's paths are resolved against the file's folder
/// ([`LoadedConfig::resolve_path`]); override paths are kept as given.
pub fn resolve_semantic(
    file: Option<&LoadedConfig>,
    overrides: &SemanticOverrides,
) -> SemanticPaths {
    let semantic = file.and_then(|f| f.settings.semantic.as_ref());
    let resolve = |value: &String| {
        file.map(|f| f.resolve_path(value))
            .unwrap_or_else(|| PathBuf::from(value))
    };
    let list = |flag: &Vec<PathBuf>, from_file: Option<&Vec<String>>| {
        if flag.is_empty() {
            from_file
                .map(|values| values.iter().map(resolve).collect())
                .unwrap_or_default()
        } else {
            flag.clone()
        }
    };
    SemanticPaths {
        models: overrides
            .models
            .clone()
            .or_else(|| semantic.and_then(|s| s.models.as_ref()).map(resolve)),
        output_specs: list(&overrides.output_specs, semantic.map(|s| &s.output_specs)),
        contracts: list(&overrides.contracts, semantic.map(|s| &s.contracts)),
        catalog: overrides
            .catalog
            .clone()
            .or_else(|| semantic.and_then(|s| s.catalog.as_ref()).map(resolve)),
        logical_tables: list(
            &overrides.logical_tables,
            semantic.map(|s| &s.logical_tables),
        ),
        ignore: file
            .map(|f| f.settings.effective_malloy_ignore())
            .unwrap_or_default(),
    }
}

impl SemanticPaths {
    /// Whether no semantic input is set.
    pub fn is_empty(&self) -> bool {
        self.models.is_none()
            && self.output_specs.is_empty()
            && self.contracts.is_empty()
            && self.catalog.is_none()
            && self.logical_tables.is_empty()
    }

    /// The models folder, as the folder bounding relative (`../`) Malloy imports of `path`, when
    /// `path` (a `.malloy` file or folder) lies inside it. `None` when no models folder is set or
    /// `path` is outside it, so an explicit path elsewhere keeps its own default root.
    pub fn models_root_for(&self, path: &Path) -> Option<PathBuf> {
        let models = self.models.as_ref()?;
        let canonical = |p: &Path| {
            std::fs::canonicalize(kumosql_pipeline::fs_paths::long_path(p))
                .ok()
                .map(|c| PathBuf::from(kumosql_pipeline::fs_paths::display_path(&c)))
        };
        let inside = match (canonical(models), canonical(path)) {
            (Some(root), Some(target)) => target.starts_with(root),
            _ => path.starts_with(models),
        };
        inside.then(|| models.clone())
    }
}

/// The most files one semantic folder may hold.
pub const MAX_SEMANTIC_FOLDER_FILES: usize = 1000;

/// The files named by `paths`: each named file as it is, and the `.yaml`, `.yml` and `.json`
/// files directly inside each named folder, sorted by name. `what` names the input in errors
/// ("output spec", "contract"). A path that does not exist is a `not_found` error that names
/// it; nothing is read but the folder listings.
pub fn semantic_files(paths: &[PathBuf], what: &str) -> Result<Vec<PathBuf>, CliError> {
    let mut out = Vec::new();
    for path in paths {
        let name = crate::display_name(path);
        let meta = kumosql_pipeline::fs_paths::metadata(path).map_err(|_| {
            CliError::new(
                ErrorKind::NotFound,
                format!("the {what} path {name} does not exist"),
            )
        })?;
        if !meta.is_dir() {
            out.push(path.clone());
            continue;
        }
        let mut entries: Vec<PathBuf> = kumosql_pipeline::fs_paths::read_dir(path)
            .map_err(|_| {
                CliError::new(
                    ErrorKind::NotReadable,
                    format!("the {what} folder {name} could not be read"),
                )
            })?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                kumosql_pipeline::fs_paths::is_file(p) && kumosql_core::paths::is_json_or_yaml(p)
            })
            .collect();
        if entries.len() > MAX_SEMANTIC_FOLDER_FILES {
            return Err(CliError::new(
                ErrorKind::BadInput,
                format!(
                    "the {what} folder {name} holds more than {MAX_SEMANTIC_FOLDER_FILES} files"
                ),
            ));
        }
        entries.sort();
        out.extend(entries);
    }
    Ok(out)
}

fn bad(name: &str, detail: &str) -> CliError {
    CliError::new(
        ErrorKind::BadInput,
        format!("the config file {name} is not valid: {detail}"),
    )
}

fn forward_slashes(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.join("/")
}

/// Where a resolved value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The config file.
    File,
    /// A command-line flag or argument.
    Flag,
    /// Nothing set it: the built-in default (no value).
    Default,
}

/// Values given as flags that override the file. A path is as the caller wrote it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigOverrides {
    pub project_dir: Option<String>,
    pub compiled: Option<String>,
    pub schema: Option<String>,
    pub usage: Vec<String>,
}

/// The settings after flags and file are combined, and where each came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub settings: ProjectConfig,
    pub origins: BTreeMap<&'static str, Origin>,
}

/// Combine `file` with `overrides`: a flag beats the file, the file beats the default.
pub fn resolve(file: Option<&LoadedConfig>, overrides: &ConfigOverrides) -> Resolved {
    let from_file = file.map(|f| f.settings.clone()).unwrap_or_default();
    let mut settings = from_file.clone();
    let mut origins = BTreeMap::new();
    let mut scalar = |key: &'static str, flag: &Option<String>, file: &Option<String>| {
        if flag.is_some() {
            origins.insert(key, Origin::Flag);
            flag.clone()
        } else if file.is_some() {
            origins.insert(key, Origin::File);
            file.clone()
        } else {
            origins.insert(key, Origin::Default);
            None
        }
    };
    settings.project_dir = scalar(
        "project_dir",
        &overrides.project_dir,
        &from_file.project_dir,
    );
    settings.compiled = scalar("compiled", &overrides.compiled, &from_file.compiled);
    settings.schema = scalar("schema", &overrides.schema, &from_file.schema);
    if overrides.usage.is_empty() {
        origins.insert(
            "usage",
            if from_file.usage.is_empty() {
                Origin::Default
            } else {
                Origin::File
            },
        );
    } else {
        settings.usage = overrides.usage.clone();
        origins.insert("usage", Origin::Flag);
    }
    let file_or_default = |set: bool| if set { Origin::File } else { Origin::Default };
    origins.insert("ignore", file_or_default(!from_file.ignore.is_empty()));
    if !from_file.malloy_ignore.is_empty() {
        origins.insert("malloy_ignore", Origin::File);
    }
    if from_file.semantic.is_some() {
        origins.insert("semantic", Origin::File);
    }
    origins.insert(
        "generated_marker",
        file_or_default(from_file.generated_marker.is_some()),
    );
    origins.insert(
        "tag_groups",
        file_or_default(!from_file.tag_groups.is_empty()),
    );
    origins.insert(
        "protected",
        file_or_default(from_file.protected != Protected::default()),
    );
    origins.insert(
        "score_weights",
        file_or_default(!from_file.score_weights.is_empty()),
    );
    origins.insert(
        "suppressions",
        file_or_default(from_file.suppressions.is_some()),
    );
    origins.insert(
        "known_differences",
        file_or_default(from_file.known_differences.is_some()),
    );
    origins.insert(
        "documented_keys",
        file_or_default(!from_file.documented_keys.is_empty()),
    );
    origins.insert(
        "stand_ins",
        file_or_default(!from_file.stand_ins.is_empty()),
    );
    origins.insert("metrics", file_or_default(!from_file.metrics.is_default()));
    origins.insert(
        "conventions",
        file_or_default(from_file.conventions.is_some()),
    );
    if from_file.cost_rates.is_some() {
        origins.insert("cost_rates", Origin::File);
    }
    if from_file.generated_header_lines.is_some() {
        origins.insert("generated_header_lines", Origin::File);
    }
    if from_file.cache.is_some() {
        origins.insert("cache", Origin::File);
    }
    if from_file.existing_cubes.is_some() {
        origins.insert("existing_cubes", Origin::File);
    }
    if from_file.schedules.is_some() {
        origins.insert("schedules", Origin::File);
    }
    if from_file.max_axis_worsening.is_some() {
        origins.insert("max_axis_worsening", Origin::File);
    }
    if from_file.max_sql_bytes.is_some() {
        origins.insert("max_sql_bytes", Origin::File);
    }
    if from_file.refactor_admission.is_some() {
        origins.insert("refactor_admission", Origin::File);
    }
    if !from_file.functions.is_empty() {
        origins.insert("functions", Origin::File);
    }
    if !from_file.views.is_empty() {
        origins.insert("views", Origin::File);
    }
    if !from_file.known_lineage.is_empty() {
        origins.insert("known_lineage", Origin::File);
    }
    Resolved { settings, origins }
}

/// `kumosql config`: the resolved settings.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfigOutput {
    /// The settings; a key nothing set is `null` (or empty).
    pub settings: ProjectConfig,
    /// With `--explain`: where each setting came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origins: Option<BTreeMap<&'static str, Origin>>,
}

/// The `kumosql/config/v1` document.
pub fn config_report(
    file: Option<&LoadedConfig>,
    overrides: &ConfigOverrides,
    explain: bool,
) -> Result<Envelope<ConfigOutput>, CliError> {
    let resolved = resolve(file, overrides);
    Ok(Envelope::new(
        Command::Config,
        ConfigOutput {
            settings: resolved.settings,
            origins: explain.then_some(resolved.origins),
        },
    ))
}

/// Add the `config` member (path and hash) right after `kumosql_version` of a printed document.
/// Error documents and anything that is not a `kumosql/...` envelope are returned unchanged.
pub fn attach_config_ref(output: Output, config: &ConfigRef, pretty: bool) -> Output {
    splice_member(output, "config", config, pretty)
}

/// Add the member `name` right after `kumosql_version` of a printed success document; anything
/// else is returned unchanged.
pub(crate) fn splice_member(
    mut output: Output,
    name: &str,
    value: &impl Serialize,
    pretty: bool,
) -> Output {
    if output.exit_code != crate::EXIT_OK && output.exit_code != crate::EXIT_GATE {
        return output;
    }
    let text = &output.stdout;
    let head = if pretty {
        "{\n  \"schema\": \"kumosql/"
    } else {
        "{\"schema\":\"kumosql/"
    };
    let key = if pretty {
        "\"kumosql_version\": \""
    } else {
        "\"kumosql_version\":\""
    };
    if !text.starts_with(head) {
        return output;
    }
    let Some(at) = text.find(key) else {
        return output;
    };
    let value_start = at + key.len();
    let Some(len) = text[value_start..].find('"') else {
        return output;
    };
    let end = value_start + len + 1;
    let member = if pretty {
        let body = serde_json::to_string_pretty(value).unwrap_or_default();
        format!(",\n  \"{name}\": {}", body.replace('\n', "\n  "))
    } else {
        format!(
            ",\"{name}\":{}",
            serde_json::to_string(value).unwrap_or_default()
        )
    };
    output.stdout.insert_str(end, &member);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "\
project_dir: .
compiled: build/compiled.json
schema: semantic/schema_snapshot.json
usage: [exports/a.json, exports/b.json]
generated_marker: \"-- Generated from\"
tag_groups: { reporting: [TAG_A, TAG_B] }
protected: { schemas: [\"reporting_*\"], names: [\"fct_*\"] }
score_weights: { complexity: 1, duplication: 2.5, depth: 1 }
known_differences: docs/known_differences.yaml
documented_keys: [docs/tables, docs/keys.md]
metrics: { abbreviations: { rev: revenue }, candidate_threshold: 0.45, split_threshold: 0.6 }
";

    fn parse(text: &str) -> Result<LoadedConfig, CliError> {
        LoadedConfig::parse("kumosql.yaml", PathBuf::new(), text)
    }

    #[test]
    fn every_key_parses() {
        let loaded = parse(FULL).unwrap();
        let s = &loaded.settings;
        assert_eq!(s.project_dir.as_deref(), Some("."));
        assert_eq!(s.usage.len(), 2);
        assert_eq!(s.documented_keys, ["docs/tables", "docs/keys.md"]);
        assert_eq!(s.tag_groups["reporting"], ["TAG_A", "TAG_B"]);
        assert_eq!(s.protected.names, ["fct_*"]);
        assert_eq!(s.score_weights["duplication"], 2.5);
        assert_eq!(s.metrics.abbreviations["rev"], "revenue");
        assert_eq!(s.metrics.candidate_threshold, Some(0.45));
        assert_eq!(s.metrics.split_threshold, Some(0.6));
        assert_eq!(loaded.reference.sha256.len(), 64);
    }

    #[test]
    fn the_key_list_matches_the_struct() {
        let full = ProjectConfig {
            malloy_ignore: vec!["comparison/**".into()],
            semantic: Some(Default::default()),
            cost_rates: Some(Default::default()),
            cache: Some(true),
            generated_header_lines: Some(40),
            functions: vec!["udfs.sql".into()],
            views: vec!["views.sql".into()],
            known_lineage: vec!["lineage.yaml".into()],
            existing_cubes: Some(Default::default()),
            schedules: Some(Default::default()),
            max_axis_worsening: Some(1.0),
            max_sql_bytes: Some(1),
            refactor_admission: Some("strict".into()),
            ..ProjectConfig::default()
        };
        let value = serde_json::to_value(full).unwrap();
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut listed = KEYS.to_vec();
        keys.sort_unstable();
        listed.sort_unstable();
        assert_eq!(keys, listed);
    }

    #[test]
    fn empty_file_is_all_defaults() {
        assert_eq!(parse("").unwrap().settings, ProjectConfig::default());
        assert_eq!(
            parse("# nothing\n").unwrap().settings,
            ProjectConfig::default()
        );
    }

    #[test]
    fn max_axis_worsening_parses_and_is_checked() {
        let loaded = parse("max_axis_worsening: 1.5\n").unwrap();
        assert_eq!(loaded.settings.max_axis_worsening, Some(1.5));
        let resolved = resolve(Some(&loaded), &ConfigOverrides::default());
        assert_eq!(resolved.origins["max_axis_worsening"], Origin::File);
        let none = serde_json::to_value(&parse("").unwrap().settings).unwrap();
        assert!(none.get("max_axis_worsening").is_none());
        assert!(parse("max_axis_worsening: -1\n").is_err());
        assert!(parse("max_axis_worsening: .nan\n").is_err());
    }

    #[test]
    fn max_sql_bytes_parses_and_is_checked() {
        assert_eq!(parse("").unwrap().settings.max_sql_bytes, None);
        let loaded = parse("max_sql_bytes: 500000\n").unwrap();
        assert_eq!(loaded.settings.max_sql_bytes, Some(500_000));
        let origins = resolve(Some(&loaded), &ConfigOverrides::default()).origins;
        assert_eq!(origins["max_sql_bytes"], Origin::File);
        for bad_value in ["0", "-5", "64000000000", "1.5", "'big'"] {
            let error = parse(&format!("max_sql_bytes: {bad_value}\n")).unwrap_err();
            assert!(
                error
                    .message
                    .starts_with("the config file kumosql.yaml is not valid"),
                "{bad_value}: {error}"
            );
        }
        let ceiling = kumosql_refactor::table_minimizer::MAX_SQL_BYTES_CEILING;
        assert!(parse(&format!("max_sql_bytes: {ceiling}\n")).is_ok());
        assert!(parse(&format!("max_sql_bytes: {}\n", ceiling + 1)).is_err());
    }

    #[test]
    fn cost_rates_parse_and_are_checked() {
        let loaded = parse("cost_rates: { slot_ms_per_gb: 1500, usd_per_tb: 6.25 }\n").unwrap();
        let rates = loaded.settings.cost_rates.unwrap();
        assert_eq!(rates.slot_ms_per_gb, Some(1500.0));
        assert_eq!(rates.usd_per_tb, Some(6.25));
        assert_eq!(rates.usd_per_slot_hour, None);
        let negative = parse("cost_rates: { usd_per_tb: -1 }\n").unwrap_err();
        assert!(
            negative.message.contains("cost_rates.usd_per_tb"),
            "{negative}"
        );
        let unknown = parse("cost_rates: { dollars: 1 }\n").unwrap_err();
        assert!(
            unknown.message.contains("unknown key `dollars`"),
            "{unknown}"
        );
        // the key is left out of `kumosql config` when the file sets none
        let none = serde_json::to_value(ProjectConfig::default()).unwrap();
        assert!(none.get("cost_rates").is_none());
        let resolved = resolve(Some(&loaded), &ConfigOverrides::default());
        assert_eq!(resolved.origins["cost_rates"], Origin::File);
    }

    #[test]
    fn generated_header_lines_is_a_bounded_count() {
        let loaded = parse("generated_header_lines: 60\n").unwrap();
        assert_eq!(loaded.settings.generated_header_lines, Some(60));
        assert_eq!(
            resolve(Some(&loaded), &ConfigOverrides::default()).origins["generated_header_lines"],
            Origin::File
        );
        assert_eq!(parse("").unwrap().settings.generated_header_lines, None);
        let none = serde_json::to_value(ProjectConfig::default()).unwrap();
        assert!(none.get("generated_header_lines").is_none());
        for bad in ["0", "1001", "-1", "many"] {
            let error = parse(&format!("generated_header_lines: {bad}\n")).unwrap_err();
            assert_eq!(error.kind, ErrorKind::BadInput, "{bad}");
        }
    }

    #[test]
    fn the_cache_key_is_a_boolean_and_off_when_absent() {
        let on = parse("cache: true\n").unwrap();
        assert_eq!(on.settings.cache, Some(true));
        assert_eq!(
            resolve(Some(&on), &ConfigOverrides::default()).origins["cache"],
            Origin::File
        );
        assert_eq!(parse("").unwrap().settings.cache, None);
        let none = serde_json::to_value(ProjectConfig::default()).unwrap();
        assert!(none.get("cache").is_none());
        assert!(parse("cache: sometimes\n").is_err());
    }

    #[test]
    fn schedules_are_tag_times_and_off_when_absent() {
        let loaded = parse("schedules: { DAILY: \"06:00\", NIGHTLY: \"30 2 * * *\" }\n").unwrap();
        let schedules = loaded.settings.schedules.clone().unwrap();
        assert_eq!(schedules["NIGHTLY"], "30 2 * * *");
        assert_eq!(
            resolve(Some(&loaded), &ConfigOverrides::default()).origins["schedules"],
            Origin::File
        );
        let none = serde_json::to_value(ProjectConfig::default()).unwrap();
        assert!(none.get("schedules").is_none());
        for bad in [
            "schedules: { DAILY: \"every hour\" }\n",
            "schedules: { DAILY: \"25:00\" }\n",
            "schedules: { \"\": \"06:00\" }\n",
            "schedules: [DAILY]\n",
        ] {
            assert_eq!(parse(bad).unwrap_err().kind, ErrorKind::BadInput, "{bad}");
        }
        assert!(KEYS.contains(&"schedules"));
    }

    #[test]
    fn existing_cubes_parse_and_are_checked() {
        let loaded =
            parse("existing_cubes: { schemas: [agg_*], names: [fct_*], tags: [shared_cube] }\n")
                .unwrap();
        let existing = loaded.settings.existing_cubes.unwrap();
        assert_eq!(existing.schemas, ["agg_*"]);
        assert_eq!(existing.names, ["fct_*"]);
        assert_eq!(existing.tags, ["shared_cube"]);
        for bad in [
            "existing_cubes: {}\n",
            "existing_cubes: { tags: [''] }\n",
            "existing_cubes: { schema: [x] }\n",
        ] {
            let error = parse(bad).unwrap_err();
            assert!(
                error.message.contains("existing_cubes") || error.message.contains("unknown key"),
                "{error}"
            );
        }
        let none = serde_json::to_value(ProjectConfig::default()).unwrap();
        assert!(none.get("existing_cubes").is_none());
    }

    #[test]
    fn unknown_keys_are_named() {
        let top = parse("project_dir: .\nproject_dri: x\n").unwrap_err();
        assert_eq!(top.kind, ErrorKind::BadInput);
        assert!(top.message.contains("unknown key `project_dri`"), "{top}");
        let nested = parse("protected: { schemas: [], tables: [] }\n").unwrap_err();
        assert!(nested.message.contains("unknown key `tables`"), "{nested}");
    }

    #[test]
    fn ignore_globs_are_checked() {
        assert_eq!(
            parse("ignore: [docs/site, legacy_*]\n")
                .unwrap()
                .settings
                .ignore,
            vec!["docs/site", "legacy_*"]
        );
        let error = parse("ignore: ['[']\n").unwrap_err();
        assert_eq!(error.kind, ErrorKind::BadInput);
        assert!(error.message.contains("ignore"), "{error}");
    }

    #[test]
    fn an_oversized_generated_marker_is_rejected() {
        assert!(parse("generated_marker: '-- Generated from {spec}'\n").is_ok());
        let long = "x".repeat(300);
        let error = parse(&format!("generated_marker: '{long}'\n")).unwrap_err();
        assert!(error.message.contains("generated_marker"), "{error}");
    }

    #[test]
    fn bad_weights_are_rejected() {
        assert!(parse("score_weights: { depth: -1 }\n").is_err());
        assert!(parse("score_weights: { depth: .nan }\n").is_err());
    }

    #[test]
    fn bad_metrics_settings_are_rejected() {
        for text in [
            "metrics: { candidate_threshold: 1.5 }\n",
            "metrics: { split_threshold: -0.1 }\n",
            "metrics: { candidate_threshold: .nan }\n",
            "metrics: { candidate_threshold: 0.6, split_threshold: 0.4 }\n",
            "metrics: { abbreviations: { two words: x } }\n",
            "metrics: { abbreviations: { rev: \"\" } }\n",
        ] {
            let error = parse(text).unwrap_err();
            assert_eq!(error.kind, ErrorKind::BadInput, "{text}");
            assert!(error.message.contains("metrics"), "{text}: {error}");
        }
        let unknown = parse("metrics: { threshold: 0.5 }\n").unwrap_err();
        assert!(
            unknown.message.contains("unknown key `threshold`"),
            "{unknown}"
        );
        assert!(parse("metrics: { candidate_threshold: 0, split_threshold: 1 }\n").is_ok());
    }

    #[test]
    fn line_endings_do_not_change_the_hash() {
        let lf = parse("project_dir: a\nschema: b\n").unwrap();
        let crlf = parse("project_dir: a\r\nschema: b\r\n").unwrap();
        assert_eq!(lf.reference.sha256, crlf.reference.sha256);
    }

    #[test]
    fn flags_beat_the_file_and_the_file_beats_the_default() {
        let file = parse("project_dir: from_file\nusage: [a.json]\nschema: s.json\n").unwrap();
        let overrides = ConfigOverrides {
            project_dir: Some("from_flag".into()),
            ..ConfigOverrides::default()
        };
        let r = resolve(Some(&file), &overrides);
        assert_eq!(r.settings.project_dir.as_deref(), Some("from_flag"));
        assert_eq!(r.origins["project_dir"], Origin::Flag);
        assert_eq!(r.origins["schema"], Origin::File);
        assert_eq!(r.origins["usage"], Origin::File);
        assert_eq!(r.origins["compiled"], Origin::Default);
        assert_eq!(r.origins["tag_groups"], Origin::Default);
    }

    #[test]
    fn config_ref_is_spliced_after_the_version() {
        let reference = ConfigRef {
            path: "kumosql.yaml".into(),
            sha256: "ab".into(),
        };
        let doc = Envelope::new(
            Command::Config,
            ConfigOutput {
                settings: ProjectConfig::default(),
                origins: None,
            },
        );
        for pretty in [false, true] {
            let out = Output {
                stdout: crate::render(&doc, pretty),
                stderr: None,
                exit_code: 0,
            };
            let text = attach_config_ref(out, &reference, pretty).stdout;
            let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(parsed["config"]["path"], "kumosql.yaml");
            let schema_at = text.find("\"schema\"").unwrap();
            let version_at = text.find("\"kumosql_version\"").unwrap();
            let config_at = text.find("\"config\"").unwrap();
            let settings_at = text.find("\"settings\"").unwrap();
            assert!(schema_at < version_at && version_at < config_at && config_at < settings_at);
        }
    }

    #[test]
    fn malloy_ignore_parses_validates_and_omits_when_empty() {
        let loaded = parse("malloy_ignore: [\"comparison/**\", \"scratch/*.malloy\"]\n").unwrap();
        assert_eq!(
            loaded.settings.malloy_ignore,
            vec!["comparison/**", "scratch/*.malloy"]
        );
        let resolved = resolve(Some(&loaded), &ConfigOverrides::default());
        assert_eq!(resolved.origins["malloy_ignore"], Origin::File);
        let empty = serde_json::to_value(ProjectConfig::default()).unwrap();
        assert!(empty.get("malloy_ignore").is_none());
        let err = parse("malloy_ignore: [\"[bad\"]\n").unwrap_err();
        assert!(err.message.contains("malloy_ignore"), "{err}");
    }

    #[test]
    fn semantic_config_parses_validates_and_merges_ignore_globs() {
        let loaded = parse(
            r#"
malloy_ignore: ["comparison/**"]
semantic:
  models: semantic/models
  output_specs: [semantic/specs]
  contracts: [semantic/contracts]
  catalog: semantic/catalog
  logical_tables: [semantic/sources]
  ignore: ["comparison/**", "scratch/*.malloy"]
"#,
        )
        .unwrap();
        let sem = loaded.settings.semantic.as_ref().unwrap();
        assert_eq!(sem.models.as_deref(), Some("semantic/models"));
        assert_eq!(sem.output_specs, vec!["semantic/specs"]);
        assert_eq!(sem.contracts, vec!["semantic/contracts"]);
        assert_eq!(sem.catalog.as_deref(), Some("semantic/catalog"));
        assert_eq!(sem.logical_tables, vec!["semantic/sources"]);
        let paths = loaded.semantic_paths();
        assert_eq!(
            paths.logical_tables,
            vec![loaded.resolve_path("semantic/sources")]
        );
        // a given list replaces the file's whole list
        let given = resolve_semantic(
            Some(&loaded),
            &SemanticOverrides {
                logical_tables: vec![PathBuf::from("elsewhere/names.yaml")],
                ..SemanticOverrides::default()
            },
        );
        assert_eq!(
            given.logical_tables,
            vec![PathBuf::from("elsewhere/names.yaml")]
        );
        assert!(!SemanticPaths {
            logical_tables: vec![PathBuf::from("names")],
            ..SemanticPaths::default()
        }
        .is_empty());
        assert!(parse("semantic:\n  logical_tables: [\"\"]\n")
            .unwrap_err()
            .message
            .contains("semantic.logical_tables"));
        assert_eq!(
            loaded.settings.effective_malloy_ignore(),
            vec!["comparison/**", "scratch/*.malloy"]
        );
        let resolved = resolve(Some(&loaded), &ConfigOverrides::default());
        assert_eq!(resolved.origins["semantic"], Origin::File);

        let empty = serde_json::to_value(ProjectConfig::default()).unwrap();
        assert!(empty.get("semantic").is_none());

        assert!(parse("semantic:\n  ignore: [\"[bad\"]\n")
            .unwrap_err()
            .message
            .contains("semantic.ignore"));
        assert!(parse("semantic:\n  models: \"\"\n")
            .unwrap_err()
            .message
            .contains("semantic.models"));
        assert!(parse("semantic:\n  unknown_key: true\n")
            .unwrap_err()
            .message
            .contains("unknown key"));
    }
}
