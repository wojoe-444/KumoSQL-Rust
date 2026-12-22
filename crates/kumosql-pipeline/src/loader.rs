//! Loading Dataform projects, folders of SQL, compiled graphs and in-memory files into a [`Pipeline`].
//!
//! Mirrors `kumosql.pipeline_loading` and the file checks of `kumosql.live_graph`:
//!
//! * [`load_sqlx_project`] walks a folder (symbolic links and Windows junctions are never followed,
//!   each one is a gap; paths longer than 260 characters work on Windows) and reads it like
//!   [`load_from_files`] reads `{relative path: text}` (uploads, git objects) without touching disk.
//! * Settings come from `workflow_settings.yaml` or `dataform.json`; `.sqlx`, `.sql` and `.js`
//!   (`declare`, `publish`, `assert`, `operate`, `includes/*.js` constants) define the actions.
//! * Two passes: every action is listed first (a `ref()` names an action wherever its config put
//!   it), then each body is resolved ([`crate::templates`]) and masked where it stays computed.
//! * Assertions with no `schema` land in `defaultAssertionDataset` / `assertionSchema`, else the
//!   default dataset; project prefixes and suffixes apply to actions, never to declarations.
//! * [`load_compiled_graph`] reads `dataform compile --json` output (`tables`, `assertions`,
//!   `operations`, `declarations`).
//!
//! Nothing a single file does fails the load: it becomes a diagnostic.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use indexmap::IndexMap;
use kumosql_sql::js::{module_exports, JsValue};
use kumosql_sql::sqlx::{
    is_known_config_key, mask_sqlx, parse_sqlx_config, split_sqlx_sections, sql_comment_spans,
    SqlxConfig, SqlxDependency, SqlxSectionKind,
};
use regex::Regex;
use serde_json::Value;

use crate::assertion_scope::{
    disabled_state, generated_claim, scope_from_compiled, scope_from_config, ConfigPlace,
};
use crate::column_docs::{columns_from_js, compiled_columns, read_include_refs, ColumnBook};
use crate::error::{PipelineError, Result};
use crate::js_project::{read_js, JsAction};
use crate::lineage::LineageLimits;
use crate::outside_code::{
    defines_elsewhere, defining_files, global_name, js_changes_a_module, loops_over_unread,
    required_paths, sqlx_changes_a_module,
};
use crate::pipeline::Pipeline;
use crate::policy_tags::{compiled_policy_tags, policy_tags_from_js};
pub use crate::project_discovery::{IgnoreRules, IgnoredFolder};
use crate::templates::{defuse_comment_templates, render_with, RefLookup};
use crate::types::*;
use crate::warehouse_schema::WarehouseSchema;
pub use crate::warehouse_schema::{
    parse_information_schema_columns_str, read_information_schema_columns,
};
use crate::workflow_configs::{parse_dataform_json, parse_workflow_settings, ProjectSettings};

/// Files a project may hold at most.
pub const MAX_FILES: usize = 20_000;
/// Bytes a project may hold at most.
pub const MAX_TOTAL_BYTES: usize = 256 * 1024 * 1024;
/// Dataform settings files.
pub const CONFIG_FILES: &[&str] = &[
    "workflow_settings.yaml",
    "workflow_settings.yml",
    "dataform.json",
];
/// Suffixes the loaders read.
pub const ALLOWED_SUFFIXES: &[&str] = &[".sqlx", ".sql", ".js"];

/// Options of the loaders.
#[derive(Debug, Clone, Default)]
pub struct LoadOptions {
    /// Declared columns of sources (`--source-schema`).
    pub source_schema: Option<SourceSchema>,
    /// Dataform's own compiled action list (`(target, is_declaration)`), used when JavaScript
    /// declarations could not be read without running the code.
    pub compiled_targets: Option<Vec<(Target, bool)>>,
    /// Column tracing limits (default: [`LineageLimits::from_env`]).
    pub limits: Option<LineageLimits>,
    /// The warehouse's live columns from an `INFORMATION_SCHEMA.COLUMNS` export (see
    /// [`crate::warehouse_schema`]): lineage resolves columns of tables outside the project
    /// against it. Kept on the loaded pipeline ([`Pipeline::warehouse_schema`]).
    pub warehouse_schema: Option<WarehouseSchema>,
    /// The output of `dataform compile --json`, as parsed JSON (see
    /// [`LoadOptions::with_compiled_graph_file`]). When set, the compiled SQL, targets,
    /// dependencies and declarations of an action are the truth and the raw files supply only
    /// the project-relative paths (see [`crate::compiled_input`]).
    pub compiled_graph: Option<Value>,
    /// The comment that marks a generated file (`generated_marker` of `kumosql.yaml`; see
    /// [`crate::generated_files`]). `None` is [`crate::generated_files::DEFAULT_MARKER`]; an
    /// empty string turns detection off.
    pub generated_marker: Option<String>,
    /// How many header lines are searched for the marker (`generated_header_lines` of
    /// `kumosql.yaml`); `None` is [`crate::generated_files::DEFAULT_HEADER_LINES`].
    pub generated_header_lines: Option<usize>,
    /// A cache for the analysis of the loaded pipeline (see [`crate::analysis_cache`]); `None`
    /// (the default) caches nothing and writes nothing.
    pub cache: Option<std::sync::Arc<crate::analysis_cache::AnalysisCache>>,
}

impl LoadOptions {
    /// These options with the compiled graph JSON file at `path` read as the project input.
    pub fn with_compiled_graph_file(mut self, path: &Path) -> Result<Self> {
        self.compiled_graph = Some(crate::compiled_input::read_graph_file(path)?);
        Ok(self)
    }

    pub fn with_schema(source_schema: Option<SourceSchema>) -> Self {
        LoadOptions {
            source_schema,
            ..LoadOptions::default()
        }
    }

    /// These options with a warehouse schema snapshot (see [`crate::warehouse_schema`]).
    pub fn with_warehouse_schema(mut self, schema: WarehouseSchema) -> Self {
        self.warehouse_schema = Some(schema);
        self
    }
}

// ------------------------------------------------------------------------ folders

/// `path` absolute, with Windows' extended-length prefix so paths over 260 characters work.
pub fn extended_path(path: &Path) -> PathBuf {
    kumosql_core::fs_paths::extended_path(path)
}

fn describe_io(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => "permission denied",
        std::io::ErrorKind::NotFound => "file not found or a broken link",
        _ => "file could not be read",
    }
}

fn ends_with_ascii_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.is_char_boundary(s.len() - suffix.len())
        && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// Whether the loaders read a file of this relative path (a SQL, JS or settings file).
pub fn wanted_file(relative: &str) -> bool {
    if ALLOWED_SUFFIXES
        .iter()
        .any(|s| ends_with_ascii_ci(relative, s))
    {
        return true;
    }
    let name = relative.rsplit('/').next().unwrap_or(relative);
    CONFIG_FILES.iter().any(|c| name.eq_ignore_ascii_case(c))
}

/// File contents by relative posix path, with the gaps found reading them.
pub type CollectedFiles = (BTreeMap<String, Vec<u8>>, Vec<PipelineDiagnostic>);

/// Read a project folder into `{relative posix path: bytes}` with the gaps found on the way.
/// Skips `node_modules` and `.git`.
pub fn collect_folder(root: &Path) -> Result<CollectedFiles> {
    collect_folder_with(root, &IgnoreRules::minimal()).map(|(files, gaps, _)| (files, gaps))
}

/// Files, gaps and ignored folders of one folder read.
pub type CollectedWithIgnored = (
    BTreeMap<String, Vec<u8>>,
    Vec<PipelineDiagnostic>,
    Vec<IgnoredFolder>,
);

/// [`collect_folder`] with `rules` deciding which folders are left out; the folders left out are
/// returned (paths relative to the given folder, as the rules' prefix says).
pub fn collect_folder_with(root: &Path, rules: &IgnoreRules) -> Result<CollectedWithIgnored> {
    if !root.is_dir() {
        return Err(PipelineError::Load(
            "project folder was not found or is not a directory".into(),
        ));
    }
    let root = extended_path(root);
    let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let mut files = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut ignored = Vec::new();
    let mut pending_reads: Vec<(String, PathBuf)> = Vec::new();
    let mut total = 0usize;
    let relative_of = |path: &Path| -> String {
        path.strip_prefix(&root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| ".".into())
    };
    let walker = walkdir::WalkDir::new(&root)
        .follow_links(false)
        .sort_by_file_name();
    let mut iter = walker.into_iter();
    while let Some(entry) = iter.next() {
        let entry = match entry {
            Ok(e) => e,
            Err(error) => {
                let label = error.path().map(relative_of).unwrap_or_else(|| ".".into());
                let reason = error
                    .io_error()
                    .map_or("directory could not be listed", describe_io);
                diagnostics.push(PipelineDiagnostic::new(
                    label,
                    "unreadable_directory",
                    format!("{reason}; files inside were not analyzed"),
                ));
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let relative = relative_of(entry.path());
        let linked = entry.path_is_symlink();
        if entry.file_type().is_dir() || (linked && entry.path().is_dir()) {
            if let Some(reason) = rules.reason(&relative, &name) {
                if !rules.is_minimal() {
                    ignored.push(IgnoredFolder {
                        path: rules.prefixed(&relative),
                        reason,
                    });
                }
                iter.skip_current_dir();
                continue;
            }
            let escapes = std::fs::canonicalize(entry.path())
                .map_or(true, |c| !c.starts_with(&canonical_root));
            if linked || escapes {
                diagnostics.push(PipelineDiagnostic::new(
                    relative,
                    "linked_path",
                    "linked directories (symbolic links and junctions) are not read; files inside were not analyzed",
                ));
                if entry.file_type().is_dir() {
                    iter.skip_current_dir();
                }
            }
            continue;
        }
        if !wanted_file(&relative) {
            continue;
        }
        if linked {
            diagnostics.push(PipelineDiagnostic::new(
                relative,
                "linked_path",
                "symbolic links are not read; asset was skipped",
            ));
            continue;
        }
        if let Err(error) = kumosql_core::paths::validate_relative_project_path(&relative) {
            diagnostics.push(PipelineDiagnostic::new(
                relative,
                "path_rejected",
                format!("{error}; asset was skipped"),
            ));
            continue;
        }
        if pending_reads.len() >= MAX_FILES {
            return Err(PipelineError::Load(format!(
                "too many files (limit {MAX_FILES})"
            )));
        }
        pending_reads.push((relative, entry.path().to_path_buf()));
    }
    let read_results = kumosql_core::parallel::par_map_ordered(&pending_reads, 16, |(_, path)| {
        std::fs::read(path)
    });
    for ((relative, _), result) in pending_reads.into_iter().zip(read_results) {
        match result {
            Ok(bytes) => {
                total += bytes.len();
                if total > MAX_TOTAL_BYTES {
                    return Err(PipelineError::Load("project is too large".into()));
                }
                files.insert(relative, bytes);
            }
            Err(error) => diagnostics.push(PipelineDiagnostic::new(
                relative,
                "read_error",
                format!("{}; asset was skipped", describe_io(&error)),
            )),
        }
    }
    ignored.sort();
    Ok((files, diagnostics, ignored))
}

/// Load a Dataform project (`definitions/**`) or a folder of `.sql` files.
pub fn load_sqlx_project(root: &Path, source_schema: Option<SourceSchema>) -> Result<Pipeline> {
    load_sqlx_project_with(root, &LoadOptions::with_schema(source_schema))
}

/// [`load_sqlx_project`] with every option.
pub fn load_sqlx_project_with(root: &Path, options: &LoadOptions) -> Result<Pipeline> {
    load_sqlx_project_ignoring(root, options, &IgnoreRules::minimal()).map(|(pipeline, _)| pipeline)
}

/// [`load_sqlx_project_with`] leaving out the folders `rules` name, which it returns.
pub fn load_sqlx_project_ignoring(
    root: &Path,
    options: &LoadOptions,
    rules: &IgnoreRules,
) -> Result<(Pipeline, Vec<IgnoredFolder>)> {
    let (files, diagnostics, ignored) = collect_folder_with(root, rules)?;
    let entries: Vec<(String, Vec<u8>)> = files.into_iter().collect();
    let decoded = kumosql_core::parallel::par_map_ordered(&entries, 32, |(_, v)| decode_text(v));
    let texts = entries
        .into_iter()
        .zip(decoded)
        .map(|((k, _), text)| (k, text))
        .collect();
    Ok((build(texts, diagnostics, options), ignored))
}

/// Load `{relative path: text}` (an upload) after the checks every load uses: safe relative
/// paths, `.sqlx`/`.sql`/`.js`/settings files only, size limits.
pub fn load_from_files(
    files: &BTreeMap<String, String>,
    source_schema: Option<SourceSchema>,
) -> Result<Pipeline> {
    load_from_files_with(files, &LoadOptions::with_schema(source_schema))
}

/// [`load_from_files`] with every option.
pub fn load_from_files_with(
    files: &BTreeMap<String, String>,
    options: &LoadOptions,
) -> Result<Pipeline> {
    if files.is_empty() {
        return Err(PipelineError::Invalid(
            "files must be a non-empty map of path to text".into(),
        ));
    }
    if files.len() > MAX_FILES {
        return Err(PipelineError::Invalid(format!(
            "too many files (limit {MAX_FILES})"
        )));
    }
    let mut total = 0usize;
    let mut texts = BTreeMap::new();
    for (path, text) in files {
        if path.len() > 1024 || path.contains('\\') {
            return Err(PipelineError::Path("invalid file path".into()));
        }
        kumosql_core::paths::validate_relative_project_path(path)
            .map_err(|_| PipelineError::Path("invalid file path".into()))?;
        if !wanted_file(path) {
            return Err(PipelineError::Invalid(
                "only .sqlx, .sql, .js and Dataform config files are accepted".into(),
            ));
        }
        total += text.len();
        if total > MAX_TOTAL_BYTES {
            return Err(PipelineError::Invalid("project is too large".into()));
        }
        texts.insert(
            path.clone(),
            text.trim_start_matches('\u{feff}').to_string(),
        );
    }
    Ok(build(texts, Vec::new(), options))
}

/// Load raw file bytes (git objects): unsafe paths are skipped as gaps, not failures.
pub fn load_from_bytes(files: BTreeMap<String, Vec<u8>>, options: &LoadOptions) -> Pipeline {
    load_from_bytes_with_gaps(files, Vec::new(), options)
}

/// [`load_from_bytes`] keeping the `diagnostics` the reader found (entries it skipped).
pub fn load_from_bytes_with_gaps(
    files: BTreeMap<String, Vec<u8>>,
    mut diagnostics: Vec<PipelineDiagnostic>,
    options: &LoadOptions,
) -> Pipeline {
    let mut texts = BTreeMap::new();
    for (path, bytes) in files {
        if kumosql_core::paths::validate_relative_project_path(&path).is_err()
            || path.contains('\\')
        {
            diagnostics.push(PipelineDiagnostic::new(
                path,
                "path_rejected",
                "a path that cannot be written safely; asset was skipped",
            ));
            continue;
        }
        if wanted_file(&path) {
            texts.insert(path, decode_text(&bytes));
        }
    }
    build(texts, diagnostics, options)
}

// ------------------------------------------------------------------------ the project

struct Asset {
    /// What `read_sqlx` could already tell was not evaluated (`js` blocks, the config block).
    unread: Vec<String>,
    relative: String,
    kind: ModelKind,
    target: Target,
    config: SqlxConfig,
    body: String,
    pre: Vec<String>,
    post: Vec<String>,
    raw: String,
    docs_label: String,
    scope: AssertionScope,
    origin: TargetOrigin,
}

#[derive(Default)]
struct Project {
    settings: ProjectSettings,
    include_modules: BTreeSet<String>,
    /// The `includes/*.js` helpers, evaluated where they stay inside the safe subset.
    includes: Option<std::sync::Arc<crate::includes_eval::Includes>>,
    diagnostics: Vec<PipelineDiagnostic>,
    models: BTreeMap<String, Model>,
    sources: BTreeMap<String, Target>,
    known: HashMap<String, Vec<Target>>,
    known_targets: HashSet<Target>,
    renamed: HashMap<Target, Target>,
    book: ColumnBook,
    source_keys: BTreeMap<String, Vec<Vec<String>>>,
    source_paths: BTreeMap<String, String>,
    ddl_schema: SourceSchema,
    computed_identities: bool,
    unread_definitions: Vec<String>,
    unread_tables: BTreeMap<String, String>,
    input_digest: String,
    support_digest: String,
    reads_unlisted_files: bool,
    incomplete_js: bool,
    /// `(reader, table, function)` for each `ref()` or `resolve()` that reads a table's output.
    /// Config dependencies only order execution, so they are not here.
    reads_output: Vec<(String, Target, &'static str)>,
    /// `(file, table key)` of each definition a later file of the same table replaced.
    replaced: Vec<(String, String)>,
    /// The replaced definitions themselves, in the order they were replaced (see
    /// [`Pipeline::replaced_definitions`]).
    replaced_models: Vec<Model>,
    /// [`Pipeline::masked_names`].
    masked_names: BTreeMap<String, String>,
}

/// Whether `text` declares `name` itself (`const name`, `let name`, `var name`, `function name`).
fn declares_name(text: &str, name: &str) -> bool {
    if name.is_empty() || !text.contains(name) {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        for kw in [b"const".as_slice(), b"let", b"var", b"function"] {
            if bytes[i..].starts_with(kw)
                && (i == 0 || !is_word(bytes[i - 1]))
                && bytes
                    .get(i + kw.len())
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                let mut j = i + kw.len();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes[j..].starts_with(name.as_bytes())
                    && !bytes.get(j + name.len()).is_some_and(|b| is_word(*b))
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^([A-Za-z_$][\w$]*)(?:\.[A-Za-z_$][\w$]*)+(?:\((?:(?:"[\w\- ]*"|'[\w\- ]*'|\d+)(?:,(?:"[\w\- ]*"|'[\w\- ]*'|\d+))*)?\))?$"#)
            .expect("valid regex")
    })
}

impl Project {
    fn diag(&mut self, model: impl Into<String>, code: &str, message: impl Into<String>) {
        self.diagnostics
            .push(PipelineDiagnostic::new(model, code, message));
    }

    /// What a computed database or dataset stands for: `{module:member("x")}` for an `includes/`
    /// module expression, or `None`.
    fn placeholder(&self, expression: &str) -> Option<String> {
        let compact: String = expression.chars().filter(|c| !c.is_whitespace()).collect();
        let caps = placeholder_re().captures(&compact)?;
        if !self.include_modules.contains(&caps[1]) {
            return None;
        }
        Some(format!(
            "{{{}}}",
            compact.replace('\'', "\"").replace('.', ":")
        ))
    }

    fn lookup<'a>(&'a self, shadowed: &'a [String]) -> RefLookup<'a> {
        RefLookup {
            known: &self.known,
            known_targets: Some(&self.known_targets),
            logical: &self.renamed,
            default_database: &self.settings.default_project,
            default_schema: &self.settings.default_dataset,
            names_may_be_missing: self.incomplete_js || self.computed_identities,
            vars: &self.settings.vars,
            includes: self.includes.as_ref(),
            shadowed,
        }
    }

    fn add_known(&mut self, name: &str, target: Target) {
        self.known_targets.insert(target.clone());
        let listed = self.known.entry(name.to_string()).or_default();
        if !listed.contains(&target) {
            listed.push(target);
        }
    }

    fn read_ddl(&mut self, path: &str, text: &str) -> bool {
        let Some(ddl_tables) = parse_pure_ddl_statements(text) else {
            return false;
        };
        self.apply_ddl(path, ddl_tables);
        true
    }

    fn apply_ddl(&mut self, path: &str, ddl_tables: Vec<kumosql_sql::ast::CreateTable>) {
        for ct in ddl_tables {
            let target = Target::from_key(&ct.name.dotted());
            let key = target.key();
            if key.is_empty() {
                continue;
            }
            self.add_known(&target.name, target.clone());
            self.source_paths
                .insert(key.clone(), path.replace('\\', "/"));
            let cols: IndexMap<String, String> = ct
                .columns
                .iter()
                .map(|c| {
                    (
                        c.name.value.clone(),
                        kumosql_sql::printer::data_type_to_sql(&c.data_type),
                    )
                })
                .collect();
            self.ddl_schema.insert(key.clone(), cols);
            let (unique_keys, _) = crate::schema_file::extract_ddl_constraints(&ct);
            if !unique_keys.is_empty() {
                self.source_keys.insert(key, unique_keys);
            }
        }
    }

    fn sqlx_asset(&mut self, path: &str, fallback: Target, text: &str) -> Option<Asset> {
        match read_sqlx(text) {
            Err(message) => {
                self.diag(path, "sqlx_parse_error", message);
                None
            }
            Ok((mut config, sections, problem)) => {
                if let Some(problem) = problem {
                    self.diag(path, "config_unreadable", format!("the config block could not be read as an object ({problem}); its literal keys were read"));
                }
                self.read_column_refs(&mut config, || js_blocks(text));
                self.first_step(path, fallback, config, sections, text, "")
            }
        }
    }

    /// Read the `includes/` references of a config's `columns` block; `source` gives the
    /// JavaScript that can see the block.
    fn read_column_refs<S: AsRef<str>>(&self, config: &mut SqlxConfig, source: impl FnOnce() -> S) {
        if let (Some(includes), Some(columns)) =
            (self.includes.as_ref(), config.raw.get_mut("columns"))
        {
            read_include_refs(columns, includes, source().as_ref());
        }
    }

    /// The first pass of one action: its kind and target. A declaration becomes a source.
    fn first_step(
        &mut self,
        relative: &str,
        fallback: Target,
        config: SqlxConfig,
        sections: SectionTexts,
        raw: &str,
        docs_label: &str,
    ) -> Option<Asset> {
        let type_computed = config.computed.iter().any(|k| k == "type");
        let kind = match (&config.action_type, type_computed) {
            (_, true) => ModelKind::Unknown,
            (Some(t), false) => ModelKind::parse(t).unwrap_or(ModelKind::Table),
            (None, false) => ModelKind::Table,
        };
        if !type_computed {
            for problem in &config.problems {
                self.diag(
                    relative,
                    "invalid_config",
                    format!("{problem}, so Dataform rejects the project"),
                );
            }
        }
        let resolver = self.lookup(&[]);
        let mut computed: Vec<&str> = Vec::new();
        let mut placed: Vec<&str> = Vec::new();
        // identity keys read from the project's `vars` (a release with other vars may differ)
        let mut from_vars: Vec<&str> = Vec::new();
        let mut identity: BTreeMap<&str, Option<String>> = BTreeMap::new();
        for (key, aliases, literal) in [
            ("database", ["database", "project"], config.database.clone()),
            ("schema", ["schema", "dataset"], config.schema.clone()),
            ("name", ["name", "name"], config.name.clone()),
        ] {
            let mut value = literal;
            if value.is_none()
                && aliases
                    .iter()
                    .any(|a| config.computed.iter().any(|c| c == a))
            {
                let expression = aliases.iter().find_map(|a| match config.raw.get(*a) {
                    Some(JsValue::Expression(e)) => Some(e.clone()),
                    _ => None,
                });
                let from_project = expression
                    .as_deref()
                    .and_then(|e| resolver.project_value(e, key));
                match from_project {
                    Some(v) => {
                        value = Some(v);
                        from_vars.push(key);
                    }
                    None => {
                        computed.push(key);
                        if key != "name" {
                            if let Some(stands) =
                                expression.as_deref().and_then(|e| self.placeholder(e))
                            {
                                value = Some(stands);
                                placed.push(key);
                            }
                        }
                    }
                }
            }
            identity.insert(key, value);
        }
        let dataset = if kind == ModelKind::Assertion {
            self.settings.dataset_for(true).to_string()
        } else {
            self.settings.default_dataset.clone()
        };
        let database_written = identity["database"].is_some() || !fallback.database.is_empty();
        let schema_written = identity["schema"].is_some() || !fallback.schema.is_empty();
        let logical = Target::new(
            identity["database"].clone().unwrap_or_else(|| {
                if fallback.database.is_empty() {
                    self.settings.default_project.clone()
                } else {
                    fallback.database
                }
            }),
            identity["schema"]
                .clone()
                .unwrap_or(if fallback.schema.is_empty() {
                    dataset
                } else {
                    fallback.schema
                }),
            identity["name"].clone().unwrap_or(fallback.name),
        );
        let declaration = kind == ModelKind::Declaration;
        let target = if declaration {
            logical.clone()
        } else {
            self.settings.apply_naming(&logical)
        };
        let mut kind = kind;
        if !computed.is_empty() {
            let tail = if computed.contains(&"name") {
                "; refs by name do not find it"
            } else if placed.len() == computed.len() {
                "; a placeholder spelling the expression stands in for it"
            } else {
                "; the project default stands in for it"
            };
            self.diag(
                target.key(),
                "dynamic_config",
                format!(
                    "its config {} is computed (a project variable or a call), so which table it writes is not known{tail}",
                    computed.join(" and ")
                ),
            );
            if !declaration {
                kind = ModelKind::Unknown;
            }
            if computed.contains(&"name") {
                self.computed_identities = true;
            }
        }
        if !computed.contains(&"name") {
            self.add_known(&logical.name, target.clone());
            if target != logical {
                self.renamed.insert(target.clone(), logical.clone());
            }
        }
        if type_computed {
            self.diag(
                target.key(),
                "dynamic_config",
                "its config type is computed (a project variable or a call), so it is not read as a table: it may be incremental",
            );
        }
        if declaration {
            if !computed.is_empty() {
                let key = if computed.contains(&"name") {
                    String::new()
                } else {
                    target.key()
                };
                self.unread_tables.insert(
                    key,
                    format!(
                        "a declaration in {relative} computes its {}",
                        computed.join(" and ")
                    ),
                );
            }
            if !computed.contains(&"name") {
                self.sources.insert(target.key(), target.clone());
                self.source_paths
                    .insert(target.key(), relative.replace('\\', "/"));
                let docs = config
                    .raw
                    .get("columns")
                    .map(columns_from_js)
                    .unwrap_or_default();
                self.book.keep(&target.key(), docs, relative, docs_label);
                let mut keys: Vec<Vec<String>> = Vec::new();
                for key in std::iter::once(config.assertions.unique_key.clone())
                    .chain(config.assertions.unique_keys.iter().cloned())
                    .chain(std::iter::once(config.unique_key.clone()))
                {
                    if !key.is_empty() && !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                if !keys.is_empty() {
                    self.source_keys.insert(target.key(), keys);
                }
            }
            return None;
        }
        let place = sections.config_offset.map(|offset| ConfigPlace {
            path: relative,
            file: raw,
            offset,
        });
        let scope = scope_from_config(&config, place.as_ref(), sections.config_unreadable);
        let origin = TargetOrigin {
            logical,
            database_written,
            schema_written,
            computed: from_vars
                .iter()
                .chain(&computed)
                .map(|k| k.to_string())
                .collect(),
            project_suffix: self.settings.project_suffix.clone(),
            dataset_suffix: self.settings.dataset_suffix.clone(),
            name_prefix: self.settings.name_prefix.clone(),
        };
        Some(Asset {
            relative: relative.to_string(),
            kind,
            target,
            scope,
            origin,
            config,
            unread: sections.unread,
            body: sections.body,
            pre: sections.pre,
            post: sections.post,
            raw: raw.to_string(),
            docs_label: docs_label.to_string(),
        })
    }

    /// The second pass of one action: refs resolved, the model built.
    fn second_step(&mut self, asset: Asset) {
        let out = compute_second_step(
            asset,
            &self.known,
            &self.known_targets,
            &self.renamed,
            &self.settings,
            self.incomplete_js || self.computed_identities,
            self.includes.as_ref(),
        );
        self.apply_second_step(out);
    }

    fn apply_second_step(&mut self, out: SecondStepOutput) {
        let key = out.model.key();
        for (code, message) in out.problems {
            self.diag(key.clone(), &code, message);
        }
        for (target, function) in out.output_reads {
            self.reads_output.push((key.clone(), target, function));
        }
        self.book
            .keep(&key, out.docs, &out.relative, &out.docs_label);
        self.masked_names.extend(out.masked_names);
        self.insert_model(out.model);
    }

    fn insert_model(&mut self, model: Model) {
        let key = model.key();
        if let Some(previous) = self.models.get(&key) {
            let earlier = previous.path.clone().unwrap_or_else(|| key.clone());
            if let Some(path) = &previous.path {
                self.replaced.push((path.clone(), key.clone()));
                self.replaced_models.push(previous.clone());
            }
            let kept = model.path.clone().unwrap_or_else(|| key.clone());
            self.diag(
                kept.clone(),
                "duplicate_model",
                format!(
                    "defines the same table as {earlier}; {kept} was kept because it was loaded later (the last definition of a table wins) and {earlier} was replaced"
                ),
            );
        }
        self.models.insert(key, model);
    }
}

struct SecondStepOutput {
    model: Model,
    problems: Vec<(String, String)>,
    output_reads: Vec<(Target, &'static str)>,
    docs: (ColumnDocs, Vec<crate::column_docs::Unread>),
    relative: String,
    docs_label: String,
    masked_names: Vec<(String, String)>,
}

#[allow(clippy::too_many_arguments)]
fn compute_second_step(
    asset: Asset,
    known: &HashMap<String, Vec<Target>>,
    known_targets: &HashSet<Target>,
    renamed: &HashMap<Target, Target>,
    settings: &ProjectSettings,
    names_may_be_missing: bool,
    includes: Option<&std::sync::Arc<crate::includes_eval::Includes>>,
) -> SecondStepOutput {
    let shadowed: Vec<String> = match includes {
        Some(includes) => includes
            .module_names()
            .iter()
            .map(String::as_str)
            .chain(["ref"])
            .filter(|name| !name.contains('/') && declares_name(&asset.raw, name))
            .map(str::to_string)
            .collect(),
        None => Vec::new(),
    };
    let resolver = RefLookup {
        known,
        known_targets: Some(known_targets),
        logical: renamed,
        default_database: &settings.default_project,
        default_schema: &settings.default_dataset,
        names_may_be_missing,
        vars: &settings.vars,
        includes,
        shadowed: &shadowed,
    };
    let mut problems: Vec<(String, String)> = Vec::new();
    let mut dependencies: Vec<Target> = Vec::new();
    let mut declared_dependencies: Vec<Target> = Vec::new();
    // ref() and resolve() read a table's output. A config dependency only orders execution.
    let mut output_reads: Vec<(Target, &'static str)> = Vec::new();
    let mut unread: Vec<String> = asset.unread.clone();
    let mut render_variants = |text: &str, allow_incremental: bool| {
        let full = render_with(text, &resolver, &asset.target, false);
        let incremental = (allow_incremental && full.has_incremental)
            .then(|| render_with(text, &resolver, &asset.target, true));
        for rendered in std::iter::once(&full).chain(&incremental) {
            for target in &rendered.refs {
                if !dependencies.contains(target) {
                    dependencies.push(target.clone());
                }
            }
            let reads = rendered
                .refs
                .iter()
                .map(|t| (t, "ref"))
                .chain(rendered.resolved.iter().map(|t| (t, "resolve")));
            for (target, function) in reads {
                if !output_reads.iter().any(|(t, _)| t == target) {
                    output_reads.push((target.clone(), function));
                }
            }
            for problem in &rendered.problems {
                if !problems.contains(problem) {
                    problems.push(problem.clone());
                }
            }
            for what in &rendered.unread {
                if !unread.contains(what) {
                    unread.push(what.clone());
                }
            }
        }
        (full, incremental)
    };
    let (full, incremental) = render_variants(&asset.body, true);
    let js = js_blocks(&asset.raw);
    let js_action = ends_with_ascii_ci(&asset.relative, ".js")
        .then(|| format!("{}\0{}", asset.relative, asset.target.key()));
    let mut names = Vec::new();
    let mut mask_in_file = |sql: &str| {
        let (sql, masked, tokens) = mask(sql, &js, js_action.as_deref(), &asset.target);
        names.extend(tokens.iter().cloned().zip(masked.iter().cloned()));
        (sql, masked, tokens)
    };
    // Each operation can have its own condition even when the query has none.
    let mut operations_of = |texts: &[String], mask: &mut dyn FnMut(&str) -> Masked| {
        let mut full_ops = Vec::new();
        let mut incremental_ops = None;
        for text in texts {
            let (full, inc) = render_variants(text, asset.kind == ModelKind::Incremental);
            let (masked, _, _) = mask(&full.sql);
            if let Some(inc) = inc {
                let ops = incremental_ops.get_or_insert_with(|| full_ops.clone());
                let (sql, _, _) = mask(&inc.sql);
                if !sql.trim().is_empty() {
                    ops.push(sql);
                }
            } else if let Some(ops) = &mut incremental_ops {
                if !masked.trim().is_empty() {
                    ops.push(masked.clone());
                }
            }
            if !masked.trim().is_empty() {
                full_ops.push(masked);
            }
        }
        let incremental_ops = incremental_ops.filter(|ops| *ops != full_ops);
        (full_ops, incremental_ops)
    };
    let (pre, incremental_pre) = operations_of(&asset.pre, &mut mask_in_file);
    let (post, incremental_post) = operations_of(&asset.post, &mut mask_in_file);
    for dependency in &asset.config.dependencies {
        let found = match dependency {
            SqlxDependency::Name(name) => resolver.resolve_args(&format!("{name:?}")),
            SqlxDependency::Target(t) => {
                let mut parts = Vec::new();
                if let Some(d) = &t.database {
                    parts.push(format!("{d:?}"));
                }
                if t.database.is_some() || t.schema.is_some() {
                    parts.push(format!(
                        "{:?}",
                        t.schema
                            .clone()
                            .unwrap_or_else(|| settings.default_dataset.clone())
                    ));
                }
                parts.push(format!("{:?}", t.name));
                resolver.resolve_args(&parts.join(", "))
            }
            SqlxDependency::Computed(_) => {
                Err("a dependency is computed; it was left unresolved".into())
            }
        };
        match found {
            Ok(target) => {
                if !resolver.is_known(&target) && !resolver.known.is_empty() {
                    problems.push((
                        "missing_ref".into(),
                        format!(
                            "a config dependency names {:?}, which no action or declaration of the project defines, so Dataform rejects the project",
                            target.name
                        ),
                    ));
                }
                if !declared_dependencies.contains(&target) {
                    declared_dependencies.push(target.clone());
                }
                if !dependencies.contains(&target) {
                    dependencies.push(target);
                }
            }
            Err(message) => problems.push((
                "unsupported_ref".into(),
                format!("config dependencies: {message}"),
            )),
        }
    }
    let mut mask_body = |body: &str| {
        if asset.kind == ModelKind::Operations && body.contains("---") {
            mask_in_file(&replace_operation_separators(body))
        } else {
            mask_in_file(body)
        }
    };
    let (sql, masked, tokens) = mask_body(&full.sql);
    let incremental_query = incremental.as_ref().and_then(|inc| {
        let (text, _, _) = mask_body(&inc.sql);
        (text.trim() != sql.trim()).then_some(text)
    });
    let config = &asset.config;
    let docs = config
        .raw
        .get("columns")
        .map(columns_from_js)
        .unwrap_or_default();
    let columns_doc = docs.0.clone();
    let (config_reads, config_reads_unread) = config_column_reads(config);
    // The merge `uniqueKey` (kept as this crate has always read it), then the model's own
    // `assertions: {uniqueKey, uniqueKeys}`.
    let mut unique_keys: Vec<Vec<String>> = Vec::new();
    for k in std::iter::once(config.unique_key.clone())
        .chain(std::iter::once(config.assertions.unique_key.clone()))
        .chain(config.assertions.unique_keys.iter().cloned())
    {
        if !k.is_empty() && !unique_keys.contains(&k) {
            unique_keys.push(k);
        }
    }
    let mut model =
        Model::new(asset.target.clone(), asset.kind, sql).with_path(asset.relative.clone());
    model.name = renamed
        .get(&asset.target)
        .map(|l| l.name.clone())
        .unwrap_or_else(|| asset.target.name.clone());
    model.raw_text = asset.raw;
    model.description = config.description.clone();
    model.tags = config.tags.clone();
    model.disabled = config.disabled == Some(true);
    model.has_output = config.has_output == Some(true);
    model.dependencies = dependencies;
    model.pre_operations = pre;
    model.post_operations = post;
    model.incremental_pre_operations = incremental_pre;
    model.incremental_post_operations = incremental_post;
    model.incremental_conditions = incremental
        .map(|i| i.incremental_conditions)
        .unwrap_or_default();
    model.incremental_query = incremental_query;
    // an expression the mask found that rendering did not report is unread all the same
    if unread.is_empty() && !masked.is_empty() {
        unread.push("a `${...}` expression".to_string());
    }
    unread.extend(unread_config(config, &resolver));
    model.unread = unread;
    model.masked_expressions = masked;
    model.masked_tokens = tokens;
    model.partition_by = config.bigquery.partition_by.clone();
    model.cluster_by = config.bigquery.cluster_by.clone();
    model.require_partition_filter = config.bigquery.require_partition_filter;
    model.non_null = config.assertions.non_null.clone();
    model.unique_keys = unique_keys;
    let mut asserted_keys: Vec<Vec<String>> = Vec::new();
    for k in std::iter::once(config.assertions.unique_key.clone())
        .chain(config.assertions.unique_keys.iter().cloned())
    {
        if !k.is_empty() && !asserted_keys.contains(&k) {
            asserted_keys.push(k);
        }
    }
    model.assertion_unique_keys = asserted_keys;
    model.row_conditions = config.assertions.row_conditions.clone();
    model.assertion_scope = asset.scope;
    if asset.kind == ModelKind::Assertion {
        let mut references: Vec<Target> = Vec::new();
        for target in &full.refs {
            if !references.contains(target) {
                references.push(target.clone());
            }
        }
        model.standalone_assertion = Some(StandaloneAssertion {
            references,
            references_exact: true,
            declared_dependencies,
            parent: None,
            unresolved_expressions: model.masked_expressions.clone(),
            unresolved_config: config.computed.clone(),
            disabled: disabled_state(config),
        });
    }
    if asset.kind == ModelKind::Incremental {
        model.incremental_execution = Some(crate::incremental_execution::from_sqlx(
            config,
            model
                .incremental_query
                .clone()
                .unwrap_or_else(|| model.sql.clone()),
            model
                .incremental_pre_operations
                .clone()
                .unwrap_or_else(|| model.pre_operations.clone()),
            model
                .incremental_post_operations
                .clone()
                .unwrap_or_else(|| model.post_operations.clone()),
        ));
    }
    model.columns_doc = columns_doc;
    model.policy_tags = config
        .raw
        .get("columns")
        .map(policy_tags_from_js)
        .unwrap_or_default();
    model.target_origin = Some(asset.origin);
    model.config_reads = config_reads;
    model.config_reads_unread = config_reads_unread;
    SecondStepOutput {
        model,
        problems,
        output_reads,
        docs,
        relative: asset.relative,
        docs_label: asset.docs_label,
        masked_names: names,
    }
}

/// A standalone `---` is a SQL line comment. Only consider whole comment spans so
/// matching lines inside literals and block comments stay intact.
fn replace_operation_separators(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut cursor = 0;
    for (start, end) in sql_comment_spans(sql) {
        if sql[start..end].trim_end_matches([' ', '\t']) != "---" {
            continue;
        }
        let prefix = sql[cursor..start].trim_end_matches([' ', '\t']);
        if prefix.ends_with('\n') || (cursor == 0 && prefix.is_empty()) {
            out.push_str(prefix);
            out.push(';');
            cursor = end;
        }
    }
    out.push_str(&sql[cursor..]);
    out
}

/// `(masked sql, originals, sentinels)`.
type Masked = (String, Vec<String>, Vec<String>);

/// What besides its text decides what `expression` expands to. In a `.js` file that is the
/// action itself (`js_action`): the file's constants, parameters and loop variables are not read.
/// In a `.sqlx` file it is the `js` blocks when they may bind a name the expression uses, and the
/// action when it asks for its own name.
fn expression_scope(
    expression: &str,
    js: &str,
    js_action: Option<&str>,
    target: &Target,
) -> String {
    if let Some(action) = js_action {
        return action.to_string();
    }
    let mut scope = String::new();
    if ident_word_re()
        .find_iter(expression)
        .any(|word| may_bind(js, word.as_str()))
    {
        scope.push_str(js);
    }
    static OWN_NAME: OnceLock<Regex> = OnceLock::new();
    let own_name = OWN_NAME.get_or_init(|| Regex::new(r"\b(self|name)\s*\(").expect("valid regex"));
    if own_name.is_match(expression) {
        scope.push_str(&target.key());
    }
    scope
}

/// Whether `js` may give `name` a value of its own: a declaration, or any use of the name other
/// than reading a member of it or calling it (destructuring, a later declarator, an assignment).
/// Errs towards `true`, which only keeps two expressions apart.
fn may_bind(js: &str, name: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    declares_name(js, name)
        || js.match_indices(name).any(|(at, _)| {
            let before = js[..at].chars().next_back();
            let after = js[at + name.len()..].chars().next();
            if before.is_some_and(|c| is_word(c) || c == '.') || after.is_some_and(is_word) {
                return false;
            }
            !js[at + name.len()..]
                .trim_start()
                .starts_with(['.', '(', '['])
        })
}

/// Comment templates defused, the rest masked (see [`crate::masked`]).
fn mask(sql: &str, js: &str, js_action: Option<&str>, target: &Target) -> Masked {
    let sql = defuse_comment_templates(sql);
    if !sql.contains("${") {
        return (sql, Vec::new(), Vec::new());
    }
    let Ok(masked) = mask_sqlx(&sql) else {
        return (sql, Vec::new(), Vec::new());
    };
    let mut text = masked.masked;
    let mut originals = Vec::new();
    let mut tokens = Vec::new();
    for item in masked.restorations {
        let scope = expression_scope(&item.original, js, js_action, target);
        let token = crate::masked::placeholder(&item.original, &scope);
        text = text.replacen(&item.token, &token, 1);
        originals.push(item.original);
        tokens.push(token);
    }
    (text, originals, tokens)
}

fn ident_word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").expect("valid regex"))
}

fn backtick_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"`([^`]+)`").expect("valid regex"))
}

/// Lower-case words of config values that read the table's own columns, and computed keys.
fn config_column_reads(config: &SqlxConfig) -> (Vec<String>, Vec<String>) {
    let word = ident_word_re();
    let quoted = backtick_re();
    let mut words: Vec<String> = Vec::new();
    let mut add = |text: &str| {
        let mut push = |w: String| {
            if !w.is_empty() && !words.contains(&w) {
                words.push(w);
            }
        };
        push(text.trim().to_lowercase());
        for m in word.find_iter(text) {
            push(m.as_str().to_lowercase());
        }
        for c in quoted.captures_iter(text) {
            push(c[1].to_lowercase());
        }
    };
    let a = &config.assertions;
    for text in a
        .non_null
        .iter()
        .chain(a.unique_key.iter())
        .chain(a.unique_keys.iter().flatten())
        .chain(a.row_conditions.iter())
        .chain(config.bigquery.partition_by.iter())
        .chain(config.bigquery.cluster_by.iter())
        .chain(config.bigquery.update_partition_filter.iter())
        .chain(config.unique_key.iter())
    {
        add(text);
    }
    let reading = [
        "nonNull",
        "uniqueKey",
        "uniqueKeys",
        "rowConditions",
        "partitionBy",
        "clusterBy",
        "updatePartitionFilter",
    ];
    let unread: Vec<String> = config
        .computed
        .iter()
        .filter(|k| {
            k.as_str() == "assertions"
                || reading
                    .iter()
                    .any(|r| k.as_str() == *r || k.ends_with(&format!(".{r}")))
        })
        .cloned()
        .collect();
    (words, unread)
}

#[derive(Default)]
pub(crate) struct SectionTexts {
    pub(crate) body: String,
    pre: Vec<String>,
    post: Vec<String>,
    /// Byte offset of the config block in the file, when the file is `.sqlx` source.
    config_offset: Option<usize>,
    /// The config block could not be read as an object.
    config_unreadable: bool,
    /// What of the file was not evaluated outside its SQL.
    unread: Vec<String>,
}

/// A config read with regular expressions when the config is not a readable object.
fn regex_config(text: &str) -> SqlxConfig {
    let mut config = SqlxConfig::default();
    let match_key = |re: &Regex| -> Option<String> {
        let caps = re.captures(text)?;
        caps.get(1).or(caps.get(2)).map(|m| m.as_str().to_string())
    };
    static TYPE_RE: OnceLock<Regex> = OnceLock::new();
    static SCHEMA_RE: OnceLock<Regex> = OnceLock::new();
    static DATASET_RE: OnceLock<Regex> = OnceLock::new();
    static DATABASE_RE: OnceLock<Regex> = OnceLock::new();
    static PROJECT_RE: OnceLock<Regex> = OnceLock::new();
    static NAME_RE: OnceLock<Regex> = OnceLock::new();
    config.action_type = match_key(
        TYPE_RE
            .get_or_init(|| Regex::new(r#"\btype\s*:\s*(?:"([^"]*)"|'([^']*)')"#).expect("valid")),
    );
    config.schema =
        match_key(SCHEMA_RE.get_or_init(|| {
            Regex::new(r#"\bschema\s*:\s*(?:"([^"]*)"|'([^']*)')"#).expect("valid")
        }))
        .or_else(|| {
            match_key(DATASET_RE.get_or_init(|| {
                Regex::new(r#"\bdataset\s*:\s*(?:"([^"]*)"|'([^']*)')"#).expect("valid")
            }))
        });
    config.database =
        match_key(DATABASE_RE.get_or_init(|| {
            Regex::new(r#"\bdatabase\s*:\s*(?:"([^"]*)"|'([^']*)')"#).expect("valid")
        }))
        .or_else(|| {
            match_key(PROJECT_RE.get_or_init(|| {
                Regex::new(r#"\bproject\s*:\s*(?:"([^"]*)"|'([^']*)')"#).expect("valid")
            }))
        });
    config.name = match_key(
        NAME_RE
            .get_or_init(|| Regex::new(r#"\bname\s*:\s*(?:"([^"]*)"|'([^']*)')"#).expect("valid")),
    );
    config
}

/// Whether a `js` block names `ref`, `resolve` or `ctx`: it can then add a read that no
/// expression of the SQL shows.
fn js_block_reads(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\b(ref|resolve|ctx)\b").expect("valid regex"));
    re.is_match(&kumosql_sql::js::strip_comments(text))
}

/// The config keys whose computed values change what an action reads or produces: all but the
/// documentation ones, and the identity keys the project settings resolve.
fn unread_config(config: &SqlxConfig, resolver: &RefLookup<'_>) -> Vec<String> {
    let mut out = Vec::new();
    for (key, value) in &config.raw {
        let computed = match (key.as_str(), value) {
            ("description" | "columns" | "tags" | "labels", _) => false,
            ("database" | "project" | "schema" | "dataset" | "name", JsValue::Expression(e)) => {
                let canonical = match key.as_str() {
                    "project" => "database",
                    "dataset" => "schema",
                    other => other,
                };
                resolver.project_value(e, canonical).is_none()
            }
            ("bigquery" | "assertions", JsValue::Object(map)) => {
                for (inner, value) in map {
                    if inner != "labels" && value.is_computed() {
                        out.push(format!("the computed config value `{key}.{inner}`"));
                    }
                }
                false
            }
            _ => value.is_computed(),
        };
        if computed {
            out.push(format!("the computed config value `{key}`"));
        }
    }
    out
}

/// Whether some file `require`s something that is not one of `files`: a package, a JSON file, or
/// a path written as an expression.
fn requires_unlisted(files: &BTreeMap<String, String>) -> bool {
    files.iter().any(|(path, text)| {
        (ends_with_ascii_ci(path, ".js") || ends_with_ascii_ci(path, ".sqlx"))
            && required_paths(path, text).into_iter().any(|target| {
                target.is_none_or(|target| {
                    !files.contains_key(&target) && !files.contains_key(&format!("{target}.js"))
                })
            })
    })
}

/// A digest of the paths and contents of `files`.
fn digest<'a>(files: impl Iterator<Item = (&'a String, &'a String)>) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for (path, text) in files {
        hasher.update((path.len() as u64).to_le_bytes());
        hasher.update(path.as_bytes());
        hasher.update((text.len() as u64).to_le_bytes());
        hasher.update(text.as_bytes());
    }
    hex::encode(hasher.finalize())
}

pub(crate) fn read_sqlx(
    text: &str,
) -> std::result::Result<(SqlxConfig, SectionTexts, Option<String>), String> {
    let sections = split_sqlx_sections(text).map_err(|e| e.to_string())?;
    let mut config = SqlxConfig::default();
    let mut problem = None;
    let mut out = SectionTexts::default();
    let mut offset = 0usize;
    for section in sections {
        let section_offset = offset;
        offset += section.text.len();
        match &section.kind {
            SqlxSectionKind::Config => {
                out.config_offset = Some(section_offset);
                match parse_sqlx_config(&section.text) {
                    Ok(c) => config = c,
                    Err(e) => {
                        config = regex_config(&section.text);
                        problem = Some(e.to_string());
                        out.config_unreadable = true;
                    }
                }
            }
            SqlxSectionKind::Sql => {
                if out.body.is_empty() {
                    out.body = section.text;
                } else {
                    out.body.push_str(&section.text);
                }
            }
            SqlxSectionKind::PreOperations => out.pre.push(section.body().to_string()),
            SqlxSectionKind::PostOperations => out.post.push(section.body().to_string()),
            SqlxSectionKind::Js => {
                if js_block_reads(&section.text) {
                    out.unread
                        .push("a js block that calls or passes ref or ctx".to_string());
                }
            }
            SqlxSectionKind::Input(_) => {}
        }
    }
    if out.config_unreadable {
        out.unread
            .push("a config block that could not be read".to_string());
    }
    Ok((config, out, problem))
}

/// The `js { }` blocks of a `.sqlx` file: the code whose names its config can see.
fn js_blocks(text: &str) -> String {
    split_sqlx_sections(text)
        .unwrap_or_default()
        .iter()
        .filter(|s| matches!(s.kind, SqlxSectionKind::Js))
        .map(|s| s.body())
        .collect::<Vec<_>>()
        .join("\n")
}

fn config_from_js(map: &IndexMap<String, JsValue>) -> SqlxConfig {
    let text = format!(
        "{{{}}}",
        map.iter()
            .map(|(k, v)| format!("{k}: {}", js_text(v)))
            .collect::<Vec<_>>()
            .join(", ")
    );
    parse_sqlx_config(&text).unwrap_or_else(|_| regex_config(&text))
}

fn js_text(value: &JsValue) -> String {
    match value {
        JsValue::String(s) => serde_json::to_string(s).unwrap_or_default(),
        JsValue::Number(n) => n.clone(),
        JsValue::Bool(b) => b.to_string(),
        JsValue::Null => "null".into(),
        JsValue::Undefined => "undefined".into(),
        JsValue::Array(items) => format!(
            "[{}]",
            items.iter().map(js_text).collect::<Vec<_>>().join(", ")
        ),
        JsValue::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{k}: {}", js_text(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        JsValue::Expression(e) => e.clone(),
    }
}

fn js_asset_config(action: &JsAction) -> SqlxConfig {
    let mut map = action.config.clone();
    let kind = match action.function.as_str() {
        "assert" => Some("assertion"),
        "operate" => Some("operations"),
        "declare" => Some("declaration"),
        _ => None,
    };
    if let Some(kind) = kind {
        map.insert("type".into(), JsValue::String(kind.into()));
    }
    if action.function != "declare" {
        map.insert("name".into(), JsValue::String(action.name.clone()));
        return config_from_js(&map);
    }
    // Dataform 3's JavaScript `declare()` ignores a property no action type knows (`primaryKey`,
    // a team's own metadata), so it is not a config problem. It is kept in `raw`, where the
    // caller can still read it. A key of another action type (`uniqueKey`, `partitionBy`) is
    // still checked: it says the declaration means something it cannot.
    let checked: IndexMap<String, JsValue> = map
        .iter()
        .filter(|(key, _)| is_known_config_key(key))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut config = config_from_js(&checked);
    config.raw = map;
    config
}

fn parse_pure_ddl_statements(text: &str) -> Option<Vec<kumosql_sql::ast::CreateTable>> {
    let stmts = kumosql_sql::scripts::split_script(text);
    if stmts.is_empty() {
        return None;
    }
    let mut tables = Vec::with_capacity(stmts.len());
    for stmt in stmts {
        match kumosql_sql::parse_statement(&stmt.text) {
            Ok(kumosql_sql::ast::Statement::CreateTable(ct))
                if !ct.temporary && ct.query.is_none() && !ct.columns.is_empty() =>
            {
                tables.push(*ct);
            }
            _ => return None,
        }
    }
    (!tables.is_empty()).then_some(tables)
}

fn build(
    files: BTreeMap<String, String>,
    diagnostics: Vec<PipelineDiagnostic>,
    options: &LoadOptions,
) -> Pipeline {
    let mut project = Project {
        diagnostics,
        ..Project::default()
    };
    // settings
    let yaml = files
        .get("workflow_settings.yaml")
        .or_else(|| files.get("workflow_settings.yml"));
    if let Some(text) = yaml {
        match parse_workflow_settings(text) {
            Ok(s) => project.settings = s,
            Err(_) => project.diag(
                "",
                "settings_unreadable",
                "settings file is not valid YAML; project defaults were not applied",
            ),
        }
    } else if let Some(text) = files.get("dataform.json") {
        match parse_dataform_json(text) {
            Ok(s) => project.settings = s,
            Err(_) => project.diag(
                "",
                "settings_unreadable",
                "settings file is not valid JSON; project defaults were not applied",
            ),
        }
    }
    // a nested Dataform project (a worktree, a backup copy) is not part of this one
    let nested: Vec<String> = files
        .keys()
        .filter_map(|p| {
            let (dir, name) = p.rsplit_once('/')?;
            CONFIG_FILES.contains(&name).then(|| format!("{dir}/"))
        })
        .collect();
    let inside_nested = |p: &str| nested.iter().any(|n| p.starts_with(n.as_str()));
    project.input_digest = digest(files.iter());
    project.support_digest = digest(files.iter().filter(|(path, _)| {
        !ends_with_ascii_ci(path, ".sqlx") && !ends_with_ascii_ci(path, ".sql")
    }));
    project.reads_unlisted_files = requires_unlisted(&files);
    let use_definitions = files.keys().any(|p| p.starts_with("definitions/"));
    project.include_modules = files
        .keys()
        .filter(|p| {
            !inside_nested(p)
                && p.starts_with("includes/")
                && ends_with_ascii_ci(p, ".js")
                && !p.contains("/node_modules/")
                && p.len() > 12
        })
        .map(|p| p[9..p.len() - 3].to_string())
        .collect();
    let mut helpers = crate::includes_eval::Includes::from_files(
        files
            .iter()
            .filter(|(p, _)| !inside_nested(p))
            .map(|(p, t)| (p.as_str(), t.as_str())),
    );
    let runs = |path: &str| {
        !inside_nested(path)
            && !path.contains("node_modules/")
            && !path.starts_with("includes/")
            && (!use_definitions || path.starts_with("definitions/"))
    };
    let global: HashSet<&str> = files.keys().filter_map(|p| global_name(p)).collect();
    let passes_on = helpers.may_change_arguments();
    let changed_from_outside = !helpers.is_empty()
        && files
            .iter()
            .filter(|(path, _)| runs(path))
            .any(|(path, text)| {
                if ends_with_ascii_ci(path, ".sqlx") {
                    sqlx_changes_a_module(text, &global, passes_on)
                } else {
                    ends_with_ascii_ci(path, ".js") && js_changes_a_module(text, &global, passes_on)
                }
            });
    if changed_from_outside {
        helpers.changed_from_outside();
    }
    let defining = defining_files(&files);
    let unread_modules = helpers.unread_files().into_iter().map(str::to_string);
    let unread_modules: BTreeSet<String> = unread_modules.collect();
    project.includes = Some(std::sync::Arc::new(helpers));
    let modules: IndexMap<String, IndexMap<String, JsValue>> = files
        .iter()
        .filter(|(p, t)| {
            ends_with_ascii_ci(p, ".js") && (t.contains("module.exports") || t.contains("exports."))
        })
        .map(|(p, t)| (p[..p.len() - 3].to_string(), module_exports(t)))
        .collect();

    // JavaScript actions and declarations
    let mut js_assets: Vec<(String, JsAction)> = Vec::new();
    // actions a later statement sets something on, by file and name
    let mut detached: HashSet<(String, String)> = HashSet::new();
    for (path, text) in &files {
        if !ends_with_ascii_ci(path, ".js") || path.contains("node_modules/") || inside_nested(path)
        {
            continue;
        }
        if use_definitions && !(path.starts_with("definitions/") || path.starts_with("includes/")) {
            continue;
        }
        let defines = path.starts_with("definitions/");
        if !["declare", "publish", "assert", "operate"]
            .iter()
            .any(|f| text.contains(f))
        {
            // code under definitions/ that calls something may define actions in another file
            if defines && kumosql_sql::js::strip_comments(text).contains('(') {
                project.unread_definitions.push(path.clone());
            }
            continue;
        }
        let reading = read_js(text, path, &modules);
        if defines
            && reading.actions.is_empty()
            && kumosql_sql::js::strip_comments(text).contains('(')
            || !reading.complete
            || defines && defines_elsewhere(path, text, &files, &defining)
            || defines && loops_over_unread(path, text, &files, &unread_modules)
        {
            project.unread_definitions.push(path.clone());
        }
        if !reading.complete {
            project.incomplete_js = true;
            project.diag(
                path.clone(),
                "js_declaration_dynamic",
                "declares or names tables that cannot be read without running the code; refs to unlisted names were left unresolved",
            );
        }
        for action in reading.actions {
            if reading.detached.contains(&action.name) {
                detached.insert((path.clone(), action.name.clone()));
            }
            if action.function == "declare" || !use_definitions || path.starts_with("definitions/")
            {
                js_assets.push((path.clone(), action));
            }
        }
    }
    if project.incomplete_js {
        let from_graph = options
            .compiled_graph
            .as_ref()
            .map(crate::compiled_input::targets);
        match options.compiled_targets.as_ref().or(from_graph.as_ref()) {
            None => project.diag(
                "",
                "compiled_graph_not_requested",
                "the Dataform compilation was not given, so refs to unlisted names stay unresolved",
            ),
            Some(fetched) if fetched.is_empty() => project.diag(
                "",
                "compiled_graph_unavailable",
                "the Dataform compilation lists no actions; refs to unlisted names stay unresolved",
            ),
            Some(fetched) => {
                for (target, is_declaration) in fetched {
                    project.add_known(&target.name, target.clone());
                    if *is_declaration {
                        project.sources.insert(target.key(), target.clone());
                    }
                }
                project.incomplete_js = false;
                let declarations = fetched.iter().filter(|(_, d)| *d).count();
                project.diag(
                    "",
                    "compiled_graph_read",
                    format!("the Dataform compilation read {} compiled actions ({declarations} declarations)", fetched.len()),
                );
            }
        }
    }

    // first pass: parse files in parallel, then list every action in deterministic path order
    let mut pending: Vec<Asset> = Vec::new();
    static BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    let block = BLOCK_RE.get_or_init(|| {
        Regex::new(r"(?im)^[ \t]*(?:config|js|pre_operations|post_operations)\s*\{")
            .expect("valid regex")
    });
    type SqlxReadResult = std::result::Result<(SqlxConfig, SectionTexts, Option<String>), String>;
    enum ParsedFile<'a> {
        Ddl {
            path: &'a str,
            tables: Vec<kumosql_sql::ast::CreateTable>,
        },
        PlainSql {
            path: &'a str,
            stem: String,
            text: &'a str,
            sql: String,
            masked: Vec<String>,
            tokens: Vec<String>,
        },
        Sqlx {
            path: &'a str,
            stem: String,
            text: &'a str,
            result: Box<SqlxReadResult>,
        },
    }
    let sql_files: Vec<(&str, &str, String, bool)> = files
        .iter()
        .filter_map(|(path, text)| {
            let is_sqlx = ends_with_ascii_ci(path, ".sqlx");
            let is_sql = !is_sqlx && ends_with_ascii_ci(path, ".sql");
            if !(is_sqlx || is_sql) || inside_nested(path) || path.contains("node_modules/") {
                return None;
            }
            if use_definitions && !path.starts_with("definitions/") {
                return None;
            }
            let file_name = path.rsplit('/').next().unwrap_or(path);
            let stem = file_name
                .rsplit_once('.')
                .map_or(file_name, |(s, _)| s)
                .to_string();
            Some((path.as_str(), text.as_str(), stem, is_sql))
        })
        .collect();
    let parsed_files =
        kumosql_core::parallel::par_map_ordered(&sql_files, 16, |(path, text, stem, is_sql)| {
            if *is_sql && !block.is_match(text) {
                if let Some(tables) = parse_pure_ddl_statements(text) {
                    return ParsedFile::Ddl { path, tables };
                }
                let (sql, masked, tokens) =
                    mask(text, "", None, &Target::new("", "", stem.clone()));
                return ParsedFile::PlainSql {
                    path,
                    stem: stem.clone(),
                    text,
                    sql,
                    masked,
                    tokens,
                };
            }
            ParsedFile::Sqlx {
                path,
                stem: stem.clone(),
                text,
                result: Box::new(read_sqlx(text)),
            }
        });
    for parsed in parsed_files {
        match parsed {
            ParsedFile::Ddl { path, tables } => {
                project.apply_ddl(path, tables);
            }
            ParsedFile::PlainSql {
                path,
                stem,
                text,
                sql,
                masked,
                tokens,
            } => {
                let mut model = Model::new(Target::new("", "", stem.clone()), ModelKind::Sql, sql)
                    .with_path(path.to_string());
                model.raw_text = text.to_string();
                if !masked.is_empty() {
                    model.unread.push("a `${...}` expression".to_string());
                }
                project
                    .masked_names
                    .extend(tokens.iter().cloned().zip(masked.iter().cloned()));
                model.masked_expressions = masked;
                model.masked_tokens = tokens;
                project.add_known(&stem, model.target.clone());
                project.insert_model(model);
            }
            ParsedFile::Sqlx {
                path,
                stem,
                text,
                result,
            } => match *result {
                Err(message) => {
                    project.diag(path, "sqlx_parse_error", message);
                }
                Ok((mut config, sections, problem)) => {
                    if let Some(problem) = problem {
                        project.diag(
                            path,
                            "config_unreadable",
                            format!("the config block could not be read as an object ({problem}); its literal keys were read"),
                        );
                    }
                    project.read_column_refs(&mut config, || js_blocks(text));
                    if let Some(asset) = project.first_step(
                        path,
                        Target::new("", "", stem),
                        config,
                        sections,
                        text,
                        "",
                    ) {
                        pending.push(asset);
                    }
                }
            },
        }
    }
    for (path, action) in &js_assets {
        let mut config = js_asset_config(action);
        project.read_column_refs(&mut config, || {
            files.get(path).map_or("", |text| text.as_str())
        });
        let sections = SectionTexts {
            body: action.query.clone(),
            pre: action.pre_ops.clone(),
            post: action.post_ops.clone(),
            // the config is rebuilt from values, so nothing in it has a place in the file
            config_offset: None,
            config_unreadable: false,
            unread: if detached.contains(&(path.clone(), action.name.clone())) {
                vec!["what is set on the action after its call".to_string()]
            } else {
                Vec::new()
            },
        };
        let label = format!("columns config in {path}");
        if let Some(asset) = project.first_step(
            path,
            Target::new("", "", &action.name),
            config,
            sections,
            &action.query,
            &label,
        ) {
            pending.push(asset);
        }
    }
    let pending_slots: Vec<std::sync::Mutex<Option<Asset>>> = pending
        .into_iter()
        .map(|a| std::sync::Mutex::new(Some(a)))
        .collect();
    let names_may_be_missing = project.incomplete_js || project.computed_identities;
    let second_outputs = kumosql_core::parallel::par_map_ordered(&pending_slots, 16, |slot| {
        let asset = slot
            .lock()
            .expect("asset slot")
            .take()
            .expect("each asset is processed once");
        compute_second_step(
            asset,
            &project.known,
            &project.known_targets,
            &project.renamed,
            &project.settings,
            names_may_be_missing,
            project.includes.as_ref(),
        )
    });
    for out in second_outputs {
        project.apply_second_step(out);
    }
    let marker = crate::generated_files::Marker::resolve(options.generated_marker.as_deref())
        .map(|m| m.with_header_lines(options.generated_header_lines));
    let generated = crate::generated_files::detect(
        marker.as_ref(),
        &crate::generated_files::Detection {
            files: &files,
            models: &project.models,
            source_paths: &project.source_paths,
            diagnostics: &project.diagnostics,
            replaced: &project.replaced,
            skipped: &|path| {
                if inside_nested(path) {
                    Some(crate::generated_files::GeneratedReason::InNestedProject)
                } else if use_definitions && !path.starts_with("definitions/") {
                    Some(crate::generated_files::GeneratedReason::OutsideDefinitions)
                } else {
                    None
                }
            },
        },
    );
    let replaced_models = std::mem::take(&mut project.replaced_models);
    let mut raw = finish(project, options);
    raw.generated_files = generated;
    raw.replaced_definitions = replaced_models;
    match &options.compiled_graph {
        Some(graph) => crate::compiled_input::overlay(raw, graph, options),
        None => raw,
    }
}

/// Use table keys directly. There are no file names, settings or project discovery rules.
pub(crate) fn load_named_sql<N: AsRef<str>, S: AsRef<str>>(inputs: &[(N, S)]) -> Pipeline {
    load_named_sql_with(inputs, &LoadOptions::default()).0
}

/// [`load_named_sql`] with load options, also returning the input (index into `inputs`) that
/// defined each model. A table defined twice belongs to its last definition, the one the loader
/// keeps.
pub(crate) fn load_named_sql_with<N: AsRef<str>, S: AsRef<str>>(
    inputs: &[(N, S)],
    options: &LoadOptions,
) -> (Pipeline, BTreeMap<String, usize>) {
    enum Input<'a> {
        Sql(Target, &'a str),
        Sqlx(Box<Asset>),
    }
    let mut project = Project::default();
    let mut pending = Vec::new();
    for (name, text) in inputs {
        let name = name.as_ref();
        let text = text.as_ref();
        let target = Target::from_key(name);
        if crate::lineage_input::is_sqlx(text) {
            if let Some(asset) = project.sqlx_asset(name, target, text) {
                pending.push(Input::Sqlx(Box::new(asset)));
            }
        } else if !project.read_ddl(name, text) {
            project.add_known(&target.name, target.clone());
            pending.push(Input::Sql(target, text));
        }
    }
    // Preserve input order for duplicate diagnostics even when the two formats are mixed.
    for input in pending {
        match input {
            Input::Sql(target, text) => {
                project.insert_model(Model::new(target, ModelKind::Sql, text))
            }
            Input::Sqlx(asset) => project.second_step(*asset),
        }
    }
    let mut pipeline = finish(project, options);
    let mut origins: BTreeMap<String, usize> = BTreeMap::new();
    for (key, model) in &pipeline.models {
        let origin = match &model.path {
            Some(path) => inputs.iter().rposition(|(name, _)| name.as_ref() == path),
            None => inputs.iter().rposition(|(name, text)| {
                !crate::lineage_input::is_sqlx(text.as_ref())
                    && Target::from_key(name.as_ref()).key() == *key
            }),
        };
        if let Some(index) = origin {
            origins.insert(key.clone(), index);
        }
    }
    for (key, path) in &pipeline.source_paths {
        if let Some(index) = inputs.iter().rposition(|(name, _)| name.as_ref() == path) {
            origins.entry(key.clone()).or_insert(index);
        }
    }
    pipeline.source_paths.clear();
    for model in pipeline.models.values_mut() {
        model.path = None;
    }
    (pipeline, origins)
}

fn finish(mut project: Project, options: &LoadOptions) -> Pipeline {
    let reads = std::mem::take(&mut project.reads_output);
    for (reader, target, function) in reads {
        if let Some(operation) = project.models.get(&target.key()) {
            if operation.kind == ModelKind::Operations && !operation.has_output {
                let message = format!(
                    "{function}() names the operations action {:?}, which has no output (hasOutput), so Dataform rejects the project",
                    target.name
                );
                project.diag(reader, "ref_to_operation_without_output", message);
            }
        }
    }
    let model_keys_lower: HashSet<String> =
        project.models.keys().map(|k| k.to_lowercase()).collect();
    let mut source_keys_lower: HashSet<String> =
        project.sources.keys().map(|k| k.to_lowercase()).collect();
    for key in project.ddl_schema.keys() {
        let lower = key.to_lowercase();
        if !model_keys_lower.contains(&lower) && source_keys_lower.insert(lower) {
            project.sources.insert(key.clone(), Target::from_key(key));
        }
    }
    let mut source_schema = project.ddl_schema;
    if let Some(provided) = &options.source_schema {
        for (table, cols) in provided {
            if let Some(existing) = source_schema
                .keys()
                .find(|k| k.eq_ignore_ascii_case(table))
                .cloned()
            {
                source_schema.remove(&existing);
            }
            source_schema.insert(table.clone(), cols.clone());
        }
    }
    let mut pipeline = Pipeline {
        models: project.models,
        sources: project.sources,
        source_schema,
        diagnostics: project.diagnostics,
        default_project: project.settings.default_project.clone(),
        default_dataset: project.settings.default_dataset.clone(),
        default_assertion_dataset: project.settings.default_assertion_dataset.clone(),
        default_location: project.settings.default_location.clone(),
        vars: project.settings.vars.clone(),
        column_docs: project.book.docs,
        column_doc_sources: project.book.sources,
        column_doc_unread: project.book.unread,
        source_unique_keys: project.source_keys,
        source_paths: project.source_paths,
        unread_definitions: project.unread_definitions,
        unread_tables: project.unread_tables,
        input_digest: project.input_digest,
        support_digest: project.support_digest,
        reads_unlisted_files: project.reads_unlisted_files,
        limits: options.limits.unwrap_or_else(LineageLimits::from_env),
        warehouse_schema: options.warehouse_schema.clone(),
        cache: options.cache.clone(),
        masked_names: project.masked_names,
        ..Pipeline::default()
    };
    pipeline.invalidate();
    pipeline
}

// ------------------------------------------------------------------------ compiled graphs

/// Load the JSON printed by `dataform compile --json`.
pub fn load_compiled_graph(path: &Path, source_schema: Option<SourceSchema>) -> Result<Pipeline> {
    let bytes = kumosql_core::fs_paths::read(path).map_err(|e| {
        PipelineError::Load(format!(
            "compiled graph could not be read: {}",
            describe_io(&e)
        ))
    })?;
    let text = decode_text(&bytes);
    let value: Value = serde_json::from_str(&text).map_err(|e| {
        PipelineError::Load(format!(
            "compiled graph is not valid JSON (line {})",
            e.line()
        ))
    })?;
    load_compiled_graph_value(&value, source_schema)
}

/// [`load_compiled_graph`] from parsed JSON.
pub fn load_compiled_graph_value(
    graph: &Value,
    source_schema: Option<SourceSchema>,
) -> Result<Pipeline> {
    let Some(root) = graph.as_object() else {
        return Err(PipelineError::Load(
            "compiled graph must be a JSON object".into(),
        ));
    };
    let mut diagnostics = Vec::new();
    if let Some(errors) = root.get("graphErrors").and_then(Value::as_object) {
        let mut found = false;
        for entry in errors
            .get("compilationErrors")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(e) = entry.as_object() else { continue };
            found = true;
            let place = e
                .get("actionName")
                .or_else(|| e.get("fileName"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let message: String = e
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("compilation error")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(500)
                .collect();
            diagnostics.push(PipelineDiagnostic::new(place, "compilation_error", message));
        }
        if !errors.is_empty() && !found {
            diagnostics.push(PipelineDiagnostic::new(
                "",
                "compilation_error",
                "the compiler reported graph errors that could not be read",
            ));
        }
    }
    let target_of = |raw: Option<&Value>| -> Option<Target> {
        let map = raw?.as_object()?;
        let part = |k: &str| map.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Some(Target::new(part("database"), part("schema"), part("name")))
    };
    let strings = |value: Option<&Value>| -> Vec<String> {
        match value {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        }
    };
    let mut models: BTreeMap<String, Model> = BTreeMap::new();
    let mut book = ColumnBook::default();
    // parent table key -> keys / columns its generated assertions check
    let mut generated_keys: BTreeMap<String, Vec<(String, Vec<String>)>> = BTreeMap::new();
    let mut generated_non_null_columns: BTreeMap<String, Vec<(String, Vec<String>)>> =
        BTreeMap::new();
    for (list, default_kind) in [
        ("tables", ModelKind::Table),
        ("assertions", ModelKind::Assertion),
        ("operations", ModelKind::Operations),
    ] {
        let items = match root.get(list) {
            None => continue,
            Some(Value::Array(items)) => items,
            Some(_) => {
                diagnostics.push(PipelineDiagnostic::new(
                    list,
                    "invalid_entry",
                    format!("{list:?} is not a list; its entries were skipped"),
                ));
                continue;
            }
        };
        for (index, item) in items.iter().enumerate() {
            let label = format!("{list}[{index}]");
            let Some(map) = item.as_object() else {
                diagnostics.push(PipelineDiagnostic::new(
                    label,
                    "invalid_entry",
                    "entry is malformed; asset was skipped",
                ));
                continue;
            };
            let Some(target) = target_of(map.get("target")) else {
                diagnostics.push(PipelineDiagnostic::new(
                    label,
                    "invalid_entry",
                    "entry is malformed; asset was skipped",
                ));
                continue;
            };
            let sql = match (map.get("query"), map.get("queries")) {
                (Some(Value::String(q)), _) => q.clone(),
                (None, Some(Value::Array(qs))) => qs
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(";\n"),
                (None, None) => String::new(),
                _ => {
                    diagnostics.push(PipelineDiagnostic::new(
                        target.key(),
                        "invalid_entry",
                        "entry is malformed; asset was skipped",
                    ));
                    continue;
                }
            };
            let kind = if list == "tables" {
                map.get("type")
                    .and_then(Value::as_str)
                    .and_then(ModelKind::parse)
                    .unwrap_or(default_kind)
            } else {
                default_kind
            };
            let mut model = Model::new(target.clone(), kind, sql.clone());
            if let Some(file) = map.get("fileName").and_then(Value::as_str) {
                model = model.with_path(file);
            }
            model.raw_text = sql;
            model.dependencies = map
                .get("dependencyTargets")
                .and_then(Value::as_array)
                .map(|deps| deps.iter().filter_map(|d| target_of(Some(d))).collect())
                .unwrap_or_default();
            model.tags = strings(map.get("tags"));
            model.disabled = map.get("disabled").and_then(Value::as_bool) == Some(true);
            model.has_output = map.get("hasOutput").and_then(Value::as_bool) == Some(true);
            model.description = map
                .get("actionDescriptor")
                .and_then(|d| d.get("description"))
                .and_then(Value::as_str)
                .map(str::to_string);
            model.pre_operations = strings(map.get("preOps"))
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .collect();
            model.post_operations = strings(map.get("postOps"))
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .collect();
            model.incremental_sql = map
                .get("incrementalQuery")
                .and_then(Value::as_str)
                .map(str::to_string)
                .into_iter()
                .chain(strings(map.get("incrementalPreOps")))
                .chain(strings(map.get("incrementalPostOps")))
                .filter(|s| !s.trim().is_empty())
                .collect();
            if kind == ModelKind::Incremental {
                model.incremental_execution =
                    Some(crate::incremental_execution::from_compiled(map));
            }
            let empty = serde_json::Map::new();
            let asserted = map
                .get("assertions")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            model.non_null = strings(asserted.get("nonNull"));
            model.unique_keys = member_keys(asserted);
            model.assertion_unique_keys = model.unique_keys.clone();
            model.row_conditions = strings(asserted.get("rowConditions"));
            let compiled_disabled = match map.get("disabled") {
                Some(Value::Bool(true)) => DisabledState::Disabled,
                Some(Value::Bool(false)) | None => DisabledState::Enabled,
                Some(_) => DisabledState::Unknown,
            };
            let merge_value = map
                .get("uniqueKey")
                .filter(|v| !matches!(v, Value::Array(a) if a.is_empty()));
            model.assertion_scope = scope_from_compiled(asserted, merge_value, compiled_disabled);
            if list == "assertions" {
                model.standalone_assertion = Some(StandaloneAssertion {
                    references: model.dependencies.clone(),
                    references_exact: false,
                    declared_dependencies: Vec::new(),
                    parent: map.get("parentAction").and_then(|p| target_of(Some(p))),
                    unresolved_expressions: Vec::new(),
                    unresolved_config: Vec::new(),
                    disabled: compiled_disabled,
                });
            }
            // The merge key of an incremental table, kept as this crate has always read it.
            let top_key = strings(map.get("uniqueKey"));
            if !top_key.is_empty() && !model.unique_keys.contains(&top_key) {
                model.unique_keys.push(top_key);
            }
            let bigquery = map
                .get("bigquery")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            model.partition_by = bigquery
                .get("partitionBy")
                .and_then(Value::as_str)
                .map(str::to_string);
            model.cluster_by = strings(bigquery.get("clusterBy"));
            model.require_partition_filter = bigquery
                .get("requirePartitionFilter")
                .or_else(|| map.get("requirePartitionFilter"))
                .and_then(Value::as_bool);
            let (reads, unread) = compiled_column_reads(map);
            model.config_reads = reads;
            model.config_reads_unread = unread;
            let docs = compiled_columns(item);
            model.columns_doc = docs.0.clone();
            model.policy_tags = compiled_policy_tags(item);
            book.keep(
                &target.key(),
                docs,
                model.path.as_deref().unwrap_or("compiled graph"),
                "compiled graph",
            );
            let key = target.key();
            if models.contains_key(&key) {
                diagnostics.push(PipelineDiagnostic::new(
                    key.clone(),
                    "duplicate_model",
                    "defined more than once in the compiled graph; the last definition listed was kept and the earlier one was replaced",
                ));
            }
            // Dataform 3.0.71 keeps no assertions block on a compiled table: each uniqueKey and
            // the nonNull columns become generated assertions with a parentAction.
            if list == "assertions" {
                let parent = map.get("parentAction").and_then(|p| target_of(Some(p)));
                let query = map.get("query").and_then(Value::as_str).unwrap_or("");
                if let Some(parent) = parent {
                    if let Some(columns) = generated_unique_key(&parent, query) {
                        generated_keys
                            .entry(parent.key())
                            .or_default()
                            .push((key.clone(), columns));
                    } else if let Some(columns) = generated_non_null(&parent, query) {
                        generated_non_null_columns
                            .entry(parent.key())
                            .or_default()
                            .push((key.clone(), columns));
                    }
                }
            }
            models.insert(key, model);
        }
    }
    for (parent, keys) in generated_keys {
        if let Some(model) = models.get_mut(&parent) {
            if model.kind != ModelKind::Assertion {
                for (assertion, key) in keys {
                    model.assertion_scope.claims.push(generated_claim(
                        AssertionClaimKind::UniqueKey,
                        key.clone(),
                        &assertion,
                    ));
                    if !model.unique_keys.contains(&key) {
                        model.unique_keys.push(key);
                    }
                }
            }
        }
    }
    for (parent, columns) in generated_non_null_columns {
        if let Some(model) = models.get_mut(&parent) {
            if model.kind != ModelKind::Assertion {
                for (assertion, columns) in columns {
                    for column in columns {
                        model.assertion_scope.claims.push(generated_claim(
                            AssertionClaimKind::NonNull,
                            vec![column.clone()],
                            &assertion,
                        ));
                        if !model.non_null.contains(&column) {
                            model.non_null.push(column);
                        }
                    }
                }
            }
        }
    }
    let mut sources = BTreeMap::new();
    let mut source_keys: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
    let mut source_paths: BTreeMap<String, String> = BTreeMap::new();
    for (index, item) in root
        .get("declarations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        match target_of(item.get("target")) {
            Some(target) => {
                book.keep(
                    &target.key(),
                    compiled_columns(item),
                    "compiled graph",
                    "compiled graph",
                );
                if let Some(asserted) = item.get("assertions").and_then(Value::as_object) {
                    let keys = member_keys(asserted);
                    if !keys.is_empty() {
                        source_keys.insert(target.key(), keys);
                    }
                }
                if let Some(file) = item.get("fileName").and_then(Value::as_str) {
                    source_paths.insert(target.key(), file.replace('\\', "/"));
                }
                sources.insert(target.key(), target);
            }
            None => diagnostics.push(PipelineDiagnostic::new(
                format!("declarations[{index}]"),
                "invalid_entry",
                "entry is malformed; asset was skipped",
            )),
        }
    }
    let config = root.get("projectConfig").and_then(Value::as_object);
    let defaults = |keys: &[&str]| -> String {
        for block in [config, Some(root)].into_iter().flatten() {
            for key in keys {
                if let Some(v) = block
                    .get(*key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    return v.to_string();
                }
            }
        }
        String::new()
    };
    let mut pipeline = Pipeline {
        models,
        sources,
        source_schema: source_schema.unwrap_or_default(),
        diagnostics,
        default_project: defaults(&["defaultDatabase", "defaultProject"]),
        default_dataset: defaults(&["defaultSchema", "defaultDataset"]),
        default_assertion_dataset: defaults(&["assertionSchema", "defaultAssertionDataset"]),
        default_location: defaults(&["defaultLocation"]),
        column_docs: book.docs,
        column_doc_sources: book.sources,
        column_doc_unread: book.unread,
        source_unique_keys: source_keys,
        source_paths,
        limits: LineageLimits::from_env(),
        ..Pipeline::default()
    };
    pipeline.compiled_keys = pipeline
        .models
        .keys()
        .chain(pipeline.sources.keys())
        .cloned()
        .collect();
    pipeline.invalidate();
    Ok(pipeline)
}

/// The columns one unique key names: a literal list of names, or one name. Anything else (an
/// empty list, a non-name entry) is no key, never part of one.
fn key_columns(value: Option<&Value>) -> Option<Vec<String>> {
    match value? {
        Value::String(s) if !s.trim().is_empty() => Some(vec![s.clone()]),
        Value::Array(items)
            if !items.is_empty()
                && items
                    .iter()
                    .all(|c| c.as_str().is_some_and(|s| !s.trim().is_empty())) =>
        {
            Some(
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            )
        }
        _ => None,
    }
}

/// The keys in the `uniqueKey` and `uniqueKeys` members of one compiled object.
fn member_keys(block: &serde_json::Map<String, Value>) -> Vec<Vec<String>> {
    let mut keys: Vec<Vec<String>> = Vec::new();
    let mut add = |k: Vec<String>| {
        if !keys.contains(&k) {
            keys.push(k);
        }
    };
    if let Some(k) = key_columns(block.get("uniqueKey")) {
        add(k);
    }
    for entry in block
        .get("uniqueKeys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let inner = match entry {
            Value::Object(m) => m.get("uniqueKey"),
            Value::Array(_) => Some(entry),
            _ => None,
        };
        if let Some(k) = key_columns(inner) {
            add(k);
        }
    }
    keys
}

fn plain_query(query: &kumosql_sql::ast::Query) -> Option<&kumosql_sql::ast::Select> {
    use kumosql_sql::ast::SetExpr;
    if query.with.is_some()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || !query.pipes.is_empty()
    {
        return None;
    }
    match &query.body {
        SetExpr::Select(s) if !s.distinct && s.select_as.is_none() && s.window.is_empty() => {
            Some(s)
        }
        _ => None,
    }
}

fn single_from(select: &kumosql_sql::ast::Select) -> Option<&kumosql_sql::ast::TableFactor> {
    match select.from.as_slice() {
        [only] if only.joins.is_empty() => Some(&only.relation),
        _ => None,
    }
}

fn bare_column(expr: &kumosql_sql::ast::Expr) -> Option<String> {
    match expr {
        kumosql_sql::ast::Expr::Identifier(i) => Some(i.value.clone()),
        _ => None,
    }
}

fn reads_parent(factor: &kumosql_sql::ast::TableFactor, parent: &Target) -> bool {
    match factor {
        kumosql_sql::ast::TableFactor::Table {
            name,
            alias: _,
            system_time: None,
            sample: None,
        } => name.parts().join(".") == parent.key(),
        _ => false,
    }
}

/// The columns, when `sql` is the uniqueness check Dataform generates for `assertions:
/// {uniqueKey}` on `parent` (Dataform 3.0.71):
///
/// `SELECT * FROM (SELECT a, b, COUNT(1) AS index_row_count FROM p.ds.t GROUP BY a, b) AS data
/// WHERE index_row_count > 1`. Anything else is not read.
fn generated_unique_key(parent: &Target, sql: &str) -> Option<Vec<String>> {
    use kumosql_sql::ast::{
        BinaryOperator, Expr, FunctionArg, GroupBy, GroupByItem, Literal, SelectItem, TableFactor,
    };
    if parent.key().is_empty() {
        return None;
    }
    let outer_query = kumosql_sql::parse_query(sql).ok()?;
    let outer = plain_query(&outer_query)?;
    if outer.group_by.is_some() || outer.having.is_some() || outer.qualify.is_some() {
        return None;
    }
    match outer.projection.as_slice() {
        [SelectItem::Wildcard(opts)] if opts.except.is_empty() && opts.replace.is_empty() => {}
        _ => return None,
    }
    let TableFactor::Derived { subquery, .. } = single_from(outer)? else {
        return None;
    };
    let Some(Expr::BinaryOp {
        left,
        op: BinaryOperator::Gt,
        right,
    }) = &outer.where_clause
    else {
        return None;
    };
    let counted = bare_column(left)?;
    if !matches!(&**right, Expr::Literal(Literal::Int(n)) if n == "1") {
        return None;
    }
    let inner = plain_query(subquery)?;
    if inner.where_clause.is_some() || inner.having.is_some() || inner.qualify.is_some() {
        return None;
    }
    if !reads_parent(single_from(inner)?, parent) {
        return None;
    }
    let Some(GroupBy::Items(items)) = &inner.group_by else {
        return None;
    };
    let mut columns = Vec::new();
    for item in items {
        let GroupByItem::Expr(e) = item else {
            return None;
        };
        columns.push(bare_column(e)?);
    }
    if columns.is_empty() {
        return None;
    }
    let (count, selected) = inner.projection.split_last()?;
    let SelectItem::Expr {
        expr: Expr::Function(f),
        alias: Some(alias),
    } = count
    else {
        return None;
    };
    if alias.value != counted
        || f.upper_name() != "COUNT"
        || f.distinct
        || f.over.is_some()
        || !matches!(f.args.as_slice(), [FunctionArg::Expr(Expr::Literal(Literal::Int(n)))] if n == "1")
    {
        return None;
    }
    let names: Vec<Option<String>> = selected
        .iter()
        .map(|s| match s {
            SelectItem::Expr { expr, alias: None } => bare_column(expr),
            _ => None,
        })
        .collect();
    if names != columns.iter().cloned().map(Some).collect::<Vec<_>>() {
        return None;
    }
    let mut unique = Vec::new();
    for c in columns {
        if !unique.contains(&c) {
            unique.push(c);
        }
    }
    Some(unique)
}

/// The columns, when `sql` is the row-condition check Dataform generates for `assertions:
/// {nonNull, rowConditions}` on `parent`: one branch per condition joined by `UNION ALL`,
/// `SELECT 'id IS NOT NULL' AS failing_row_condition, * FROM p.ds.t WHERE NOT (id IS NOT NULL)`.
/// The columns are those of the branches whose condition is `<column> IS NOT NULL`; every branch
/// must have exactly this shape, over the parent, with the label spelling its own condition.
fn generated_non_null(parent: &Target, sql: &str) -> Option<Vec<String>> {
    use kumosql_sql::ast::{
        Expr, Literal, SelectItem, SetExpr, SetOperator, SetQuantifier, UnaryOperator,
    };
    if parent.key().is_empty() {
        return None;
    }
    let query = kumosql_sql::parse_query(sql).ok()?;
    if query.with.is_some()
        || !query.order_by.is_empty()
        || query.limit.is_some()
        || !query.pipes.is_empty()
    {
        return None;
    }
    fn branches<'q>(s: &'q SetExpr, out: &mut Vec<&'q kumosql_sql::ast::Select>) -> Option<()> {
        match s {
            SetExpr::Select(select) => {
                out.push(select);
                Some(())
            }
            SetExpr::SetOperation {
                op: SetOperator::Union,
                quantifier: SetQuantifier::All,
                left,
                right,
                ..
            } => {
                branches(left, out)?;
                branches(right, out)
            }
            _ => None,
        }
    }
    let mut found = Vec::new();
    branches(&query.body, &mut found)?;
    let mut columns: Vec<String> = Vec::new();
    for branch in found {
        if branch.distinct
            || branch.group_by.is_some()
            || branch.having.is_some()
            || branch.qualify.is_some()
        {
            return None;
        }
        if !reads_parent(single_from(branch)?, parent) {
            return None;
        }
        let [SelectItem::Expr {
            expr: Expr::Literal(Literal::String(label)),
            alias: Some(alias),
        }, SelectItem::Wildcard(opts)] = branch.projection.as_slice()
        else {
            return None;
        };
        if alias.value != "failing_row_condition"
            || !opts.except.is_empty()
            || !opts.replace.is_empty()
        {
            return None;
        }
        let Some(Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        }) = &branch.where_clause
        else {
            return None;
        };
        let Expr::Nested(condition) = &**expr else {
            return None;
        };
        if kumosql_sql::parse_expr(&label.value).ok()? != **condition {
            return None; // the label names another condition than the one checked
        }
        if let Expr::IsNull {
            expr,
            negated: true,
        } = &**condition
        {
            if let Some(column) = bare_column(expr) {
                if !columns.contains(&column) {
                    columns.push(column);
                }
            }
        }
    }
    (!columns.is_empty()).then_some(columns)
}

fn compiled_column_reads(item: &serde_json::Map<String, Value>) -> (Vec<String>, Vec<String>) {
    let keys = [
        "nonNull",
        "uniqueKey",
        "uniqueKeys",
        "rowConditions",
        "partitionBy",
        "clusterBy",
        "updatePartitionFilter",
    ];
    let word = ident_word_re();
    let mut words: Vec<String> = Vec::new();
    let mut unread: Vec<String> = Vec::new();
    fn add(
        value: &Value,
        key: &str,
        word: &Regex,
        words: &mut Vec<String>,
        unread: &mut Vec<String>,
    ) {
        match value {
            Value::Null | Value::Bool(_) => {}
            Value::String(s) => {
                for w in std::iter::once(s.trim().to_lowercase())
                    .chain(word.find_iter(s).map(|m| m.as_str().to_lowercase()))
                {
                    if !w.is_empty() && !words.contains(&w) {
                        words.push(w);
                    }
                }
            }
            Value::Array(items) => {
                for entry in items {
                    let inner = entry.get("uniqueKey").unwrap_or(entry);
                    add(inner, key, word, words, unread);
                }
            }
            _ => {
                if !unread.iter().any(|u| u == key) {
                    unread.push(key.to_string());
                }
            }
        }
    }
    let blocks = [
        Some(item),
        item.get("assertions").and_then(Value::as_object),
        item.get("bigquery").and_then(Value::as_object),
    ];
    for block in blocks.into_iter().flatten() {
        for key in keys {
            if let Some(value) = block.get(key) {
                add(value, key, word, &mut words, &mut unread);
            }
        }
    }
    (words, unread)
}

// ------------------------------------------------------------------------ source schemas

/// Read declared source columns from JSON or YAML: `{"p.d.t": {"col": "TYPE"}}`,
/// `{"p.d.t": ["col", ...]}`, `{"p.d.t": [{"name": "col", "type": "STRING"}, ...]}`, or
/// schema-snapshot objects `{"p.d.t": {"type": "table", "fields": [...]}}` (BigQuery schema).
/// Non-table keys such as `sql:<hash>` are skipped.
/// Include `"*"` in a list or as a column key with an empty type to mark an incomplete schema.
pub fn parse_source_schema(value: &Value) -> Result<SourceSchema> {
    let Some(map) = value.as_object() else {
        return Err(PipelineError::Invalid(
            "a source schema must be an object of table to columns".into(),
        ));
    };
    let mut out = SourceSchema::new();
    for (table, columns) in map {
        if crate::schema_file::is_sql_snapshot_key(table) {
            continue;
        }
        if columns
            .as_object()
            .is_some_and(crate::schema_file::is_sql_select_entry)
        {
            continue;
        }
        let mut cols = IndexMap::new();
        match columns {
            Value::Object(c) => {
                if let Some(Value::Array(items)) = c.get("fields") {
                    parse_source_schema_field_list(table, items, &mut cols)?;
                } else {
                    for (name, kind) in c {
                        cols.insert(name.clone(), kind.as_str().unwrap_or("").to_string());
                    }
                }
            }
            Value::Array(items) => {
                parse_source_schema_field_list(table, items, &mut cols)?;
            }
            _ => {
                return Err(PipelineError::Invalid(format!(
                    "{table}: columns must be an object or a list"
                )))
            }
        }
        out.insert(table.clone(), cols);
    }
    Ok(out)
}

fn parse_source_schema_field_list(
    table: &str,
    items: &[Value],
    cols: &mut IndexMap<String, String>,
) -> Result<()> {
    for item in items {
        match item {
            Value::String(name) => {
                cols.insert(name.clone(), String::new());
            }
            Value::Object(o) => {
                let Some(name) = o
                    .get("name")
                    .or_else(|| o.get("column_name"))
                    .or_else(|| o.get("column"))
                    .and_then(Value::as_str)
                else {
                    return Err(PipelineError::Invalid(format!(
                        "{table}: a column must be a name or {{name, type}}"
                    )));
                };
                let kind = crate::schema_file::resolve_field_type(o, 0).unwrap_or_default();
                // BigQuery spells types several ways (INTEGER, INT64): keep the canonical one
                let field = kumosql_bq::Field::new(name, &kind);
                cols.insert(field.name.clone(), field.field_type.clone());
            }
            _ => {
                return Err(PipelineError::Invalid(format!(
                    "{table}: a column must be a name or {{name, type}}"
                )))
            }
        }
    }
    Ok(())
}

/// [`parse_source_schema`] from a `.json`, `.yaml` or `.yml` file.
pub fn read_source_schema(path: &Path) -> Result<SourceSchema> {
    let bytes = kumosql_core::fs_paths::read(path)?;
    let text = decode_text(&bytes);
    let is_yaml = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"));
    let value: Value = if is_yaml {
        serde_json::to_value(serde_yaml::from_str::<serde_yaml::Value>(&text)?)?
    } else {
        serde_json::from_str(&text)?
    };
    parse_source_schema(&value)
}

/// A source schema from BigQuery table schemas (`kumosql_bq` fields; nested fields stay in their record).
pub fn source_schema_from_fields(
    tables: &BTreeMap<String, Vec<kumosql_bq::Field>>,
) -> SourceSchema {
    tables
        .iter()
        .map(|(table, fields)| {
            (
                table.clone(),
                fields
                    .iter()
                    .map(|f| (f.name.clone(), f.field_type.clone()))
                    .collect(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn operation_separators_preserve_multiline_literals_and_comments() {
        for (nl, separator) in [("\n", "---"), ("\r\n", " \t--- \t")] {
            for quote in ["'''", "\"\"\""] {
                let first = format!("SELECT {quote}a{nl}---{nl}b{quote} AS msg");
                let second = format!("/* note{nl}---{nl}*/{nl}SELECT 2 ---");
                let source =
                    format!("config {{type:'operations'}}{nl}{first}{nl}{separator}{nl}{second}");
                let project = load_from_files(
                    &files(&[
                        (
                            "workflow_settings.yaml",
                            "defaultProject: p\ndefaultDataset: d\ndefaultLocation: US\n",
                        ),
                        ("definitions/report.sqlx", &source),
                    ]),
                    None,
                )
                .unwrap();
                let sql = &project.models["p.d.report"].sql;
                assert_eq!(sql, &format!("{nl}{first}{nl};{nl}{second}"));
                assert_eq!(kumosql_sql::parse_statements(sql).unwrap().len(), 2);
            }
        }
    }

    #[test]
    fn operation_separators_apply_to_each_rendered_body() {
        let project = load_from_files(
            &files(&[(
                "definitions/report.sqlx",
                r#"config {type:'operations'}
SELECT '''a
---
b''' AS msg
---
SELECT ${when(incremental(), "2", "1")}"#,
            )]),
            None,
        )
        .unwrap();
        let model = project.models.values().next().unwrap();
        for (sql, value) in [
            (&model.sql, 1),
            (model.incremental_query.as_ref().unwrap(), 2),
        ] {
            assert_eq!(
                sql.trim(),
                format!("SELECT '''a\n---\nb''' AS msg\n;\nSELECT {value}")
            );
            assert_eq!(kumosql_sql::parse_statements(sql).unwrap().len(), 2);
        }
    }

    #[test]
    fn upload_paths_are_checked() {
        assert!(load_from_files(&files(&[("../x.sql", "SELECT 1")]), None).is_err());
        assert!(load_from_files(&files(&[("a/CON.sqlx", "SELECT 1")]), None).is_err());
        assert!(load_from_files(&files(&[("README.md", "x")]), None).is_err());
        assert!(load_from_files(&BTreeMap::new(), None).is_err());
        assert!(load_from_files(&files(&[("definitions/a.sqlx", "SELECT 1 AS x")]), None).is_ok());
    }

    #[test]
    fn plain_sql_folder() {
        let p = load_from_files(
            &files(&[("a.sql", "SELECT 1 AS x"), ("b.sql", "SELECT x FROM a")]),
            None,
        )
        .unwrap();
        assert_eq!(p.models.len(), 2);
        assert_eq!(p.models["a"].kind, ModelKind::Sql);
        assert_eq!(p.upstream()["b"], BTreeSet::from(["a".to_string()]));
    }

    #[test]
    fn source_schema_shapes() {
        let s = parse_source_schema(&serde_json::json!({
            "a.t": {"x": "INT64"},
            "b.t": ["y", "z"],
            "c.t": [{"name": "w", "type": "STRING"}]
        }))
        .unwrap();
        assert_eq!(s["a.t"]["x"], "INT64");
        assert_eq!(s["b.t"].keys().collect::<Vec<_>>(), ["y", "z"]);
        assert!(s["c.t"].contains_key("w"));
        assert!(parse_source_schema(&serde_json::json!([1])).is_err());
    }

    #[test]
    fn parse_source_schema_supports_snapshot_fields_and_skips_sql_keys() {
        let s = parse_source_schema(&serde_json::json!({
            "proj.ds.orders": {
                "type": "table",
                "fields": [
                    {"name": "order_id", "type": "INTEGER"},
                    {"name": "region", "type": "STRING"}
                ]
            },
            "proj.ds.flat_cols": {
                "id": "INT64",
                "fields": "STRING"
            },
            "sql:0123456789abcdef": {
                "type": "query",
                "fields": [{"name": "x", "type": "STRING"}]
            }
        }))
        .unwrap();
        let orders = &s["proj.ds.orders"];
        assert_eq!(orders.len(), 2);
        assert_eq!(orders.get("order_id").map(String::as_str), Some("INT64"));
        assert_eq!(orders.get("region").map(String::as_str), Some("STRING"));
        assert!(!orders.contains_key("type"));
        assert!(!orders.contains_key("fields"));

        let flat = &s["proj.ds.flat_cols"];
        assert_eq!(flat.get("id").map(String::as_str), Some("INT64"));
        assert_eq!(flat.get("fields").map(String::as_str), Some("STRING"));
        assert!(!s.contains_key("sql:0123456789abcdef"));
    }

    #[test]
    fn parse_source_schema_refines_malloy_types_and_skips_sql_select() {
        let s = parse_source_schema(&serde_json::json!({
            "shop.orders": {
                "type": "table",
                "fields": [
                    {"name": "order_id", "type": "number", "numberType": "bigint"},
                    {"name": "rate", "type": "number", "numberType": "float"},
                    {"name": "amount", "type": "number", "numberType": "decimal"},
                    {"name": "created_dt", "type": "sql native", "rawType": "datetime"},
                    {"name": "exact_num", "type": "sql native", "rawType": "numeric(38, 9)"},
                    {"name": "meta", "type": "sql native", "rawType": "json"},
                    {"name": "tags", "type": "array", "elementTypeDef": {"type": "string"}},
                    {"name": "ids", "type": "array", "elementTypeDef": {"type": "number", "numberType": "integer"}},
                    {"name": "items", "type": "array", "elementTypeDef": {
                        "type": "record",
                        "fields": [
                            {"name": "sku", "type": "string"},
                            {"name": "qty", "type": "number", "numberType": "bigint"}
                        ]
                    }}
                ]
            },
            "SQL:abcdef": {
                "type": "sql_select",
                "fields": [{"name": "a", "type": "string"}]
            },
            "shop.temp_select": {
                "type": "sql_select",
                "fields": [{"name": "b", "type": "string"}]
            }
        }))
        .unwrap();
        assert_eq!(s.len(), 1);
        let orders = &s["shop.orders"];
        assert_eq!(orders.get("order_id").map(String::as_str), Some("INT64"));
        assert_eq!(orders.get("rate").map(String::as_str), Some("FLOAT64"));
        assert_eq!(orders.get("amount").map(String::as_str), Some("NUMERIC"));
        assert_eq!(
            orders.get("created_dt").map(String::as_str),
            Some("DATETIME")
        );
        assert_eq!(orders.get("exact_num").map(String::as_str), Some("NUMERIC"));
        assert_eq!(orders.get("meta").map(String::as_str), Some("JSON"));
        assert_eq!(
            orders.get("tags").map(String::as_str),
            Some("ARRAY<STRING>")
        );
        assert_eq!(orders.get("ids").map(String::as_str), Some("ARRAY<INT64>"));
        assert_eq!(
            orders.get("items").map(String::as_str),
            Some("ARRAY<STRUCT<sku STRING, qty INT64>>")
        );
    }

    #[test]
    fn loader_evaluates_subfolder_includes_and_diagnoses_missing_require() {
        let project = load_from_files(
            &files(&[
                ("workflow_settings.yaml", "defaultProject: proj\ndefaultDataset: ds\n"),
                (
                    "includes/helpers/calc.js",
                    "function col(name, pfx = \"c\") { return pfx + \"_\" + name; }\nmodule.exports = { col };\n",
                ),
                (
                    "definitions/orders.sqlx",
                    "config { type: \"table\" }\nSELECT 1 AS ${require(\"includes/helpers/calc\").col(\"id\")}\n",
                ),
                (
                    "definitions/items.sqlx",
                    "config { type: \"table\" }\nSELECT 1 AS x FROM ${require(\"includes/helpers/missing\").tbl()}\n",
                ),
            ]),
            None,
        )
        .unwrap();
        assert!(
            project.models["proj.ds.orders"].sql.contains("AS c_id"),
            "{}",
            project.models["proj.ds.orders"].sql
        );
        assert!(
            project
                .diagnostics
                .iter()
                .any(|d| d.code == "include_helper_unevaluated" && d.message.contains("missing.js")),
            "{:?}",
            project.diagnostics
        );
    }
}
