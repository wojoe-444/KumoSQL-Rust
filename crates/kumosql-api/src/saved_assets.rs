//! The saved asset index and table renames: `kumosql asset-index add`, `refresh`, `show` and
//! `ask`, `kumosql rename-asset`, and `kumosql report-dependencies`, which writes an input of it.
//!
//! The index is one local JSON file: which code, workbooks, notebooks, job history and docs name
//! which table. It holds the paths of what was read, table and column names, and the identities
//! of job history (hashed with [`AssetSources::hash_principals`]); it never holds query text.
//! Nothing is sent anywhere. `kumosql mcp serve --asset-index FILE` answers from the same file.
//!
//! [`asset_index_add`] and [`asset_index_refresh`] write the index file and nothing else, once,
//! after every source was read. [`rename_asset`] writes files only with [`RenameAction::Apply`],
//! after checking that none changed since the plan was made. [`report_dependencies`] writes only
//! the new file it is given.
//!
//! An error names the argument and never a table; a report does.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::GateResult;
use kumosql_assets::answer::{self, ToolError};
use kumosql_assets::asset_index::openmetadata::{import_mapped_openmetadata, OpenMetadataRecords};
use kumosql_assets::asset_index::rename::{self as renaming, CheckOptions, PlanOptions};
use kumosql_assets::asset_index::reports::ReportDependencies;
use kumosql_assets::asset_index::{
    default_index_path, ingest, sources_report, Asker, AssetIndex, AssetIndexError, IngestError,
    RenameError,
};
use kumosql_assets::fsutil;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::{display_name, require_file, CliError, Command, Envelope, ErrorKind, Output};

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

// ------------------------------------------------------------------ the index file

/// The index file: the one given, or `asset-index/assets.json` in the KumoSQL data folder.
fn index_file(given: Option<&Path>) -> PathBuf {
    given.map_or_else(default_index_path, Path::to_path_buf)
}

/// The store's messages name the file by its last part and quote nothing it holds, except the
/// JSON reader's own words, which are left out.
fn index_error(error: AssetIndexError) -> CliError {
    let message = error.0;
    match message.split_once(" is not a readable asset index") {
        Some((name, _)) => bad_input(format!("{name} is not a readable asset index")),
        None => bad_input(message),
    }
}

pub(crate) fn read_index(given: Option<&Path>) -> Result<AssetIndex, CliError> {
    let path = index_file(given);
    if !path.exists() {
        return Err(CliError::new(
            ErrorKind::NotFound,
            format!(
                "there is no asset index {}; make one with kumosql asset-index add",
                display_name(&path)
            ),
        ));
    }
    require_file(&path, "asset index")?;
    AssetIndex::open_read_only(&path).map_err(index_error)
}

/// The index to change, detached from its file: sources are read into memory, and
/// [`write_index`] writes the file once at the end, so a source that fails leaves it as it was.
fn open_index(path: &Path, hash_principals: Option<bool>) -> Result<AssetIndex, CliError> {
    let mut index = if path.exists() {
        require_file(path, "asset index")?;
        AssetIndex::open(path, hash_principals).map_err(index_error)?
    } else {
        let mut new = AssetIndex::in_memory();
        if hash_principals == Some(true) {
            new.data.meta.principal_storage = "hashed".into();
        }
        new
    };
    index.path = None;
    Ok(index)
}

fn write_index(index: &mut AssetIndex, path: &Path) -> Result<(), CliError> {
    let failed = || {
        CliError::new(
            ErrorKind::NotReadable,
            format!(
                "the asset index {} could not be written",
                display_name(path)
            ),
        )
    };
    if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(folder).map_err(|_| failed())?;
    }
    index.path = Some(path.to_path_buf());
    index.commit().map_err(|_| failed())
}

// ------------------------------------------------------------------ add and refresh

/// The sources [`asset_index_add`] reads. A source that is in the index already is replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct AssetSources {
    /// The index file (default: in the KumoSQL data folder).
    pub index: Option<PathBuf>,
    /// Dataform projects, or compiled graphs (`dataform compile --json`).
    pub dataform: Vec<PathBuf>,
    /// The column types of the projects' source tables.
    pub schema: Option<PathBuf>,
    /// Folders of scheduled-query SQL files.
    pub sql_jobs: Vec<PathBuf>,
    /// The manifest of the one folder in `sql_jobs`: destinations, schedules and owners.
    pub manifest: Option<PathBuf>,
    /// Exports of `INFORMATION_SCHEMA.JOBS` rows or job resources.
    pub job_history: Vec<PathBuf>,
    /// Projects the job history covers completely.
    pub covers: Vec<String>,
    /// `PROJECT=REASON`: projects whose job history could not be exported.
    pub unavailable: Vec<String>,
    /// Tableau workbooks, or folders of them.
    pub workbooks: Vec<PathBuf>,
    /// Jupyter notebooks, or folders of them.
    pub notebooks: Vec<PathBuf>,
    /// Boundary files: producers and consumers outside the code.
    pub boundary: Vec<PathBuf>,
    /// Folders of documentation, searched for table names.
    pub docs: Vec<PathBuf>,
    /// Report dependency files.
    pub reports: Vec<PathBuf>,
    /// The project and dataset of table names that leave them out, in SQL jobs, job history and
    /// notebooks.
    pub project: Option<String>,
    pub dataset: Option<String>,
    /// More folders to search for the names of the projects' and SQL jobs' tables.
    pub scan: Vec<PathBuf>,
    /// Ask git when each file last changed and by whom.
    pub git: bool,
    /// Store the identities of job history as salted hashes. Only for a new index.
    pub hash_principals: bool,
}

/// One source [`asset_index_add`] read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AddedSource {
    pub kind: &'static str,
    /// The file or folder, by its last part.
    pub name: String,
    /// What was found in it: counts by kind.
    pub summary: Map<String, Value>,
}

/// The report of [`asset_index_add`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssetIndexAddOutput {
    /// The index file.
    pub index: String,
    pub added: Vec<AddedSource>,
    /// The files searched for table names, and how many were found.
    pub references: Map<String, Value>,
    /// The tables the index knows now.
    pub tables: usize,
}

/// An error naming the `role` of a path that does not exist.
pub(crate) fn require_path(path: &Path, role: &str) -> Result<(), CliError> {
    if path.exists() {
        return Ok(());
    }
    Err(CliError::new(
        ErrorKind::NotFound,
        format!("the {role} {} does not exist", display_name(path)),
    ))
}

/// Why a source could not be read. The reader's message can quote the file, so only the ones
/// that name nothing but the file are passed on.
fn source_error(kind: &str, path: &Path, error: IngestError) -> CliError {
    let name = display_name(path);
    let message = error.0;
    if message.ends_with(" is not valid YAML or JSON") || message.ends_with(" is not a folder") {
        return bad_input(message);
    }
    if message.contains(" cannot be read as job history") {
        return bad_input(format!(
            "{name} cannot be read as job history: give INFORMATION_SCHEMA.JOBS rows or job resources as JSON, JSON lines or CSV"
        ));
    }
    if message.starts_with("the source schema file ") {
        return CliError::new(
            ErrorKind::BadSchemaFile,
            "the schema file could not be read as a table schema",
        );
    }
    bad_input(format!("the {kind} {name} could not be read"))
}

fn found_in(summary: Map<String, Value>) -> Map<String, Value> {
    summary
        .into_iter()
        .filter(|(_, v)| v.is_number() || v.is_boolean())
        .collect()
}

/// `kumosql asset-index add`: read sources into the index file, which is made when missing.
///
/// Every path is recorded in its absolute form, so [`asset_index_refresh`] can read it again from
/// any folder.
pub fn asset_index_add(args: &AssetSources) -> Result<Envelope<AssetIndexAddOutput>, CliError> {
    let absolute = |path: &PathBuf| fsutil::absolute(path);
    let lists: [(&str, &[PathBuf]); 9] = [
        ("Dataform project", &args.dataform),
        ("SQL job folder", &args.sql_jobs),
        ("job history export", &args.job_history),
        ("workbook", &args.workbooks),
        ("notebook", &args.notebooks),
        ("boundary file", &args.boundary),
        ("docs folder", &args.docs),
        ("report dependency file", &args.reports),
        ("folder to scan", &args.scan),
    ];
    for (role, paths) in lists {
        for path in paths {
            require_path(path, role)?;
        }
    }
    if lists[..8].iter().all(|(_, paths)| paths.is_empty()) && args.unavailable.is_empty() {
        return Err(bad_args(
            "give at least one source: --dataform, --sql-jobs, --job-history, --unavailable, --workbooks, --notebooks, --boundary, --docs or --reports",
        ));
    }
    if let Some(schema) = &args.schema {
        require_file(schema, "schema file")?;
    }
    if let Some(manifest) = &args.manifest {
        require_file(manifest, "job manifest")?;
        if args.sql_jobs.len() != 1 {
            return Err(bad_args("--manifest describes one --sql-jobs folder"));
        }
    }
    let mut unavailable = BTreeMap::new();
    for entry in &args.unavailable {
        let (project, reason) = entry.split_once('=').unwrap_or((entry, ""));
        if project.trim().is_empty() {
            return Err(bad_args("--unavailable takes PROJECT=REASON"));
        }
        unavailable.insert(project.trim().to_string(), reason.trim().to_string());
    }

    let path = index_file(args.index.as_deref());
    let mut index = open_index(&path, args.hash_principals.then_some(true))?;
    let project = args.project.as_deref().unwrap_or_default();
    let dataset = args.dataset.as_deref().unwrap_or_default();
    let schema = args.schema.as_ref().map(absolute);
    let manifest = args.manifest.as_ref().map(absolute);
    let scan: Vec<PathBuf> = args.scan.iter().map(absolute).collect();
    let mut added = Vec::new();
    let mut done = |kind: &'static str, path: &Path, summary: Map<String, Value>| {
        added.push(AddedSource {
            kind,
            name: display_name(path),
            summary: found_in(summary),
        });
    };

    for root in &args.dataform {
        // the project can be in a subfolder, as for every command that takes a project
        let folder = if root.is_dir() {
            let ignore = crate::project_scan::configured_ignore();
            root.join(crate::project_scan::find_project(root, &ignore)?.folder)
        } else {
            root.clone()
        };
        let read = ingest::ingest_dataform(
            &mut index,
            &absolute(&folder),
            schema.as_deref(),
            args.git,
            &scan,
        )
        .map_err(|e| source_error("Dataform project", root, e))?;
        done("dataform", root, read);
    }
    for folder in &args.sql_jobs {
        let read = ingest::ingest_sql_jobs(
            &mut index,
            &absolute(folder),
            manifest.as_deref(),
            project,
            dataset,
            args.git,
            &scan,
        )
        .map_err(|e| source_error("SQL job folder", folder, e))?;
        done("sql_jobs", folder, read);
    }
    for file in &args.job_history {
        let read = ingest::ingest_jobs(
            &mut index,
            Some(&absolute(file)),
            project,
            &args.covers,
            &unavailable,
        )
        .map_err(|e| source_error("job history export", file, e))?;
        done("job_history", file, read);
    }
    if args.job_history.is_empty() && !unavailable.is_empty() {
        let read = ingest::ingest_jobs(&mut index, None, project, &args.covers, &unavailable)
            .map_err(|e| source_error("job history", Path::new("coverage"), e))?;
        done("job_history", Path::new("coverage"), read);
    }
    if !args.workbooks.is_empty() {
        // one source per path, so that adding one again replaces that one
        for file in &args.workbooks {
            let read = ingest::ingest_workbooks(&mut index, &[absolute(file)])
                .map_err(|e| source_error("workbook", file, e))?;
            done("workbook", file, read);
        }
    }
    if let Some(first) = args.notebooks.first() {
        // together: a CALL in one notebook can run a procedure another one defines
        let files: Vec<PathBuf> = args.notebooks.iter().map(absolute).collect();
        let read = ingest::ingest_notebooks(&mut index, &files, project, dataset)
            .map_err(|e| source_error("notebook", first, e))?;
        done("notebooks", first, read);
    }
    for file in &args.boundary {
        let read = ingest::ingest_boundary(&mut index, &absolute(file))
            .map_err(|e| source_error("boundary file", file, e))?;
        done("boundary", file, read);
    }
    for folder in &args.docs {
        let read = ingest::ingest_docs(&mut index, &absolute(folder))
            .map_err(|e| source_error("docs folder", folder, e))?;
        done("docs", folder, read);
    }
    for file in &args.reports {
        require_file(file, "report dependency file")?;
        let failed = || {
            bad_input(format!(
                "{} is not a report dependency file (version 1 JSON)",
                display_name(file)
            ))
        };
        let reports = ReportDependencies::read_json(file).map_err(|_| failed())?;
        index
            .import_report_dependencies(&fsutil::posix(&absolute(file)), &reports)
            .map_err(|_| failed())?;
        done(
            "report_dependencies",
            file,
            Map::from_iter([("reads".into(), reports.declarations().len().into())]),
        );
    }

    // A table one source adds can be named in the files of every other.
    let references = ingest::rescan_references(&mut index)
        .map_err(|_| CliError::internal("the sources could not be searched for table names"))?;
    write_index(&mut index, &path)?;
    Ok(Envelope::new(
        Command::AssetIndexAdd,
        AssetIndexAddOutput {
            index: fsutil::posix(&fsutil::absolute(&path)),
            added,
            references: found_in(references),
            tables: index.data.assets.len(),
        },
    ))
}

/// The report of [`asset_index_refresh`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssetIndexRefreshOutput {
    pub index: String,
    /// Each source with `source`, `status` (`read`, or that its earlier rows were kept), `reason`
    /// and what was found.
    pub sources: Vec<Map<String, Value>>,
    /// The sources that could not be read again.
    pub kept: usize,
    pub tables: usize,
}

/// `kumosql asset-index refresh`: read every source of the index again. A source that is gone or
/// does not read keeps what it said before. Report dependencies are added again by hand.
pub fn asset_index_refresh(
    index: Option<&Path>,
) -> Result<Envelope<AssetIndexRefreshOutput>, CliError> {
    let path = index_file(index);
    read_index(Some(&path))?;
    let mut index = open_index(&path, None)?;
    let sources = ingest::refresh(&mut index)
        .map_err(|_| CliError::internal("the sources could not be read again"))?;
    write_index(&mut index, &path)?;
    Ok(Envelope::new(
        Command::AssetIndexRefresh,
        AssetIndexRefreshOutput {
            index: fsutil::posix(&fsutil::absolute(&path)),
            kept: sources
                .iter()
                .filter(|s| s.get("status").and_then(Value::as_str) != Some("read"))
                .count(),
            sources,
            tables: index.data.assets.len(),
        },
    ))
}

// ------------------------------------------------------------------ show

/// A table the index knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexedTable {
    pub table: String,
    pub kind: String,
    /// The files that define it, relative to their source.
    pub defined_in: Vec<String>,
    /// How many writers and readers the index lists.
    pub writers: usize,
    pub readers: usize,
}

/// The report of [`asset_index_show`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssetIndexShowOutput {
    /// `index`, `schema_version`, `principal_storage`, counts, `sources` and `gaps`.
    #[serde(flatten)]
    pub report: Value,
    /// With `tables`: the tables whose name holds that text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matching_tables: Option<Vec<IndexedTable>>,
}

/// `kumosql asset-index show`: the sources of the index, what could not be read in them and,
/// with `tables`, every table whose name holds that text (an empty text: every table).
pub fn asset_index_show(
    index: Option<&Path>,
    tables: Option<&str>,
) -> Result<Envelope<AssetIndexShowOutput>, CliError> {
    let index = read_index(index)?;
    let matching_tables = tables.map(|text| {
        let wanted = text.trim().trim_matches('`').to_lowercase();
        let edges = |relation: &str, key: &str| {
            index
                .data
                .edges
                .values()
                .filter(|e| e.relation == relation && e.asset == key)
                .count()
        };
        index
            .data
            .assets
            .values()
            .filter(|asset| asset.key.contains(&wanted))
            .map(|asset| {
                let mut defined_in: Vec<String> = index
                    .data
                    .definitions
                    .values()
                    .filter(|d| d.asset == asset.key && !d.path.is_empty())
                    .map(|d| d.path.clone())
                    .collect();
                defined_in.sort();
                defined_in.dedup();
                IndexedTable {
                    table: asset.name.clone(),
                    kind: asset.kind.clone(),
                    defined_in,
                    writers: edges("writes", &asset.key),
                    readers: edges("reads", &asset.key),
                }
            })
            .collect()
    });
    Ok(Envelope::new(
        Command::AssetIndexShow,
        AssetIndexShowOutput {
            report: sources_report(&index),
            matching_tables,
        },
    ))
}

// ------------------------------------------------------------------ the six questions

/// A question about the index.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AssetQuestion {
    /// What writes a table.
    Writers { table: String },
    /// Who reads a table, in job history and in code.
    Readers {
        table: String,
        /// `90d`, `12w`, `6m`, `24h`, or a date.
        since: Option<String>,
        /// Only readers that run outside the table's own project.
        outside_project: bool,
        /// Leave out readers in code.
        job_history_only: bool,
    },
    /// When a table was last loaded, and whether it is late.
    Freshness { table: String },
    /// Who owns a table.
    Owner { table: String },
    /// Which tables compute, declare or pass through a column.
    WhereDefined {
        column: String,
        table: Option<String>,
    },
    /// Every place a table is named.
    References {
        table: String,
        kind: Option<String>,
        /// Leave out generated files.
        no_generated: bool,
        /// Add character offsets and file hashes.
        exact: bool,
    },
}

impl AssetQuestion {
    fn name(&self) -> &'static str {
        match self {
            Self::Writers { .. } => "writers",
            Self::Readers { .. } => "readers",
            Self::Freshness { .. } => "freshness",
            Self::Owner { .. } => "owner",
            Self::WhereDefined { .. } => "where_defined",
            Self::References { .. } => "references",
        }
    }
}

/// How the identities of job history are shown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ShownPrincipals {
    /// As the job history has them.
    Show,
    /// People as stable pseudonyms with their domain, service accounts in full.
    #[default]
    Redact,
    /// Counts by project only.
    Hide,
}

/// One question and how much of the answer to show.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AssetAskArgs {
    pub index: Option<PathBuf>,
    pub question: AssetQuestion,
    /// Skip this many items of the main list.
    pub offset: usize,
    /// The size of the answer; longer lists are cut and say so.
    pub max_bytes: usize,
    pub principals: ShownPrincipals,
    /// Refuse to answer from job history that ends more than two days ago.
    pub strict_freshness: bool,
}

/// The report of [`asset_index_ask`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssetAnswerOutput {
    pub question: &'static str,
    /// The answer: a `summary`, its fields and lists, what is `unknown`, and the `next` step.
    pub answer: Value,
}

/// Why the index cannot answer: a fixed text, because the message names tables.
fn question_error(error: &ToolError) -> CliError {
    let message = error.message.as_str();
    let list = "kumosql asset-index show --tables TEXT lists the tables";
    bad_args(if message.starts_with("no single table matches ") {
        format!("no single table of the asset index matches the name; give dataset.table or the full name ({list})")
    } else if message.starts_with("no table named ") {
        format!("the table is not in the asset index ({list})")
    } else if message == "the asset index is empty" {
        "the asset index is empty; add a source with kumosql asset-index add".into()
    } else if message.starts_with("no table in the index has a column ") {
        "no table of the asset index has that column".into()
    } else if message.starts_with("since ") {
        "--since takes a duration back from now (90d, 12w, 6m, 24h) or a date (2026-09-01)".into()
    } else if message.ends_with("readers outside its project cannot be told apart") {
        "the table is known only without its project, so --outside-project cannot be answered; add its source with --project".into()
    } else if message.ends_with(" is not a table name") {
        "the name is not a table name; give table, dataset.table or project.dataset.table".into()
    } else if message.starts_with("missing ") {
        "the name is empty".into()
    } else {
        "the asset index cannot answer this from its job history: it is stale; without --strict-freshness the answer says how old it is".into()
    })
}

/// `kumosql asset-index ask`: who writes, reads, owns or names a table, how fresh it is, or where
/// a column is defined. One bounded answer that lists what the index cannot see.
pub fn asset_index_ask(args: &AssetAskArgs) -> Result<Envelope<AssetAnswerOutput>, CliError> {
    if !(answer::MIN_BYTES..=answer::MAX_BYTES).contains(&args.max_bytes) {
        return Err(bad_args(format!(
            "--max-bytes takes {} to {}",
            answer::MIN_BYTES,
            answer::MAX_BYTES
        )));
    }
    let index = read_index(args.index.as_deref())?;
    let mode = match args.principals {
        ShownPrincipals::Show => "show",
        ShownPrincipals::Redact => "redact",
        ShownPrincipals::Hide => "hide",
    };
    let mut asker = Asker::new(&index, mode, None);
    if args.strict_freshness {
        asker = asker.with_strict_freshness();
    }
    let answer = match &args.question {
        AssetQuestion::Writers { table } => asker.writers(table, args.offset),
        AssetQuestion::Readers {
            table,
            since,
            outside_project,
            job_history_only,
        } => asker.readers(
            table,
            since.as_deref(),
            *outside_project,
            !job_history_only,
            args.offset,
        ),
        AssetQuestion::Freshness { table } => asker.freshness(table),
        AssetQuestion::Owner { table } => asker.owner(table),
        AssetQuestion::WhereDefined { column, table } => {
            asker.where_defined(column, table.as_deref(), args.offset)
        }
        AssetQuestion::References {
            table,
            kind,
            no_generated,
            exact,
        } => asker.references(table, kind.as_deref(), !no_generated, *exact, args.offset),
    }
    .map_err(|error| question_error(&error))?;
    Ok(Envelope::new(
        Command::AssetIndexAsk,
        AssetAnswerOutput {
            question: args.question.name(),
            answer: answer::render(&answer, args.max_bytes),
        },
    ))
}

// ------------------------------------------------------------------ rename-asset

/// What [`rename_asset`] does with the plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum RenameAction {
    /// Show it. Nothing is changed.
    #[default]
    Plan,
    /// Write its edits, all or none, then search again for the old names.
    Apply,
    /// Search again for the old names, in `roots` or in the folders of the plan or the index.
    Check { roots: Vec<PathBuf> },
}

/// Which tables to rename, and how.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct RenameAssetArgs {
    /// `OLD NEW [OLD NEW ...]`.
    pub names: Vec<String>,
    /// More pairs, from a text, YAML or JSON file.
    pub pairs: Option<PathBuf>,
    /// A plan saved earlier, in place of names and an index.
    pub plan: Option<PathBuf>,
    pub index: Option<PathBuf>,
    pub edit_generated: bool,
    pub include_ambiguous: bool,
    pub edit_workbooks: bool,
    pub action: RenameAction,
    /// Save the plan to this new file.
    pub save_plan: Option<PathBuf>,
    /// Old names left in generated files do not fail the check.
    pub ignore_generated: bool,
    /// Workbooks that still read an old table do not fail the check.
    pub ignore_workbooks: bool,
}

/// What became of a rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RenameStatus {
    /// Planned; no file was changed.
    Planned,
    /// The plan cannot be applied, or a file changed since it was made. No file was changed.
    Refused,
    /// Every edit was written.
    Applied,
    /// A write failed after others went through.
    PartlyApplied,
    /// Only searched.
    Checked,
}

/// The report of [`rename_asset`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RenameAssetOutput {
    pub status: RenameStatus,
    /// The plan, unless it was read from a file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Value>,
    /// The name of the file the plan was saved to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<String>,
    /// What was written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied: Option<Value>,
    /// The old names that are left.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<Value>,
    /// `plan` fails for a plan that cannot be applied, `apply` for an apply that was refused or
    /// failed, and `check` when an old name is left.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

/// Why names or a plan cannot be used: a fixed text, because the message names tables.
fn rename_error(error: RenameError) -> CliError {
    let message = error.0;
    if let Some((line, _)) = message.split_once(": expected OLD NEW, got ") {
        return bad_input(format!("{line}: expected OLD NEW"));
    }
    if message.starts_with("names come in pairs")
        || message.starts_with("no tables to rename")
        || message.starts_with("the plan's ")
    {
        return bad_args(message);
    }
    for file_problem in [
        " is not valid JSON",
        " is not valid YAML",
        " is not a rename plan",
        " holds no renames",
        " is not {old, new} or [old, new]",
    ] {
        if message.contains(file_problem) {
            return bad_input(message);
        }
    }
    bad_args(if message.contains(" is not a table name") {
        "a name is not a table name; give table, dataset.table or project.dataset.table (letters, digits, _ and -)"
    } else if message.contains(" is not one table the asset index knows") {
        "an old name matches more than one table of the asset index, or none; give the full name (kumosql asset-index show --tables TEXT lists the tables)"
    } else if message.contains(" is not a table the asset index knows") {
        "an old name is not a table of the asset index; add the project that defines or reads it with kumosql asset-index add"
    } else if message.contains(" is a wildcard over date shards") {
        "an old name is a wildcard over date shards; rename the tables it matches one by one"
    } else if message.contains(" would be renamed to itself") {
        "a table would be renamed to itself"
    } else if message.contains(" changes only the case") {
        "a new name changes only the case; names are matched ignoring case, so the check could not tell it from the old one"
    } else if message.contains(" is named twice in one batch") {
        "an old name is given twice"
    } else if message.contains(" would both be renamed to ") {
        "two tables would get the same new name"
    } else if message.contains("in this batch") || message.contains("this batch also renames") {
        "a new name is the old name of another table of this batch (a chain or a swap); rename in two batches"
    } else {
        "the names cannot be renamed as given"
    })
}

fn gate(name: &str, passed: bool, count: usize, message: String) -> GateResult {
    GateResult {
        gate: name.into(),
        passed,
        measured: count as f64,
        threshold: 0.0,
        offenders: Vec::new(),
        message,
    }
}

fn length(value: &Value, key: &str) -> usize {
    value[key].as_array().map_or(0, Vec::len)
}

fn check_gate(check: &Value) -> GateResult {
    let left = length(check, "left") + length(check, "generated") + length(check, "workbooks");
    let passed = check["passed"].as_bool() == Some(true);
    gate(
        "check",
        passed,
        left,
        if passed {
            "no old name is left".into()
        } else if left == 0 {
            "some folders or files could not be searched".into()
        } else {
            format!("{left} reference(s) to an old name are left")
        },
    )
}

/// The index with its references searched again in memory, so a plan never rests on files that
/// changed since the index was saved. The index file is not written.
fn current_index(given: Option<&Path>) -> Result<AssetIndex, CliError> {
    let mut index = read_index(given)?;
    let path = index.path.take();
    index.read_only = false;
    ingest::rescan_references(&mut index)
        .map_err(|_| CliError::internal("the sources could not be searched for table names"))?;
    index.path = path;
    index.read_only = true;
    Ok(index)
}

pub(crate) fn save_new(document: &Value, path: &Path, role: &str) -> Result<String, CliError> {
    if path.exists() {
        return Err(bad_args(format!(
            "the output file {} exists; give a new name",
            display_name(path)
        )));
    }
    let failed = || {
        CliError::new(
            ErrorKind::NotReadable,
            format!("the {role} {} could not be written", display_name(path)),
        )
    };
    let mut text = serde_json::to_string_pretty(document).map_err(|_| failed())?;
    text.push('\n');
    fsutil::write_atomic(path, text.as_bytes()).map_err(|_| failed())?;
    Ok(display_name(path))
}

/// `kumosql rename-asset`: rename tables in code, configs, docs, generated files and workbooks.
///
/// A plan by default: every reference to each old name, and the edit it needs. With
/// [`RenameAction::Apply`] the edits are written after every file was compared with the plan, and
/// the folders are searched again. The tables in the warehouse are not renamed.
pub fn rename_asset(args: &RenameAssetArgs) -> Result<Envelope<RenameAssetOutput>, CliError> {
    let named = !args.names.is_empty() || args.pairs.is_some();
    if args.plan.is_some() && named {
        return Err(bad_args("give either names to rename or --plan, not both"));
    }
    if args.action == RenameAction::Plan && (args.ignore_generated || args.ignore_workbooks) {
        return Err(bad_args(
            "--ignore-generated and --ignore-workbooks are for the search of --apply or --check",
        ));
    }
    if let Some(pairs) = &args.pairs {
        require_file(pairs, "pairs file")?;
    }
    let options = CheckOptions {
        ignore_generated: args.ignore_generated,
        ignore_workbooks: args.ignore_workbooks,
    };
    let mut output = RenameAssetOutput {
        status: RenameStatus::Planned,
        plan: None,
        saved: None,
        applied: None,
        check: None,
        gates: Vec::new(),
    };

    if let RenameAction::Check { roots } = &args.action {
        for root in roots {
            require_path(root, "folder to search")?;
        }
        let roots: Vec<PathBuf> = roots.iter().map(|r| fsutil::absolute(r)).collect();
        let check = match &args.plan {
            Some(file) => {
                require_file(file, "rename plan")?;
                let plan = renaming::load_plan(file).map_err(rename_error)?;
                renaming::plan_check(&plan, &roots, options)
            }
            None => {
                let pairs = renaming::read_pairs(&args.names, args.pairs.as_deref())
                    .map_err(rename_error)?;
                if pairs.is_empty() {
                    return Err(bad_args("give OLD NEW [OLD NEW ...], --pairs or --plan"));
                }
                let index = read_index(args.index.as_deref())?;
                renaming::index_check(&index, &pairs, &roots, options)
            }
        }
        .map_err(rename_error)?;
        output.status = RenameStatus::Checked;
        output.gates.push(check_gate(&check));
        output.check = Some(check);
        return Ok(Envelope::new(Command::RenameAsset, output));
    }

    let plan = match &args.plan {
        Some(file) => {
            require_file(file, "rename plan")?;
            if args.action == RenameAction::Plan {
                return Err(bad_args("--plan needs --apply or --check"));
            }
            renaming::load_plan(file).map_err(rename_error)?
        }
        None => {
            let pairs =
                renaming::read_pairs(&args.names, args.pairs.as_deref()).map_err(rename_error)?;
            if pairs.is_empty() {
                return Err(bad_args("give OLD NEW [OLD NEW ...], --pairs or --plan"));
            }
            let index = current_index(args.index.as_deref())?;
            let plan = renaming::make_plan(
                &index,
                &pairs,
                PlanOptions {
                    edit_generated: args.edit_generated,
                    include_ambiguous: args.include_ambiguous,
                    edit_workbooks: args.edit_workbooks,
                },
            )
            .map_err(rename_error)?;
            if let Some(file) = &args.save_plan {
                output.saved = Some(save_new(&plan, file, "plan file")?);
            }
            plan
        }
    };
    let conflicts = length(&plan, "refused");
    if args.action == RenameAction::Plan {
        if plan["ready"].as_bool() != Some(true) {
            output.status = RenameStatus::Refused;
            output.gates.push(gate(
                "plan",
                false,
                conflicts,
                format!("the plan cannot be applied: {conflicts} conflict(s)"),
            ));
        }
        output.plan = Some(plan);
        return Ok(Envelope::new(Command::RenameAsset, output));
    }

    let (applied, check, _) = renaming::apply_and_check(&plan, options);
    let refused = length(&applied, "refused");
    let failed = length(&applied, "failed");
    if refused > 0 {
        output.status = RenameStatus::Refused;
        output.gates.push(gate(
            "apply",
            false,
            refused,
            "the plan was refused; no file was changed".into(),
        ));
    } else if failed > 0 {
        output.status = RenameStatus::PartlyApplied;
        output.gates.push(gate(
            "apply",
            false,
            failed,
            format!("{failed} file(s) could not be changed; the others were"),
        ));
    } else {
        output.status = RenameStatus::Applied;
    }
    if let Some(check) = &check {
        output.gates.push(check_gate(check));
    }
    output.plan = args.plan.is_none().then_some(plan);
    output.applied = Some(applied);
    output.check = check;
    Ok(Envelope::new(Command::RenameAsset, output))
}

/// The report of [`rename_asset`] as text, with at most `limit` references per group.
fn rename_text(args: &RenameAssetArgs, limit: usize, pretty: bool) -> Output {
    let report = match rename_asset(args) {
        Ok(document) => document.report,
        Err(error) => return Output::error(&error, pretty),
    };
    let mut parts = Vec::new();
    if let Some(applied) = &report.applied {
        let none = Value::Null;
        parts.push(renaming::render_apply(
            applied,
            report.plan.as_ref().unwrap_or(&none),
        ));
    } else if let Some(plan) = &report.plan {
        parts.push(renaming::render_plan(plan, limit));
    }
    if let Some(check) = &report.check {
        parts.push(renaming::render_check(check, limit));
    }
    if let Some(saved) = &report.saved {
        parts.push(format!("plan saved: {saved}"));
    }
    crate::gates::trip(
        Output {
            stdout: format!("{}\n", parts.join("\n\n")),
            stderr: None,
            exit_code: crate::EXIT_OK,
        },
        &crate::gates::failures(&report.gates),
    )
}

// ------------------------------------------------------------------ requests

/// The options of [`report_dependencies`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReportDependenciesArgs {
    /// Saved OpenMetadata responses: `{dashboards, data_models, pipelines, lineage}`.
    pub records: PathBuf,
    /// A JSON object from the catalog's table names to `project.dataset.table` names.
    pub tables: Option<PathBuf>,
    /// The day the responses were saved, `YYYY-MM-DD`.
    pub captured_on: String,
    /// Write the report dependency file here. An existing file is never replaced.
    pub output: Option<PathBuf>,
}

/// `kumosql report-dependencies`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReportDependenciesOutput {
    /// How many dashboards, data models and pipelines read a table.
    pub assets: usize,
    /// How many tables they read.
    pub tables: usize,
    /// The report dependency file (version 1), as [`AssetSources::reports`] takes it.
    pub document: Value,
    /// Tables of the lineage that the table map does not have. Their reads are left out.
    pub unmapped: Vec<String>,
    /// The name of the file it was written to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<String>,
    /// Fails while a table is `unmapped`.
    pub gates: Vec<GateResult>,
}

/// The largest file of saved catalog responses that is read.
const MAX_CATALOG_BYTES: u64 = 64 * 1024 * 1024;

/// The reader's messages can name an entity or a table; an error does not.
fn openmetadata_problem(message: &str) -> &str {
    if message.starts_with("report dependency ") {
        "a name in the table map is not project.dataset.table, or an entity has no name"
    } else if message.starts_with("conflicting saved OpenMetadata identity") {
        "two OpenMetadata responses give one entity different types or names"
    } else if message.starts_with("OpenMetadata lineage references entity") {
        "the OpenMetadata lineage names an entity that no response describes"
    } else if message.ends_with("needs a saved fullyQualifiedName") {
        "a table of the OpenMetadata lineage has no fullyQualifiedName"
    } else {
        message
    }
}

/// `kumosql report-dependencies`: a report dependency file from saved OpenMetadata responses, for
/// `asset-index add --reports`. The responses are read from the file; nothing is fetched, and SQL
/// saved in them is ignored. While a table is unmapped the gate fails and no file is written.
pub fn report_dependencies(
    args: &ReportDependenciesArgs,
) -> Result<Envelope<ReportDependenciesOutput>, CliError> {
    let captured_on = chrono::NaiveDate::parse_from_str(&args.captured_on, "%Y-%m-%d")
        .map_err(|_| bad_args("--captured-on must be a date, YYYY-MM-DD"))?;
    let read = |path: &Path, role: &str| {
        crate::input::read_text_file(path, role, MAX_CATALOG_BYTES, ErrorKind::NotReadable)
    };
    // the parse errors can quote the file
    let records: OpenMetadataRecords =
        serde_json::from_str(read(&args.records, "OpenMetadata file")?.trim_start_matches('\u{feff}'))
            .map_err(|_| {
                bad_input(format!(
                    "{} is not a JSON object of saved OpenMetadata responses: give dashboards, data_models, pipelines and lineage as arrays",
                    display_name(&args.records)
                ))
            })?;
    let tables: BTreeMap<String, String> = match &args.tables {
        None => BTreeMap::new(),
        Some(path) => {
            serde_json::from_str(read(path, "table map")?.trim_start_matches('\u{feff}'))
                .map_err(|_| {
                    bad_input(format!(
                        "{} is not a JSON object from catalog table names to project.dataset.table names",
                        display_name(path)
                    ))
                })?
        }
    };
    let source = display_name(&args.records);
    let (found, unmapped) = import_mapped_openmetadata(&records, &tables, &source, captured_on)
        .map_err(|e| bad_input(openmetadata_problem(&e.0)))?;
    let reads = found.declarations();
    let assets: BTreeSet<_> = reads.iter().map(|r| (&r.asset.kind, &r.asset.id)).collect();
    let read_tables: BTreeSet<_> = reads.iter().map(|r| &r.table).collect();
    let document = json!({"version": 1, "dependencies": reads});
    let saved = match &args.output {
        Some(path) if unmapped.is_empty() => {
            Some(save_new(&document, path, "report dependency file")?)
        }
        _ => None,
    };
    let count = unmapped.len();
    let gates = vec![gate(
        "unmapped",
        count == 0,
        count,
        if count == 0 {
            "every table has a warehouse name".into()
        } else {
            format!("{count} table(s) have no entry in the table map")
        },
    )];
    Ok(Envelope::new(
        Command::ReportDependencies,
        ReportDependenciesOutput {
            assets: assets.len(),
            tables: read_tables.len(),
            document,
            unmapped: unmapped.into_iter().collect(),
            saved,
            gates,
        },
    ))
}

/// One of the commands of this module.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SavedAssetsRequest {
    /// [`asset_index_add`].
    Add(Box<AssetSources>),
    /// [`asset_index_refresh`].
    Refresh { index: Option<PathBuf> },
    /// [`asset_index_show`].
    Show {
        index: Option<PathBuf>,
        tables: Option<String>,
    },
    /// [`asset_index_ask`].
    Ask(AssetAskArgs),
    /// [`rename_asset`].
    Rename {
        args: Box<RenameAssetArgs>,
        /// Text in place of the JSON document, with this many references per group.
        text: Option<usize>,
    },
    /// [`report_dependencies`].
    ReportDependencies(ReportDependenciesArgs),
}

impl SavedAssetsRequest {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        match self {
            Self::Add(args) => Output::document(asset_index_add(args), pretty),
            Self::Refresh { index } => {
                Output::document(asset_index_refresh(index.as_deref()), pretty)
            }
            Self::Show { index, tables } => Output::document(
                asset_index_show(index.as_deref(), tables.as_deref()),
                pretty,
            ),
            Self::Ask(args) => Output::document(asset_index_ask(args), pretty),
            Self::ReportDependencies(args) => {
                crate::gates::gated(report_dependencies(args), |r| &r.gates, pretty)
            }
            Self::Rename {
                args,
                text: Some(limit),
            } => rename_text(args, *limit, pretty),
            Self::Rename { args, .. } => match rename_asset(args) {
                Ok(document) => {
                    let failed = crate::gates::failures(&document.report.gates);
                    crate::gates::trip(Output::document(Ok(document), pretty), &failed)
                }
                Err(error) => Output::error(&error, pretty),
            },
        }
    }
}
