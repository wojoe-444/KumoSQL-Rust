//! Locating the project under a given folder, for every command that loads one.
//!
//! [`load_project_with`] is the one loader the commands share. It finds the Dataform project under
//! the folder it is given ([`kumosql_pipeline::project_discovery`]), skips `node_modules`, hidden
//! folders and the configured `ignore` globs, and records where the project was found and what
//! was skipped. [`run_with_options`](crate::run_with_options) adds that record to the document as
//! a `project` member (`projects` for a command that reads several folders).
//!
//! Library callers that need the same discovery without a command (for example to compare a
//! `--project-dir` subfolder of a repository) call [`find_project`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;

use kumosql_pipeline::analysis_cache::AnalysisCache;
use kumosql_pipeline::known_lineage::AttachedTable;
use kumosql_pipeline::loader::{load_sqlx_project_ignoring, LoadOptions};
use kumosql_pipeline::project_discovery::{DiscoveryError, IgnoreRules, IgnoredFolder};
use kumosql_pipeline::view_definitions::{with_saved_views, SavedViews};
use kumosql_pipeline::{Pipeline, SchemaFile};
use serde::Serialize;

use crate::{display_name, require_dir, CliError, ErrorKind};

pub use kumosql_pipeline::project_discovery::{discover_project, Discovery};

/// One ignored folder in a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IgnoredEntry {
    /// Relative to the folder the command was given, forward slashes.
    pub path: String,
    /// `node_modules`, `hidden folder`, `ignore pattern "<glob>"` or `unreadable: <kind>`.
    pub reason: String,
}

/// The folders left out of a project scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IgnoredFolders {
    pub count: usize,
    pub folders: Vec<IgnoredEntry>,
}

/// The `project` member of a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectLocation {
    /// The folder that held the project, relative to the given folder (`.` for the folder itself).
    pub folder: String,
    /// What was skipped, under the given folder.
    pub ignored: IgnoredFolders,
}

/// Settings of one run that reach the project scan.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunOptions {
    /// Extra ignore globs (`ignore:` of `kumosql.yaml`), relative to the given project folder.
    pub ignore: Vec<String>,
    /// Malloy file ignore globs (`malloy_ignore:` of `kumosql.yaml`), relative to the models folder.
    pub malloy_ignore: Vec<String>,
    /// The comment that marks a generated file (`generated_marker` of `kumosql.yaml`); `None` is
    /// the default marker (see [`kumosql_pipeline::generated_files`]).
    pub generated_marker: Option<String>,
    /// How many header lines are searched for the marker (`generated_header_lines` of
    /// `kumosql.yaml`); `None` is the default (see [`kumosql_pipeline::generated_files`]).
    pub generated_header_lines: Option<usize>,
    /// The analysis cache of this run ([`kumosql_pipeline::analysis_cache`]); `None` (the default)
    /// reads and writes no cache. The caller keeps its own handle to read the hit and miss counts
    /// ([`AnalysisCache::stats`](kumosql_pipeline::analysis_cache::AnalysisCache::stats)) after the
    /// run.
    pub cache: Option<std::sync::Arc<AnalysisCache>>,
    /// The semantic-layer paths of the run (`semantic:` of `kumosql.yaml`, see
    /// [`crate::resolve_semantic`]): the defaults of the semantic tools of `mcp call`.
    pub semantic: crate::SemanticPaths,
    /// Scalar SQL functions defined outside the project (`--functions`, `functions:` of
    /// `kumosql.yaml`): `.sql` files or folders with their `CREATE FUNCTION` statements, or
    /// `INFORMATION_SCHEMA.ROUTINES` exports. Every project the run loads traces calls of them
    /// through their bodies.
    pub functions: Vec<std::path::PathBuf>,
    /// Definitions of views that the project does not define (`--views`, `views:` of
    /// `kumosql.yaml`): `.sql` files or folders with their `CREATE VIEW` statements, or
    /// `INFORMATION_SCHEMA.VIEWS` exports. The commands that trace columns through a project read
    /// them (see [`kumosql_pipeline::view_definitions::with_saved_views`]); the others do not.
    pub views: Vec<std::path::PathBuf>,
    /// Column lineage that the caller states for tables whose code KumoSQL cannot read
    /// (`--known-lineage`, `known_lineage:` of `kumosql.yaml`; see
    /// [`kumosql_pipeline::known_lineage`]). `lineage`, `impact`, `unused-columns`,
    /// `schema-change`, `change-report`, `ci-check` and `mcp call` read it, and list what they used
    /// in `known_lineage`; the others do not.
    pub known_lineage: Vec<std::path::PathBuf>,
    /// How metrics are compared (`metrics:` of `kumosql.yaml`): `change-report` reads it. The
    /// metric commands take theirs in their request.
    pub metrics: crate::MetricsConfig,
    /// Stop each proof attempt after this many seconds (`--timeout-seconds`), above 0 and at most
    /// 3600. It reaches every proof of the run that its request gives no limit of its own. A proof
    /// that is cut short is an unknown, never a verdict. `None`: no limit but the fixed ones of
    /// some commands.
    pub proof_timeout_seconds: Option<crate::FloatArg>,
    /// The moment `--contracts` are judged at, as a Unix timestamp in seconds (`--now`), for the
    /// commands whose request has no such field. A contract with an `expires_at` is used only when
    /// this is given and is before it.
    pub contracts_now: Option<i64>,
    /// The project whose columns, types, keys and `NOT NULL` columns the proof commands use
    /// (`--project`): `prove`, `query-containment`, `difference`, `rewrite`, `optimize`,
    /// `canonicalize`, `simplify-fd`, `sample-check`, `sample-data`, `prove-backend` and
    /// `contracts-withdraw`. The other commands do not read it.
    pub proof_project: Option<crate::ProofProject>,
}

impl RunOptions {
    /// The settings of `config` that reach a run: `ignore`, `malloy_ignore` and
    /// `semantic.ignore`, `generated_marker`, `generated_header_lines`, `functions`, `views`,
    /// `known_lineage`, `metrics` and the `semantic:` paths.
    /// No cache (pass one with [`RunOptions::cache`]).
    pub fn from_config(config: &crate::LoadedConfig) -> RunOptions {
        RunOptions {
            ignore: config.settings.ignore.clone(),
            malloy_ignore: config.settings.effective_malloy_ignore(),
            generated_marker: config.settings.generated_marker.clone(),
            generated_header_lines: config.settings.generated_header_lines,
            cache: None,
            semantic: config.semantic_paths(),
            functions: config.function_paths(),
            views: config.view_paths(),
            known_lineage: config.known_lineage_paths(),
            metrics: config.settings.metrics.clone(),
            proof_timeout_seconds: None,
            contracts_now: None,
            proof_project: None,
        }
    }
}

struct Scan {
    ignore: Vec<String>,
    malloy_ignore: Vec<String>,
    generated_marker: Option<String>,
    generated_header_lines: Option<usize>,
    cache: Option<std::sync::Arc<AnalysisCache>>,
    semantic: crate::SemanticPaths,
    functions: Vec<std::path::PathBuf>,
    views: Vec<std::path::PathBuf>,
    known_lineage: Vec<std::path::PathBuf>,
    /// What was attached, by table, for the report of this run.
    lineage_attached: BTreeMap<String, AttachedTable>,
    metrics: crate::MetricsConfig,
    contracts_now: Option<i64>,
    proof_project: Option<crate::ProofProject>,
    unused_contracts: std::collections::BTreeSet<crate::UnusedContract>,
    /// By usage file, so that a file read twice counts once.
    usage_skipped: BTreeMap<std::path::PathBuf, BTreeMap<String, usize>>,
    loaded: Vec<ProjectLocation>,
}

thread_local! {
    static SCAN: RefCell<Option<Scan>> = const { RefCell::new(None) };
}

pub(crate) fn begin(options: &RunOptions) {
    SCAN.with(|s| {
        *s.borrow_mut() = Some(Scan {
            ignore: options.ignore.clone(),
            malloy_ignore: options.malloy_ignore.clone(),
            generated_marker: options.generated_marker.clone(),
            generated_header_lines: options.generated_header_lines,
            cache: options.cache.clone(),
            semantic: options.semantic.clone(),
            functions: options.functions.clone(),
            views: options.views.clone(),
            known_lineage: options.known_lineage.clone(),
            lineage_attached: Default::default(),
            metrics: options.metrics.clone(),
            contracts_now: options.contracts_now,
            proof_project: options.proof_project.clone(),
            unused_contracts: Default::default(),
            usage_skipped: Default::default(),
            loaded: Vec::new(),
        });
    });
}

/// The project of this run's proofs ([`RunOptions::proof_project`]).
pub(crate) fn configured_proof_project() -> Option<crate::ProofProject> {
    SCAN.with(|s| s.borrow().as_ref().and_then(|s| s.proof_project.clone()))
}

/// The moment this run judges contracts at.
pub(crate) fn contracts_now() -> Option<i64> {
    SCAN.with(|s| s.borrow().as_ref().and_then(|s| s.contracts_now))
}

/// Keep the contracts that this run left out for its report.
pub(crate) fn note_unused(contracts: Vec<crate::UnusedContract>) {
    SCAN.with(|s| {
        if let Some(scan) = s.borrow_mut().as_mut() {
            scan.unused_contracts.extend(contracts);
        }
    });
}

/// Keep the rows of a usage file that were left out, by reason, for the report of this run.
pub(crate) fn note_usage_skipped(path: &Path, skipped: &BTreeMap<String, usize>) {
    if skipped.is_empty() {
        return;
    }
    SCAN.with(|s| {
        if let Some(scan) = s.borrow_mut().as_mut() {
            scan.usage_skipped
                .insert(path.to_path_buf(), skipped.clone());
        }
    });
}

/// Print the rows of the usage files that this run left out as `usage_rows_skipped`. Call it
/// before [`finish`].
pub(crate) fn attach_usage_skipped(output: crate::Output, pretty: bool) -> crate::Output {
    let files = SCAN.with(|s| {
        let mut scan = s.borrow_mut();
        scan.as_mut()
            .map(|s| std::mem::take(&mut s.usage_skipped))
            .unwrap_or_default()
    });
    let mut total: BTreeMap<String, usize> = BTreeMap::new();
    for (reason, count) in files.into_values().flatten() {
        *total.entry(reason).or_default() += count;
    }
    if total.is_empty() {
        return output;
    }
    crate::config::splice_member(output, "usage_rows_skipped", &total, pretty)
}

/// Print the contracts that this run left out as `unused_contracts`. Call it before [`finish`].
pub(crate) fn attach_unused(output: crate::Output, pretty: bool) -> crate::Output {
    let unused = SCAN.with(|s| {
        let mut scan = s.borrow_mut();
        let unused = scan
            .as_mut()
            .map(|s| std::mem::take(&mut s.unused_contracts));
        unused.unwrap_or_default()
    });
    if unused.is_empty() {
        return output;
    }
    crate::config::splice_member(output, "unused_contracts", &unused, pretty)
}

/// The projects loaded since [`begin`], in load order, without repeats.
pub(crate) fn finish() -> Vec<ProjectLocation> {
    let scan = SCAN.with(|s| s.borrow_mut().take());
    let mut seen: Vec<ProjectLocation> = Vec::new();
    for location in scan.map(|s| s.loaded).unwrap_or_default() {
        if !seen.contains(&location) {
            seen.push(location);
        }
    }
    seen
}

/// The configured generated-file marker of this run (`None`: the default marker).
pub(crate) fn configured_generated_marker() -> Option<String> {
    SCAN.with(|s| s.borrow().as_ref().and_then(|s| s.generated_marker.clone()))
}

/// The analysis cache of this run, if it has one.
/// The configured number of generated-file header lines of this run (`None`: the default).
pub(crate) fn configured_generated_header_lines() -> Option<usize> {
    SCAN.with(|s| s.borrow().as_ref().and_then(|s| s.generated_header_lines))
}

pub(crate) fn configured_cache() -> Option<std::sync::Arc<AnalysisCache>> {
    SCAN.with(|s| s.borrow().as_ref().and_then(|s| s.cache.clone()))
}

pub(crate) fn configured_ignore() -> Vec<String> {
    SCAN.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| s.ignore.clone())
            .unwrap_or_default()
    })
}

/// The semantic-layer paths of this run (empty when it has none).
pub(crate) fn configured_semantic() -> crate::SemanticPaths {
    SCAN.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| s.semantic.clone())
            .unwrap_or_default()
    })
}

/// Add the scalar functions of this run ([`RunOptions::functions`]) to a loaded project.
pub(crate) fn add_functions(pipeline: &mut Pipeline) -> Result<(), CliError> {
    let paths = configured_functions();
    for text in crate::script_lineage::load_functions(&paths)? {
        pipeline.add_function_definitions(text);
    }
    Ok(())
}

pub(crate) fn configured_functions() -> Vec<std::path::PathBuf> {
    SCAN.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| s.functions.clone())
            .unwrap_or_default()
    })
}

/// The view definitions of this run ([`RunOptions::views`]).
pub(crate) fn load_views() -> Result<SavedViews, CliError> {
    crate::script_lineage::load_views(&configured_views())
}

/// Add the views of this run that belong to a loaded project, after its jobs.
pub(crate) fn add_views(pipeline: &mut Pipeline) -> Result<(), CliError> {
    let views = load_views()?;
    if !views.is_empty() {
        *pipeline = with_saved_views(pipeline, &views);
    }
    Ok(())
}

pub(crate) fn configured_views() -> Vec<std::path::PathBuf> {
    SCAN.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| s.views.clone())
            .unwrap_or_default()
    })
}

/// Add the stated lineage of this run ([`RunOptions::known_lineage`]) to a loaded project, after
/// its jobs and views, and keep what was attached for the report.
pub(crate) fn add_known_lineage(pipeline: &mut Pipeline) -> Result<(), CliError> {
    let known = crate::script_lineage::load_known_lineage(&configured_known_lineage())?;
    let attached = kumosql_pipeline::known_lineage::attach(pipeline, &known)
        .map_err(|why| CliError::new(ErrorKind::BadInput, format!("--known-lineage {why}")))?;
    SCAN.with(|s| {
        if let Some(scan) = s.borrow_mut().as_mut() {
            for table in attached {
                // a comparison attaches to both snapshots: either one may hold the table
                scan.lineage_attached
                    .entry(table.table.clone())
                    .and_modify(|seen| {
                        seen.in_project |= table.in_project;
                        seen.read |= table.read;
                    })
                    .or_insert(table);
            }
        }
    });
    Ok(())
}

pub(crate) fn configured_known_lineage() -> Vec<std::path::PathBuf> {
    SCAN.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| s.known_lineage.clone())
            .unwrap_or_default()
    })
}

/// Print the tables whose lineage the caller stated as `known_lineage`. Call it before [`finish`].
pub(crate) fn attach_known_lineage(output: crate::Output, pretty: bool) -> crate::Output {
    let attached: Vec<AttachedTable> = SCAN.with(|s| {
        let mut scan = s.borrow_mut();
        scan.as_mut()
            .map(|s| std::mem::take(&mut s.lineage_attached))
            .unwrap_or_default()
            .into_values()
            .collect()
    });
    if attached.is_empty() {
        return output;
    }
    crate::config::splice_member(output, "known_lineage", &attached, pretty)
}

/// The `metrics:` section of this run ([`RunOptions::metrics`]).
pub(crate) fn configured_metrics() -> crate::MetricsConfig {
    SCAN.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| s.metrics.clone())
            .unwrap_or_default()
    })
}

pub(crate) fn configured_malloy_ignore() -> Vec<String> {
    SCAN.with(|s| {
        s.borrow()
            .as_ref()
            .map(|s| s.malloy_ignore.clone())
            .unwrap_or_default()
    })
}

pub(crate) fn record(location: ProjectLocation) {
    SCAN.with(|s| {
        if let Some(scan) = s.borrow_mut().as_mut() {
            scan.loaded.push(location);
        }
    });
}

/// An error document for a discovery failure: it names the path (relative to the given folder)
/// and the OS error kind, never an absolute path or file text.
pub fn discovery_error(error: &DiscoveryError) -> CliError {
    let kind = match error {
        DiscoveryError::Unreadable { .. } => ErrorKind::NotReadable,
        DiscoveryError::Ambiguous { .. } | DiscoveryError::BadGlob(_) => ErrorKind::BadInput,
    };
    CliError::new(kind, error.to_string())
}

/// Find the Dataform project under `root` (see
/// [`kumosql_pipeline::project_discovery`] for the rules): its folder relative to `root` and the
/// folders skipped. `ignore` adds globs to the default skips.
pub fn find_project(root: &Path, ignore: &[String]) -> Result<Discovery, CliError> {
    require_dir(root, "project folder")?;
    discover_project(root, ignore).map_err(|e| discovery_error(&e))
}

pub(crate) fn entries(mut folders: Vec<IgnoredFolder>) -> IgnoredFolders {
    folders.sort();
    folders.dedup();
    IgnoredFolders {
        count: folders.len(),
        folders: folders
            .into_iter()
            .map(|f| IgnoredEntry {
                path: f.path,
                reason: f.reason,
            })
            .collect(),
    }
}

/// Load the project under `project_dir`: find it, skip what is ignored, record both.
///
/// `compiled` is an optional compiled Dataform graph (`--compiled`): its SQL, targets,
/// dependencies and declarations are the truth, and the project folder keeps supplying the
/// `.sqlx` paths and whatever the graph does not list.
pub(crate) fn load_project_with(
    project_dir: &Path,
    schema: Option<&SchemaFile>,
    compiled: Option<&Path>,
) -> Result<Pipeline, CliError> {
    load_project_located(project_dir, schema, compiled).map(|(pipeline, _)| pipeline)
}

/// [`load_project_with`], with the views of this run ([`add_views`]).
pub(crate) fn load_project_and_views(
    project_dir: &Path,
    schema: Option<&SchemaFile>,
    compiled: Option<&Path>,
) -> Result<Pipeline, CliError> {
    let mut pipeline = load_project_with(project_dir, schema, compiled)?;
    add_views(&mut pipeline)?;
    Ok(pipeline)
}

/// [`load_project_with`] also returning the folder the project was found in.
pub(crate) fn load_project_located(
    project_dir: &Path,
    schema: Option<&SchemaFile>,
    compiled: Option<&Path>,
) -> Result<(Pipeline, std::path::PathBuf), CliError> {
    let ignore = configured_ignore();
    let found = find_project(project_dir, &ignore)?;
    let rules = IgnoreRules::new(&ignore)
        .map_err(|m| CliError::new(ErrorKind::BadInput, m))?
        .under(&found.folder);
    let folder = if found.folder.is_empty() {
        project_dir.to_path_buf()
    } else {
        project_dir.join(&found.folder)
    };
    let mut options = LoadOptions::with_schema(schema.map(SchemaFile::to_source_schema));
    options.generated_marker = configured_generated_marker();
    options.generated_header_lines = configured_generated_header_lines();
    options.cache = configured_cache();
    if let Some(cache) = &options.cache {
        // the cache holds script text and column names: it never goes into the project it reads
        if kumosql_pipeline::analysis_cache::is_inside(cache.dir(), project_dir) {
            return Err(CliError::new(
                ErrorKind::BadArguments,
                "the cache folder is inside the project folder; give a folder outside it with --cache-dir, or use --no-cache",
            ));
        }
    }
    if let Some(graph) = compiled {
        options.compiled_graph = Some(crate::read_compiled_input(graph)?);
    }
    let (mut pipeline, skipped) =
        load_sqlx_project_ignoring(&folder, &options, &rules).map_err(|error| {
            let detail = match error {
                kumosql_pipeline::error::PipelineError::Load(message) => format!(": {message}"),
                _ => String::new(),
            };
            CliError::new(
                ErrorKind::NotReadable,
                format!(
                    "the project folder {} could not be read{detail}",
                    if found.folder.is_empty() {
                        display_name(project_dir)
                    } else {
                        format!("{}/{}", display_name(project_dir), found.folder)
                    }
                ),
            )
        })?;
    add_functions(&mut pipeline)?;
    let mut all = found.ignored.clone();
    all.extend(skipped);
    record(ProjectLocation {
        folder: found.label(),
        ignored: entries(all),
    });
    Ok((pipeline, folder))
}

/// Add `project` (one folder read) or `projects` (several) after `kumosql_version`.
pub(crate) fn attach(
    output: crate::Output,
    locations: &[ProjectLocation],
    pretty: bool,
) -> crate::Output {
    match locations {
        [] => output,
        [one] => crate::config::splice_member(output, "project", one, pretty),
        many => crate::config::splice_member(output, "projects", &many, pretty),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{run_with_options, Request};
    use serde_json::Value;
    use std::path::PathBuf;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Tree {
            let dir = std::env::temp_dir().join(format!(
                "kumosql-project-scan-{name}-{}",
                std::process::id()
            ));
            let _ = kumosql_pipeline::fs_paths::remove_dir_all(&dir);
            kumosql_pipeline::fs_paths::create_dir_all(&dir).unwrap();
            Tree(dir)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            kumosql_pipeline::fs_paths::create_dir_all(path.parent().unwrap()).unwrap();
            kumosql_pipeline::fs_paths::write(path, text).unwrap();
        }

        fn actions(&self, ignore: &[&str]) -> (i32, Value) {
            let request = Request::Actions {
                project_dir: self.0.clone(),
                schema: None,
                compiled: None,
            };
            let options = RunOptions {
                ignore: ignore.iter().map(|s| s.to_string()).collect(),
                ..RunOptions::default()
            };
            let out = run_with_options(&request, false, None, &options);
            (out.exit_code, serde_json::from_str(&out.stdout).unwrap())
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = kumosql_pipeline::fs_paths::remove_dir_all(&self.0);
        }
    }

    fn repo(name: &str) -> Tree {
        let tree = Tree::new(name);
        tree.write("analytics/workflow_settings.yaml", "defaultDataset: shop\n");
        tree.write(
            "analytics/definitions/fct_sales.sqlx",
            "config { type: \"table\" }\nselect 1 as id\n",
        );
        tree.write("node_modules/pkg/definitions/x.sqlx", "select 1");
        tree.write(".github/workflows/ci.yaml", "name: ci");
        tree.write("docs/site/index.html", "<html>");
        tree
    }

    #[test]
    fn a_repository_root_reports_the_nested_project_and_the_ignored_folders() {
        let tree = repo("nested");
        let (code, doc) = tree.actions(&["docs/site"]);
        assert_eq!(code, 0, "{doc}");
        assert_eq!(doc["project"]["folder"], "analytics");
        let ignored = &doc["project"]["ignored"];
        assert_eq!(ignored["count"], 3);
        let listed: Vec<(&str, &str)> = ignored["folders"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["path"].as_str().unwrap(), f["reason"].as_str().unwrap()))
            .collect();
        assert_eq!(
            listed,
            vec![
                (".github", "hidden folder"),
                ("docs/site", "ignore pattern \"docs/site\""),
                ("node_modules", "node_modules"),
            ]
        );
        assert_eq!(doc["actions"][0]["name"], "fct_sales");
        assert!(doc.get("projects").is_none());
    }

    #[test]
    fn ignored_folders_inside_the_project_are_listed_with_the_folder_prefix() {
        let tree = repo("inside");
        tree.write("analytics/node_modules/z/a.js", "x");
        tree.write("analytics/generated/definitions/g.sqlx", "select 1");
        let (_, doc) = tree.actions(&["generated"]);
        let paths: Vec<&str> = doc["project"]["ignored"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"analytics/node_modules"), "{paths:?}");
        assert!(paths.contains(&"analytics/generated"), "{paths:?}");
        let names: Vec<&str> = doc["actions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["file"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["definitions/fct_sales.sqlx"]);
    }

    #[test]
    fn actions_list_generated_files_with_the_configured_marker() {
        let tree = Tree::new("generated");
        tree.write("workflow_settings.yaml", "defaultDataset: shop\n");
        tree.write(
            "definitions/fct_sales.sqlx",
            "-- Generated from specs/sales.yaml. Do not edit.\nconfig { type: \"table\" }\nselect 1 as id\n",
        );
        tree.write(
            "definitions/dim_shop.sqlx",
            "// made by gen: specs/shop.yaml\nconfig { type: \"table\" }\nselect 1 as id\n",
        );
        tree.write(
            "definitions/hand_written.sqlx",
            "config { type: \"table\" }\nselect 1 as id\n",
        );
        let request = Request::Actions {
            project_dir: tree.0.clone(),
            schema: None,
            compiled: None,
        };
        let run = |marker: Option<&str>| -> Value {
            let options = RunOptions {
                generated_marker: marker.map(str::to_string),
                ..RunOptions::default()
            };
            let out = run_with_options(&request, false, None, &options);
            assert_eq!(out.exit_code, 0, "{}", out.stdout);
            serde_json::from_str(&out.stdout).unwrap()
        };
        let default = run(None);
        let listed = default["generated_files"].as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["file"], "definitions/fct_sales.sqlx");
        assert_eq!(listed[0]["spec"], "specs/sales.yaml");
        assert_eq!(listed[0]["action"], "shop.fct_sales");
        assert_eq!(listed[0]["reasons"], serde_json::json!([]));
        let custom = run(Some("// made by gen: {spec}"));
        assert_eq!(
            custom["generated_files"][0]["file"],
            "definitions/dim_shop.sqlx"
        );
        assert_eq!(custom["generated_files"][0]["spec"], "specs/shop.yaml");
        // nothing marked: the member is absent
        let none = run(Some("-- never present {spec}"));
        assert!(none.get("generated_files").is_none());
    }

    #[test]
    fn reduce_leaves_a_generated_file_alone_unless_asked() {
        let tree = Tree::new("generated-reduce");
        tree.write("workflow_settings.yaml", "defaultDataset: shop\n");
        tree.write(
            "definitions/orders.sqlx",
            "config { type: \"declaration\", schema: \"raw\", name: \"orders\" }\n",
        );
        tree.write(
            "definitions/fct_sales.sqlx",
            "config { type: \"table\" }\nselect id from ${ref(\"orders\")}\n",
        );
        tree.write(
            "definitions/old_copy.sqlx",
            "-- Generated from specs/copy.yaml. Do not edit.\nconfig { type: \"table\" }\nselect id from ${ref(\"orders\")}\n",
        );
        let reduce = |include_generated: bool| -> Value {
            let request = Request::Reduce {
                project_dir: tree.0.clone(),
                compiled: None,
                keep: vec!["fct_sales".into()],
                keep_assertions: false,
                strict: false,
                no_rewrite: true,
                no_factor: true,
                new_table_type: "view".into(),
                max_seconds: None,
                timeout_seconds: None,
                work_budget: None,
                max_attempts: None,
                max_sql_bytes: None,
                resume: None,
                proof_cache: None,
                include_generated,
                keep_args: Default::default(),
                admission: Default::default(),
                schema: None,
            };
            let out = run_with_options(&request, false, None, &RunOptions::default());
            assert_eq!(out.exit_code, 0, "{}", out.stdout);
            serde_json::from_str(&out.stdout).unwrap()
        };
        let files = |doc: &Value| -> Vec<String> {
            doc["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| {
                    format!(
                        "{} {}",
                        f["action"].as_str().unwrap(),
                        f["path"].as_str().unwrap()
                    )
                })
                .collect()
        };
        let default = reduce(false);
        assert!(
            !files(&default).iter().any(|f| f.ends_with("old_copy.sqlx")),
            "{default}"
        );
        assert_eq!(default["generated"][0]["spec"], "specs/copy.yaml");
        assert_eq!(default["generated"][0]["edited"], false);
        let asked = reduce(true);
        assert!(
            files(&asked).contains(&"delete definitions/old_copy.sqlx".to_string()),
            "{asked}"
        );
        assert_eq!(asked["generated"][0]["edited"], true);
    }

    #[test]
    fn a_project_at_the_given_folder_is_reported_as_dot() {
        let tree = Tree::new("root");
        tree.write("definitions/a.sqlx", "config { type: \"table\" }\nselect 1");
        let (code, doc) = tree.actions(&[]);
        assert_eq!(code, 0);
        assert_eq!(doc["project"]["folder"], ".");
        assert_eq!(doc["project"]["ignored"]["count"], 0);
    }

    #[test]
    fn several_projects_are_an_error_that_lists_them() {
        let tree = repo("several");
        tree.write("other/dataform.json", "{}");
        let (code, doc) = tree.actions(&[]);
        assert_eq!(code, 2);
        assert_eq!(doc["schema"], "kumosql/error/v1");
        assert_eq!(doc["error"]["kind"], "bad_input");
        let message = doc["error"]["message"].as_str().unwrap();
        assert!(message.contains("analytics, other"), "{message}");
        // The ignore glob settles it.
        let (code, doc) = tree.actions(&["other"]);
        assert_eq!(code, 0, "{doc}");
        assert_eq!(doc["project"]["folder"], "analytics");
    }

    fn assert_names_path(doc: &Value, path: &str, tree: &Tree) {
        assert_eq!(doc["schema"], "kumosql/error/v1", "{doc}");
        assert_eq!(doc["error"]["kind"], "not_readable", "{doc}");
        let message = doc["error"]["message"].as_str().unwrap();
        assert!(message.contains(path), "{message}");
        let root = tree.0.to_string_lossy().replace('\\', "/");
        assert!(!message.replace('\\', "/").contains(&root), "{message}");
        assert!(message.contains("cannot read"), "{message}");
    }

    #[test]
    fn an_unreadable_settings_file_names_its_path() {
        let tree = repo("unreadable");
        // Where a permission cannot be taken away, a folder in place of the file cannot be read.
        kumosql_pipeline::fs_paths::create_dir_all(tree.0.join("analytics/dataform.json")).unwrap();
        let (code, doc) = tree.actions(&[]);
        assert_eq!(code, 2);
        assert_names_path(&doc, "analytics/dataform.json", &tree);
        assert!(doc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is a directory"));
    }

    #[test]
    fn an_unreadable_file_at_the_given_folder_is_named_relative_to_it() {
        let tree = Tree::new("rootfile");
        tree.write("definitions/a.sqlx", "select 1");
        kumosql_pipeline::fs_paths::create_dir_all(tree.0.join("workflow_settings.yaml")).unwrap();
        let (code, doc) = tree.actions(&[]);
        assert_eq!(code, 2);
        assert_names_path(&doc, "workflow_settings.yaml", &tree);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_read_permission_names_its_path_and_permission_denied() {
        use std::os::unix::fs::PermissionsExt;
        let tree = repo("chmod");
        let file = tree.0.join("analytics/workflow_settings.yaml");
        kumosql_pipeline::fs_paths::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
            .unwrap();
        if kumosql_pipeline::fs_paths::open_file(&file).is_ok() {
            // Running as a user that ignores permissions (root): nothing to check.
            return;
        }
        let (code, doc) = tree.actions(&[]);
        assert_eq!(code, 2);
        assert_names_path(&doc, "analytics/workflow_settings.yaml", &tree);
        assert!(doc["error"]["message"]
            .as_str()
            .unwrap()
            .contains("permission denied"));
    }

    #[cfg(unix)]
    #[test]
    fn an_unlistable_folder_is_listed_as_ignored_not_hidden() {
        use std::os::unix::fs::PermissionsExt;
        let tree = repo("nolist");
        let dir = tree.0.join("private");
        kumosql_pipeline::fs_paths::create_dir_all(&dir).unwrap();
        kumosql_pipeline::fs_paths::set_permissions(&dir, std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let listable = kumosql_pipeline::fs_paths::read_dir(&dir).is_ok();
        let (code, doc) = tree.actions(&[]);
        kumosql_pipeline::fs_paths::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
            .unwrap();
        if listable {
            return;
        }
        assert_eq!(code, 0, "{doc}");
        let entry = doc["project"]["ignored"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == "private")
            .expect("the folder is listed")
            .clone();
        assert_eq!(entry["reason"], "unreadable: permission denied");
    }

    #[test]
    fn a_bad_glob_is_an_input_error() {
        let tree = repo("badglob");
        let (code, doc) = tree.actions(&["["]);
        assert_eq!(code, 2);
        assert_eq!(doc["error"]["kind"], "bad_input");
    }

    #[test]
    fn several_folders_read_by_one_command_are_listed_as_projects() {
        let one = ProjectLocation {
            folder: "a".into(),
            ignored: IgnoredFolders {
                count: 0,
                folders: vec![],
            },
        };
        let two = ProjectLocation {
            folder: "b".into(),
            ..one.clone()
        };
        let out = crate::Output {
            stdout: "{\"schema\":\"kumosql/impact/v1\",\"kumosql_version\":\"1.0.0\",\"x\":1}"
                .into(),
            stderr: None,
            exit_code: 0,
        };
        let text = attach(out, &[one, two], false).stdout;
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(doc["projects"][1]["folder"], "b");
        assert!(doc.get("project").is_none());
    }

    #[test]
    fn find_project_serves_library_callers() {
        let tree = repo("library");
        let found = find_project(&tree.0, &[]).unwrap();
        assert_eq!(found.folder, "analytics");
        assert_eq!(found.ignored.len(), 2);
        let missing = find_project(&tree.0.join("nope"), &[]).unwrap_err();
        assert_eq!(missing.kind, ErrorKind::NotFound);
    }
}
