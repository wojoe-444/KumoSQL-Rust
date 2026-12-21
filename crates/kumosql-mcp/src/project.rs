//! The loaded project behind the server: parsed once, analysed once, asked many times.
//!
//! A [`Project`] holds the [`Pipeline`] and everything the tools need (table profiles, inferred
//! roles, lineage records, unused columns, grain claims, column types, the expression index),
//! each computed the first time it is asked for and kept. It also turns what an agent types for a
//! table (`orders`, `sales.orders`, a full key in any case) into the one key the project uses, or
//! says which tables are close. Nothing here writes a file or reaches a network.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use kumosql_analysis::data_profile::{self, KeyObservation};
use kumosql_analysis::expression_search::{self, ExpressionIndex};
use kumosql_analysis::source_grain::{self, ClaimKind, GrainClaim};
use kumosql_analysis::table_profile::{
    profile_model, profile_pipeline, DeclaredGrain, DeclaredGrains, Grain, GrainStatus,
    TableProfile,
};
use kumosql_analysis::table_roles::{infer_role_of, infer_roles, RoleOptions, TableRole};
use kumosql_pipeline::{ColumnLineage, ColumnRef, Pipeline};
use kumosql_types::SchemaSnapshot;
use serde_json::Value;

use crate::answer::{clip, ToolError};
use crate::reasons::{bare, posix, tail};
use crate::warehouse::Warehouse;

/// What the server was started with, shared by every loaded version of the project.
#[derive(Debug, Default)]
pub struct Settings {
    /// The project folder; local files a tool is asked to read must sit inside it. Nothing is ever
    /// written inside it.
    pub root: Option<PathBuf>,
    /// The folder of saved data profiles (`--profiles`, else the data folder's `data-profiles`).
    pub profiles_dir: PathBuf,
    /// `--assume-grain TABLE=COL[,COL]`.
    pub assume_grain: Vec<(String, Vec<String>)>,
    pub schema_snapshot: Option<PathBuf>,
    pub docs: Vec<PathBuf>,
    pub malloy: Vec<PathBuf>,
    /// BigQuery, used only by calls that ask for it.
    pub warehouse: Option<Arc<Warehouse>>,
    /// The DuckDB command-line program that `profile_table duckdb=...` and `join_profile
    /// duckdb=...` run (default: `KUMOSQL_DUCKDB_CLI`, else `duckdb` on `PATH`). Nothing starts
    /// it unless a call names a DuckDB database inside the project folder.
    pub duckdb_cli: Option<PathBuf>,
}

/// What the server was started with besides [`Settings`]: the inputs of the tools added with
/// KumoSQL #958, #960 and #963 and where the KumoSQL data folder is. Every field is optional; the
/// default is a server with none of them.
#[derive(Debug, Clone, Default)]
pub struct Inputs {
    /// `--job-sql`: job folders (scripts and a `jobs.yaml`) or job-history exports, loaded as
    /// models beside the project so lineage continues into the job step that writes a declared
    /// table ([`kumosql_pipeline::job_sql`]). Read only; nothing is contacted.
    pub job_sql: Vec<PathBuf>,
    /// `--fetch-views-billed`: with the opt-in schema lookup on, also ask
    /// `INFORMATION_SCHEMA.VIEWS` (billed, under the byte cap) for views `tables.get` could not
    /// define ([`kumosql_pipeline::view_definitions`]).
    pub fetch_views_billed: bool,
    /// `--asset-index FILE`: the asset index the asset tools read (opened read-only); without it
    /// they read an index built in memory from the loaded project (its code only).
    pub asset_index: Option<PathBuf>,
    /// `--boundary FILE`: declared producers and consumers outside the loaded project.
    pub boundary: Option<PathBuf>,
    /// `--principals`: how job-history principals are shown (`show`, `redact` or `hide`; empty is
    /// `redact`).
    pub principals: String,
    /// `--rules`: known-difference rules files or folders (read again on every call).
    pub rules: Vec<PathBuf>,
    /// `--reconcile-results`: saved results of `reconcile` or `rules check`, files or folders.
    pub reconcile_results: Vec<PathBuf>,
    /// The KumoSQL data folder: the saved crosswalk store, the saved BigQuery catalog and
    /// `ui.log`. `None`: `KUMOSQL_HOME`, else the platform's.
    pub data_dir: Option<PathBuf>,
    /// Standalone contracts, already admitted under a policy the caller chose
    /// ([`kumosql_contracts::ProverBridge::build`]). `compare_queries` gives the prover the
    /// admitted `not_null`, `unique_keys` and `foreign_keys` besides what the project declares,
    /// and names the rest as not used. A library hook: no server flag reads a manifest yet.
    pub contracts: Option<Arc<kumosql_contracts::ProverBridge>>,
    /// The semantic-layer defaults of the semantic tools (`check_fd_contracts`,
    /// `check_stand_ins`, `semantic_coverage`, `cube_plan`): usually the `semantic:` key of the
    /// project's `kumosql.yaml`, resolved by the host (`kumosql_api::resolve_semantic`). A path
    /// argument of a call replaces the default; inline text replaces both.
    pub semantic: SemanticInputs,
    /// What the `cube_plan` tool plans with. The planner lives above this crate
    /// (`kumosql_api::mcp_cube_planner`, which `kumosql mcp call` installs); without one the tool
    /// answers that planning is not available.
    pub cube_planner: Option<CubePlanner>,
}

/// Semantic-layer paths a host gives the semantic tools, and the folders their path arguments
/// may name files in.
///
/// A path argument of a call is resolved against the project folder ([`Settings::root`]), the
/// `--malloy` folders, [`SemanticInputs::roots`] and the configured paths below, and must sit
/// inside one of them after symbolic links are resolved. The configured paths themselves come
/// from the host and are read as given. Every file is read locally, bounded in size; nothing is
/// written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SemanticInputs {
    /// The folder of Malloy models (`semantic.models`).
    pub models: Option<PathBuf>,
    /// Output-spec files or folders (`semantic.output_specs`).
    pub output_specs: Vec<PathBuf>,
    /// FD and stand-in contract files or folders (`semantic.contracts`).
    pub contracts: Vec<PathBuf>,
    /// The semantic catalog file or folder (`semantic.catalog`).
    pub catalog: Option<PathBuf>,
    /// Files or folders of logical table names (`semantic.logical_tables`): the default of the
    /// `logical_tables` argument of `check_fd_contracts` and `check_stand_ins`.
    pub logical_tables: Vec<PathBuf>,
    /// Malloy file globs left out of model folders (`malloy_ignore` and `semantic.ignore`).
    pub ignore: Vec<String>,
    /// More folders path arguments may name files in (`kumosql mcp call` gives its project
    /// folder here).
    pub roots: Vec<PathBuf>,
}

/// One `cube_plan` call, as handed to the [`CubePlanner`]: every path is checked to sit inside
/// the permitted folders before the planner sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CubePlanCall {
    /// Output-spec files or folders (`kumosql/output-spec/v1`).
    pub outputs: Vec<PathBuf>,
    /// The folder of `.malloy` files the specs' sources come from.
    pub model: PathBuf,
    /// Malloy file globs left out of `model`.
    pub ignore: Vec<String>,
    /// An optional `kumosql/cube-plan-request/v1` file planned together with the specs.
    pub request: Option<PathBuf>,
    /// An optional contract manifest supplying column-agreement join shortcuts.
    pub contracts: Option<PathBuf>,
    /// `strict`, `analysis`, `contractual` (default) or `exploratory`.
    pub policy: Option<String>,
    /// An optional table schema snapshot telling nested `STRUCT.field` paths from join aliases.
    pub schema: Option<PathBuf>,
}

/// Plans a [`CubePlanCall`]: the `kumosql/cube-plan/v1` report as JSON, or an error message that
/// quotes no file text, SQL or data value.
pub type CubePlanner = fn(&CubePlanCall) -> Result<Value, String>;

impl Inputs {
    /// The data folder these inputs name.
    pub fn data_dir(&self) -> PathBuf {
        self.data_dir
            .clone()
            .unwrap_or_else(kumosql_core::paths::data_dir)
    }

    /// `show`, `redact` or `hide`.
    pub fn principals(&self) -> &str {
        match self.principals.as_str() {
            "show" | "hide" => self.principals.as_str(),
            _ => "redact",
        }
    }
}

/// What a previous run computed and saved, replayed instead of computed again.
#[derive(Debug, Default, Clone)]
pub struct Saved {
    pub profiles: Option<BTreeMap<String, TableProfile>>,
    pub roles: Option<BTreeMap<String, TableRole>>,
    pub expressions: Option<Value>,
}

/// The saved-profile folder's signature, its profile rows and its key observations.
type ProfileCache = (
    Vec<(String, u64, u64)>,
    Arc<Vec<Value>>,
    Arc<Vec<KeyObservation>>,
);

type Memo = Mutex<HashMap<&'static str, Arc<dyn Any + Send + Sync>>>;

/// One loaded project and its cached analyses.
pub struct Project {
    pub(crate) draft_only: bool,
    pub pipeline: Pipeline,
    pub settings: Arc<Settings>,
    /// The inputs beyond [`Settings`] (job SQL, asset index, rules, results, data folder).
    pub inputs: Arc<Inputs>,
    saved: Saved,
    pub(crate) load_saved_profiles_and_equivalences: bool,
    profiles: OnceLock<BTreeMap<String, TableProfile>>,
    model_profiles: Mutex<HashMap<String, Option<TableProfile>>>,
    roles: OnceLock<BTreeMap<String, TableRole>>,
    model_roles: Mutex<HashMap<String, Option<TableRole>>>,
    downstream: OnceLock<BTreeMap<String, BTreeSet<String>>>,
    order: OnceLock<HashMap<String, usize>>,
    dead: OnceLock<BTreeMap<String, Vec<String>>>,
    tables: OnceLock<BTreeSet<String>>,
    claims: OnceLock<BTreeMap<String, GrainClaim>>,
    declared: OnceLock<DeclaredGrains>,
    snapshot: OnceLock<(Option<SchemaSnapshot>, Option<String>)>,
    types: OnceLock<crate::types::ColumnTypes>,
    expressions: OnceLock<ExpressionIndex>,
    memo: Memo,
    profile_rows: Mutex<Option<ProfileCache>>,
    /// Whether each lazily computed part was replayed from the saved index.
    pub replayed: Mutex<BTreeSet<&'static str>>,
}

impl std::fmt::Debug for Project {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Project")
            .field("models", &self.pipeline.models.len())
            .field("sources", &self.pipeline.sources.len())
            .finish()
    }
}

impl Project {
    /// Per-call analysis context with no project files or saved table observations.
    pub(crate) fn draft(settings: Arc<Settings>, inputs: Arc<Inputs>) -> Self {
        let mut project = Self::new(Pipeline::default(), settings).with_inputs(inputs);
        project.draft_only = true;
        project
    }

    pub fn new(pipeline: Pipeline, settings: Arc<Settings>) -> Self {
        Project::with_saved(pipeline, settings, Saved::default())
    }

    /// Use only the pipeline for tools that normally supplement it with saved profiles
    /// or crosswalks. Callers must still select tools that need no other external inputs.
    pub fn without_saved_profiles_and_equivalences(pipeline: Pipeline) -> Self {
        let mut project = Self::new(pipeline, Arc::new(Settings::default()));
        project.load_saved_profiles_and_equivalences = false;
        project
    }

    pub fn with_saved(pipeline: Pipeline, settings: Arc<Settings>, saved: Saved) -> Self {
        Project {
            draft_only: false,
            pipeline,
            settings,
            inputs: Arc::new(Inputs::default()),
            saved,
            load_saved_profiles_and_equivalences: true,
            profiles: OnceLock::new(),
            model_profiles: Mutex::new(HashMap::new()),
            roles: OnceLock::new(),
            model_roles: Mutex::new(HashMap::new()),
            downstream: OnceLock::new(),
            order: OnceLock::new(),
            dead: OnceLock::new(),
            tables: OnceLock::new(),
            claims: OnceLock::new(),
            declared: OnceLock::new(),
            snapshot: OnceLock::new(),
            types: OnceLock::new(),
            expressions: OnceLock::new(),
            memo: Mutex::new(HashMap::new()),
            profile_rows: Mutex::new(None),
            replayed: Mutex::new(BTreeSet::new()),
        }
    }

    /// The same project with these inputs.
    pub fn with_inputs(mut self, inputs: Arc<Inputs>) -> Self {
        self.inputs = inputs;
        self
    }

    pub fn boundary(&self) -> Option<Arc<Result<kumosql_pipeline::boundary::Boundary, String>>> {
        use kumosql_pipeline::boundary::{build_boundary, read_boundary_file};
        let path = self.inputs.boundary.as_ref()?;
        Some(self.memo("boundary", || {
            read_boundary_file(path)
                .and_then(|spec| build_boundary(spec, &self.pipeline))
                .map_err(|error| error.to_string())
        }))
    }

    /// Where an unexpected failure is logged (`ui.log` in the data folder, never in the project).
    pub fn ui_log(&self) -> Option<PathBuf> {
        crate::failure::log_file(self.inputs.data_dir.as_deref(), self.root())
    }

    fn mark_replayed(&self, part: &'static str) {
        if let Ok(mut replayed) = self.replayed.lock() {
            replayed.insert(part);
        }
    }

    /// A tool's own cache, computed once per loaded project.
    pub fn memo<T: Any + Send + Sync>(
        &self,
        key: &'static str,
        compute: impl FnOnce() -> T,
    ) -> Arc<T> {
        if let Some(found) = self.memo.lock().ok().and_then(|m| m.get(key).cloned()) {
            if let Ok(value) = found.downcast::<T>() {
                return value;
            }
        }
        let value = Arc::new(compute());
        if let Ok(mut memo) = self.memo.lock() {
            memo.insert(key, value.clone());
        }
        value
    }

    pub fn root(&self) -> Option<&Path> {
        self.settings.root.as_deref()
    }

    // ------------------------------------------------------------- analyses

    /// One-hop lineage of every output column.
    pub fn records(&self) -> &BTreeMap<ColumnRef, ColumnLineage> {
        self.pipeline.explain_lineage()
    }

    /// Grain, row scope and column meanings of every model, with stated grains filling what the
    /// queries leave unknown (a model's own query always wins).
    pub fn profiles(&self) -> &BTreeMap<String, TableProfile> {
        self.profiles.get_or_init(|| {
            if let Some(saved) = &self.saved.profiles {
                self.mark_replayed("profiles");
                return saved.clone();
            }
            let declared = self.declared_grain();
            let profiles = profile_pipeline(&self.pipeline, declared);
            let extra: DeclaredGrains = self
                .grain_claims()
                .iter()
                .filter(|(key, claim)| {
                    claim.in_project
                        && self.pipeline.models.contains_key(*key)
                        && profiles.get(*key).is_some_and(|p| !p.grain.known())
                        && !declared.contains_key(*key)
                })
                .map(|(key, claim)| {
                    (
                        key.clone(),
                        DeclaredGrain::new(claim.keys.clone(), claim.origin.clone()),
                    )
                })
                .collect();
            if extra.is_empty() {
                profiles
            } else {
                let mut all = declared.clone();
                all.extend(extra);
                profile_pipeline(&self.pipeline, &all)
            }
        })
    }

    /// Profile of one model, using the full-project cache when already built, otherwise profiling
    /// only this model and its upstream dependencies.
    pub fn profile_of(&self, key: &str) -> Option<TableProfile> {
        if let Some(all) = self.profiles.get() {
            return all.get(key).cloned();
        }
        if let Some(saved) = &self.saved.profiles {
            self.mark_replayed("profiles");
            return saved.get(key).cloned();
        }
        if let Ok(cache) = self.model_profiles.lock() {
            if let Some(found) = cache.get(key) {
                return found.clone();
            }
        }
        let declared = self.declared_grain();
        let mut combined = declared.clone();
        for (model_key, claim) in self.grain_claims() {
            if claim.in_project
                && self.pipeline.models.contains_key(model_key)
                && !combined.contains_key(model_key)
            {
                combined.insert(
                    model_key.clone(),
                    DeclaredGrain::new(claim.keys.clone(), claim.origin.clone()),
                );
            }
        }
        let found = profile_model(&self.pipeline, key, &combined);
        if let Ok(mut cache) = self.model_profiles.lock() {
            cache.insert(key.to_string(), found.clone());
        }
        found
    }

    pub fn roles(&self) -> &BTreeMap<String, TableRole> {
        self.roles.get_or_init(|| {
            if let Some(saved) = &self.saved.roles {
                self.mark_replayed("roles");
                return saved.clone();
            }
            infer_roles(&self.pipeline, &RoleOptions::default())
        })
    }

    /// Role of one table, using the full-project cache when already built, otherwise inspecting
    /// only its direct readers.
    pub fn role_of(&self, key: &str) -> Option<TableRole> {
        if let Some(all) = self.roles.get() {
            return all.get(key).cloned();
        }
        if let Some(saved) = &self.saved.roles {
            self.mark_replayed("roles");
            return saved.get(key).cloned();
        }
        if let Ok(cache) = self.model_roles.lock() {
            if let Some(found) = cache.get(key) {
                return found.clone();
            }
        }
        let found = infer_role_of(&self.pipeline, key, &RoleOptions::default());
        if let Ok(mut cache) = self.model_roles.lock() {
            cache.insert(key.to_string(), found.clone());
        }
        found
    }

    pub fn downstream(&self) -> &BTreeMap<String, BTreeSet<String>> {
        self.downstream.get_or_init(|| self.pipeline.downstream())
    }

    pub fn readers(&self, key: &str) -> Vec<String> {
        self.downstream()
            .get(key)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn reads(&self, key: &str) -> Vec<String> {
        self.pipeline
            .upstream()
            .get(key)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Each model's place in dependency order.
    pub fn order(&self) -> &HashMap<String, usize> {
        self.order.get_or_init(|| {
            self.pipeline
                .topological_order()
                .iter()
                .enumerate()
                .map(|(i, k)| (k.clone(), i))
                .collect()
        })
    }

    pub fn dead_columns(&self) -> &BTreeMap<String, Vec<String>> {
        self.dead.get_or_init(|| self.pipeline.dead_columns())
    }

    /// Unused output columns of one model, using the full-project cache when already built,
    /// otherwise checking only this model and its direct readers.
    pub fn dead_columns_of(&self, key: &str) -> Vec<String> {
        if let Some(all) = self.dead.get() {
            return all.get(key).cloned().unwrap_or_default();
        }
        self.pipeline.dead_columns_of(key)
    }

    /// The normalized sub-expressions of every model (built once; saved parts are reused).
    pub fn expression_index(&self) -> &ExpressionIndex {
        self.expressions.get_or_init(|| {
            let index =
                expression_search::build_index(&self.pipeline, self.saved.expressions.as_ref());
            if self.saved.expressions.is_some() {
                self.mark_replayed("expressions");
            }
            index
        })
    }

    /// Column types of every table, carried through the models in dependency order.
    pub fn column_types(&self) -> &crate::types::ColumnTypes {
        self.types
            .get_or_init(|| crate::types::ColumnTypes::build(self))
    }

    /// The columns a table outputs (a model) or declares (a source).
    pub fn columns_of(&self, key: &str) -> Vec<String> {
        if self.pipeline.models.contains_key(key) {
            self.pipeline.output_columns(key)
        } else {
            self.pipeline
                .source_schema
                .get(key)
                .map(|c| c.keys().cloned().collect())
                .unwrap_or_default()
        }
    }

    // ---------------------------------------------------------------- names

    /// Every table key the project knows (models and declared sources).
    pub fn tables(&self) -> &BTreeSet<String> {
        self.tables.get_or_init(|| {
            self.pipeline
                .models
                .keys()
                .chain(self.pipeline.sources.keys())
                .cloned()
                .collect()
        })
    }

    pub fn is_model(&self, key: &str) -> bool {
        self.pipeline.models.contains_key(key)
    }

    /// The table key for what an agent wrote, and when there is none, up to five close keys.
    ///
    /// Accepts a full key, `dataset.table` or the bare table name, in any case, with or without
    /// backticks. A name that matches several tables is not guessed.
    pub fn resolve(&self, text: &str) -> (Option<String>, Vec<String>) {
        let name = text.trim().trim_matches('`').trim();
        if name.is_empty() {
            return (None, Vec::new());
        }
        let tables = self.tables();
        if tables.contains(name) {
            return (Some(name.to_string()), Vec::new());
        }
        if let Some(found) = self.pipeline.resolve(name) {
            if tables.contains(&found) {
                return (Some(found), Vec::new());
            }
        }
        let folded = name.to_lowercase();
        let exact: Vec<&String> = tables
            .iter()
            .filter(|k| k.to_lowercase() == folded)
            .collect();
        if exact.len() == 1 {
            return (Some(exact[0].clone()), Vec::new());
        }
        let parts = folded.split('.').count();
        let mut tails: Vec<String> = tables
            .iter()
            .filter(|k| tail(&k.to_lowercase(), parts) == folded && k.split('.').count() >= parts)
            .cloned()
            .collect();
        if tails.len() == 1 {
            return (tails.pop(), Vec::new());
        }
        if !tails.is_empty() {
            tails.sort();
            tails.truncate(5);
            return (None, tails);
        }
        (None, close_names(&folded, tables))
    }

    /// The key of the table an agent named, or a refusal that offers the close ones.
    pub fn need_table(&self, text: &str) -> Result<String, ToolError> {
        let (key, close) = self.resolve(text);
        if let Some(key) = key {
            return Ok(key);
        }
        if !close.is_empty() {
            let step = if close.len() > 1 {
                format!(
                    "Did you mean {}? {} other close name{} in candidates; any table is accepted as a table name, dataset.table or the full key.",
                    close[0],
                    close.len() - 1,
                    if close.len() == 2 { "" } else { "s" }
                )
            } else {
                format!("Use {}.", close[0])
            };
            return Err(
                ToolError::new(format!("no single table matches {:?}", clip(text, 80)))
                    .with("candidates", close)
                    .with_next(step),
            );
        }
        Err(ToolError::new(format!("no table named {:?} in this project", clip(text, 80))).with_next(
            "Check the spelling; a table is a model of the project or a declared source. Names may be given as table, dataset.table or the full key.",
        ))
    }

    /// The output column (and STRUCT field path) an agent named, matched in any case.
    pub fn need_column(&self, key: &str, text: &str) -> Result<(String, Vec<String>), ToolError> {
        let known = self.columns_of(key);
        let name = text.trim().trim_matches('`');
        let find = |n: &str| known.iter().find(|c| c.eq_ignore_ascii_case(n)).cloned();
        if let Some(found) = find(name) {
            return Ok((found, Vec::new()));
        }
        if let Some((head, rest)) = name.split_once('.') {
            if let Some(found) = find(head) {
                return Ok((found, rest.split('.').map(str::to_string).collect()));
            }
        }
        if known.is_empty() {
            return Err(ToolError::new(format!("the columns of {key} are not known")).with_next(
                "The project does not define this table's columns; pass a source schema with --source-schema.",
            ));
        }
        let lower = name.to_lowercase();
        let mut close: Vec<String> = known
            .iter()
            .filter(|c| c.to_lowercase().contains(&lower))
            .take(8)
            .cloned()
            .collect();
        if close.is_empty() {
            close = known.iter().take(8).cloned().collect();
        }
        Err(
            ToolError::new(format!("{key} has no column {:?}", clip(name, 60)))
                .with("columns", known.len())
                .with_next(format!(
                    "Its columns include: {} ({} in all).",
                    close.join(", "),
                    known.len()
                )),
        )
    }

    /// `project.dataset.table` of a project table (defaults filled in), else the key.
    pub fn physical_name(&self, key: &str) -> String {
        if let Some(model) = self.pipeline.models.get(key) {
            let t = &model.target;
            let project = if t.database.is_empty() {
                self.pipeline.default_project.as_str()
            } else {
                t.database.as_str()
            };
            let dataset = if t.schema.is_empty() {
                self.pipeline.default_dataset.as_str()
            } else {
                t.schema.as_str()
            };
            if !project.is_empty() && !dataset.is_empty() && !t.name.is_empty() {
                return format!("{project}.{dataset}.{}", t.name);
            }
        }
        key.to_string()
    }

    /// The model's file, written with `/`.
    pub fn file_of(&self, key: &str) -> Option<String> {
        self.pipeline
            .models
            .get(key)
            .and_then(|m| m.path.as_deref())
            .map(posix)
    }

    // ----------------------------------------------------------------- grain

    /// Where a grain the project does not show comes from: one claim per table, keyed by project
    /// key or, for a warehouse table outside the project, its lower-case name.
    pub fn grain_claims(&self) -> &BTreeMap<String, GrainClaim> {
        self.claims.get_or_init(|| {
            let docs: Vec<_> = self
                .settings
                .docs
                .iter()
                .flat_map(|f| kumosql_pipeline::docs_keys::read_folder(f))
                .collect();
            let malloy: Vec<_> = self
                .settings
                .malloy
                .iter()
                .flat_map(|f| kumosql_pipeline::malloy::read_folder(f))
                .collect();
            let resolve = |text: &str| self.resolve(text).0;
            let mut claims = source_grain::collect(&self.pipeline, &resolve, &docs, &malloy);
            for (text, columns) in &self.settings.assume_grain {
                match self.resolve(text).0 {
                    Some(key) => claims.push(GrainClaim {
                        table: key,
                        keys: columns.clone(),
                        origin: "--assume-grain".into(),
                        kind: ClaimKind::Assume,
                        in_project: true,
                    }),
                    None if text.contains('.') => claims.push(GrainClaim {
                        table: text.trim_matches('`').to_string(),
                        keys: columns.clone(),
                        origin: "--assume-grain".into(),
                        kind: ClaimKind::Assume,
                        in_project: false,
                    }),
                    None => {}
                }
            }
            let usable: Vec<GrainClaim> = claims
                .into_iter()
                .filter(|claim| {
                    if !claim.in_project {
                        return true;
                    }
                    let have: BTreeSet<String> = self
                        .columns_of(&claim.table)
                        .iter()
                        .map(|c| c.to_lowercase())
                        .collect();
                    let missing: Vec<&String> = claim
                        .keys
                        .iter()
                        .filter(|c| !have.is_empty() && !have.contains(&c.to_lowercase()))
                        .collect();
                    if !missing.is_empty() {
                        crate::log(&format!(
                            "grain of {} ({}): not columns of the table: {}",
                            claim.table,
                            claim.origin,
                            missing
                                .iter()
                                .map(|s| s.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                        return false;
                    }
                    true
                })
                .collect();
            source_grain::best(&usable)
        })
    }

    pub fn grain_claim(&self, key: &str) -> Option<&GrainClaim> {
        self.grain_claims()
            .get(key)
            .or_else(|| self.grain_claims().get(&key.to_lowercase()))
    }

    /// The grains declared for tables: stated grains of sources, and `--assume-grain` for any
    /// table (a model's output columns are checked; a name that matches nothing is dropped with
    /// a line on stderr).
    pub fn declared_grain(&self) -> &DeclaredGrains {
        self.declared.get_or_init(|| {
            let mut found: DeclaredGrains = self
                .grain_claims()
                .iter()
                .filter(|(key, claim)| claim.in_project && self.pipeline.sources.contains_key(*key))
                .map(|(key, claim)| {
                    (
                        key.clone(),
                        DeclaredGrain::new(claim.keys.clone(), claim.origin.clone()),
                    )
                })
                .collect();
            for (text, columns) in &self.settings.assume_grain {
                let Some(key) = self.resolve(text).0 else {
                    crate::log(&format!(
                        "--assume-grain names no table of the project: {text}"
                    ));
                    continue;
                };
                if self.is_model(&key) {
                    let have: BTreeSet<String> = self
                        .pipeline
                        .output_columns(&key)
                        .iter()
                        .map(|c| c.to_lowercase())
                        .collect();
                    let missing: Vec<&String> = columns
                        .iter()
                        .filter(|c| !have.contains(&c.to_lowercase()))
                        .collect();
                    if !missing.is_empty() {
                        crate::log(&format!(
                            "--assume-grain {text}: not output columns of the model: {}",
                            missing
                                .iter()
                                .map(|s| s.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ));
                        continue;
                    }
                }
                found.insert(key, DeclaredGrain::new(columns.clone(), "--assume-grain"));
            }
            found
        })
    }

    /// Where a table's grain comes from, in words.
    pub fn grain_origin(&self, key: &str, grain: &Grain) -> Option<String> {
        match grain.status {
            GrainStatus::Derived => {
                for read in self.reads(key) {
                    if let Some(claim) = self.grain_claim(&read) {
                        return Some(format!(
                            "derived from the query over {}, whose grain is stated by {}",
                            bare(&read),
                            claim.origin
                        ));
                    }
                }
                Some("derived from the query".into())
            }
            GrainStatus::Unknown => None,
            GrainStatus::Declared => {
                let wanted: BTreeSet<String> =
                    grain.keys.iter().map(|k| k.to_lowercase()).collect();
                if let Some(claim) = self.grain_claim(key) {
                    let keys: BTreeSet<String> =
                        claim.keys.iter().map(|k| k.to_lowercase()).collect();
                    if keys == wanted {
                        return Some(claim.origin.clone());
                    }
                }
                if let Some(model) = self.pipeline.models.get(key) {
                    if model.unique_keys.iter().any(|k| {
                        k.iter().map(|c| c.to_lowercase()).collect::<BTreeSet<_>>() == wanted
                    }) {
                        return Some(format!("declared uniqueKey on model {}", bare(key)));
                    }
                }
                Some(
                    grain
                        .origin
                        .clone()
                        .unwrap_or_else(|| "--assume-grain".into()),
                )
            }
        }
    }

    /// The grain of a table: the profile's for a model, a stated grain for a source.
    pub fn grain_keys(&self, key: &str) -> Option<Vec<String>> {
        if let Some(profile) = self.profiles().get(key) {
            if profile.grain.known() {
                return Some(profile.grain.keys.clone());
            }
        }
        self.grain_claim(key).map(|c| c.keys.clone())
    }

    // ------------------------------------------------------- schema snapshot

    /// The schema snapshot the server was started with, read once (only rows of tables the
    /// project uses are kept); a file that cannot be read sets [`Project::snapshot_error`].
    pub fn snapshot(&self) -> Option<&SchemaSnapshot> {
        self.snapshot_state().0.as_ref()
    }

    pub fn snapshot_error(&self) -> Option<&str> {
        self.snapshot_state().1.as_deref()
    }

    fn snapshot_state(&self) -> &(Option<SchemaSnapshot>, Option<String>) {
        self.snapshot.get_or_init(|| {
            let Some(path) = &self.settings.schema_snapshot else {
                return (None, None);
            };
            let names: BTreeSet<String> = self
                .tables()
                .iter()
                .map(|k| bare(k).to_lowercase())
                .collect();
            let keep = move |_catalog: &str, _schema: &str, table: &str| {
                names.contains(&table.to_lowercase())
            };
            match kumosql_types::load_schema_snapshot(path, Some(&keep)) {
                Ok(snapshot) => (Some(snapshot), None),
                Err(e) => (None, Some(e.to_string())),
            }
        })
    }

    /// The snapshot rows of a project table, when the snapshot lists exactly that table.
    pub fn snapshot_columns(&self, key: &str) -> Option<&[kumosql_types::SnapshotColumn]> {
        let snapshot = self.snapshot()?;
        snapshot
            .columns_of(&self.physical_name(key))
            .or_else(|| snapshot.columns_of(key))
    }

    /// `Some(true)` when `key.column` may be NULL, `Some(false)` when it never is, `None` when not
    /// known: the snapshot first, then what the model's query proves.
    pub fn column_is_nullable(&self, key: &str, column: &str) -> Option<bool> {
        if let Some(rows) = self.snapshot_columns(key) {
            if let Some(row) = rows.iter().find(|r| r.column.eq_ignore_ascii_case(column)) {
                if row.is_nullable.is_some() {
                    return row.is_nullable;
                }
            }
        }
        if self.is_model(key) {
            let facts = crate::facts::model_facts(self, key);
            if facts.never_null_inferred(column) {
                return Some(false);
            }
        }
        None
    }

    // --------------------------------------------------- saved data profiles

    fn profile_signature(&self) -> Vec<(String, u64, u64)> {
        let mut out = Vec::new();
        for folder in [
            self.settings.profiles_dir.clone(),
            self.settings.profiles_dir.join("join-profiles"),
        ] {
            if let Ok(entries) = kumosql_core::fs_paths::read_dir(&folder) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().is_some_and(|e| e == "json") {
                        if let Ok(meta) = entry.metadata() {
                            let modified = meta
                                .modified()
                                .ok()
                                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_nanos() as u64)
                                .unwrap_or(0);
                            out.push((path.to_string_lossy().into_owned(), modified, meta.len()));
                        }
                    }
                }
            }
        }
        out.sort();
        out
    }

    /// The saved profile rows and key observations, read again only when a file changed.
    fn saved_profiles(&self) -> (Arc<Vec<Value>>, Arc<Vec<KeyObservation>>) {
        if !self.load_saved_profiles_and_equivalences {
            return Default::default();
        }
        let signature = self.profile_signature();
        let mut cached = match self.profile_rows.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some((sig, rows, observations)) = cached.as_ref() {
            if *sig == signature {
                return (rows.clone(), observations.clone());
            }
        }
        let dir = &self.settings.profiles_dir;
        let rows = data_profile::list_profiles(dir);
        let mut observations = Vec::new();
        for row in &rows {
            if let Some(name) = row["name"].as_str() {
                if let Ok(profile) = data_profile::load_profile(name, dir) {
                    observations.extend(data_profile::observations_from_profile(&profile, name));
                }
            }
        }
        for record in data_profile::load_joins(dir) {
            observations.extend(data_profile::observations_from_join(&record));
        }
        let rows = Arc::new(rows);
        let observations = Arc::new(observations);
        *cached = Some((signature, rows.clone(), observations.clone()));
        (rows, observations)
    }

    /// The newest saved data profile of table `key`, or `None`.
    pub fn saved_profile(&self, key: &str) -> Option<Value> {
        let (rows, _) = self.saved_profiles();
        let wanted: BTreeSet<String> = [key.to_lowercase(), self.physical_name(key).to_lowercase()]
            .into_iter()
            .collect();
        rows.iter()
            .filter(|row| {
                row["table"]
                    .as_str()
                    .is_some_and(|t| wanted.contains(&t.trim_matches('`').to_lowercase()))
            })
            .max_by(|a, b| a["generated_at"].as_str().cmp(&b["generated_at"].as_str()))
            .cloned()
    }

    /// Key measurements in the saved data profiles and join profiles.
    pub fn key_observations(&self) -> Arc<Vec<KeyObservation>> {
        if self.draft_only {
            return Arc::default();
        }
        self.saved_profiles().1
    }

    /// The folder saved profiles go to, or `None` when it lies inside the project: the server
    /// never writes into the repository.
    pub fn profile_folder_outside_project(&self) -> Option<PathBuf> {
        let folder = &self.settings.profiles_dir;
        match self.root() {
            Some(root) if crate::cache::is_inside(folder, root) => None,
            _ => Some(folder.clone()),
        }
    }
}

/// difflib's `SequenceMatcher.ratio()`: twice the matched characters over the total length.
pub fn ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    2.0 * matched(&a, &b) as f64 / total as f64
}

fn matched(a: &[char], b: &[char]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    // the longest common block, then the same on both sides of it (Ratcliff/Obershelp)
    let (mut best, mut at_a, mut at_b) = (0, 0, 0);
    let mut previous = vec![0usize; b.len() + 1];
    for i in 1..=a.len() {
        let mut current = vec![0usize; b.len() + 1];
        for j in 1..=b.len() {
            if a[i - 1] == b[j - 1] {
                current[j] = previous[j - 1] + 1;
                if current[j] > best {
                    best = current[j];
                    at_a = i - best;
                    at_b = j - best;
                }
            }
        }
        previous = current;
    }
    if best == 0 {
        return 0;
    }
    best + matched(&a[..at_a], &b[..at_b]) + matched(&a[at_a + best..], &b[at_b + best..])
}

/// Up to five table keys near `folded`, the closest first.
fn close_names(folded: &str, tables: &BTreeSet<String>) -> Vec<String> {
    let last = folded.rsplit('.').next().unwrap_or(folded).to_string();
    let mut by_tail: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for key in tables {
        by_tail
            .entry(bare(key).to_lowercase())
            .or_default()
            .push(key.clone());
    }
    let mut scored: Vec<(f64, String)> = by_tail
        .keys()
        .map(|t| (ratio(&last, t), t.clone()))
        .filter(|(score, t)| *score >= 0.6 || (!last.is_empty() && t.contains(&last)))
        .collect();
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let mut found = Vec::new();
    for (_, t) in scored.into_iter().take(5) {
        let mut keys = by_tail[&t].clone();
        keys.sort();
        found.extend(keys);
    }
    found.truncate(5);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_matches_difflib() {
        assert!((ratio("orders", "orders") - 1.0).abs() < 1e-9);
        assert!((ratio("ordrs", "orders") - 10.0 / 11.0).abs() < 1e-9);
        assert_eq!(ratio("abc", "xyz"), 0.0);
    }
}
