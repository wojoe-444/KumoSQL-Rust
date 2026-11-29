//! Data assets outside the warehouse: `workbook` (Tableau workbooks as text, and patches checked by
//! parsing the result again), `notebook` (a Jupyter notebook as a bounded timeline), `assets` (the
//! local index of who writes and reads each table) and `rename-asset` (rename tables everywhere,
//! with a plan, an apply and a check). Everything is offline; only `workbook patch --apply` /
//! `--output`, `assets ingest` / `refresh` (the index file only) and `rename-asset --apply` write.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use kumosql_assets::asset_index::{self, ingest, rename, Asker, AssetIndex};
use kumosql_assets::bi_workbook::{self, patch};
use kumosql_assets::notebook_text;
use serde_json::{json, Value};

use crate::common::{emit, emit_json, fail, json_text, Failure, Outcome, ERROR, GATE, OK};

/// `workbook find` and `assets` questions that find nothing, and `rename-asset` with old names
/// left: KumoSQL's own code for "nothing matches" / "something is left".
pub const NOT_FOUND: u8 = 1;

/// Print `text` with a final newline.
fn say(text: &str) -> Result<(), Failure> {
    if text.ends_with('\n') {
        emit(text, None)
    } else {
        emit(&format!("{text}\n"), None)
    }
}

fn pretty<T: serde::Serialize>(value: &T) -> String {
    json_text(&serde_json::to_value(value).unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------------- workbook

#[derive(Args, Debug)]
pub struct WorkbookArgs {
    #[command(subcommand)]
    pub command: WorkbookCommand,
}

#[derive(Subcommand, Debug)]
pub enum WorkbookCommand {
    /// The workbook as compact text: data sources with their connections, tables and custom SQL, calculated fields, sheets, dashboards and problems. Only prints.
    Show {
        /// A .twb or .twbx file.
        file: PathBuf,
        /// Print the structured view as JSON (not capped).
        #[arg(long)]
        json: bool,
        /// Only this worksheet.
        #[arg(long)]
        sheet: Option<String>,
        /// Only this data source (caption or internal name) and the sheets that use it.
        #[arg(long)]
        datasource: Option<String>,
        /// Cut the text at this many characters and say what was cut.
        #[arg(long, default_value_t = bi_workbook::DEFAULT_MAX_CHARS)]
        max_chars: usize,
        /// Lines of each custom SQL query to show.
        #[arg(long, default_value_t = 30)]
        sql_lines: usize,
    },
    /// Which sheets use a field, and its formula; or, with --table, who reads a warehouse table. Exit 1 when nothing matches.
    Find {
        /// A .twb or .twbx file.
        file: PathBuf,
        /// A field or parameter: its caption or internal name, brackets optional.
        field: Option<String>,
        /// A warehouse table instead: table, dataset.table or project.dataset.table.
        #[arg(long)]
        table: Option<String>,
        /// Look in this data source only.
        #[arg(long)]
        datasource: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// The warehouse tables each data source reads (for lineage); custom SQL that does not parse is listed as unknown. Only prints.
    Tables {
        /// A .twb or .twbx file.
        file: PathBuf,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change a workbook: previews a verified diff unless --apply (edit FILE) or --output PATH (write a copy). A refused patch exits 3 and writes nothing.
    Patch {
        /// A .twb or .twbx file.
        file: PathBuf,
        #[command(subcommand)]
        kind: PatchKind,
    },
}

#[derive(Args, Debug, Clone)]
pub struct PatchCommon {
    /// Write the change into FILE (a .twbx keeps every other member byte for byte).
    #[arg(long, conflicts_with = "output")]
    pub apply: bool,
    /// Write the patched workbook here instead (same suffix as FILE).
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
    /// XML diff lines to print.
    #[arg(long, default_value_t = 200)]
    pub max_diff_lines: usize,
}

#[derive(Subcommand, Debug)]
pub enum PatchKind {
    /// Rename a field or parameter everywhere it is shown (its caption in the data source and every sheet's copy).
    RenameField {
        /// The field's caption or internal name.
        field: String,
        /// The new caption.
        new_name: String,
        /// The data source, when the name is in more than one.
        #[arg(long)]
        datasource: Option<String>,
        #[command(flatten)]
        common: PatchCommon,
    },
    /// Point a data source at another project, dataset, table or column (BigQuery connections only).
    SwapDatasource {
        /// The data source's caption or internal name.
        datasource: String,
        /// The new project.
        #[arg(long)]
        project: Option<String>,
        /// The new dataset.
        #[arg(long)]
        dataset: Option<String>,
        /// The new billing project (where queries run).
        #[arg(long)]
        billing_project: Option<String>,
        /// Rename a table (repeatable): orders=orders_v2.
        #[arg(long = "table", value_name = "OLD=NEW")]
        tables: Vec<String>,
        /// Point the field reading warehouse column OLD at NEW (repeatable).
        #[arg(long = "column", value_name = "OLD=NEW")]
        columns: Vec<String>,
        #[command(flatten)]
        common: PatchCommon,
    },
    /// Set a sheet's mark color (--sheet) or a member's palette color (--field with --member).
    SetColor {
        /// The color, #rrggbb.
        #[arg(long, required = true)]
        color: String,
        /// The worksheet whose mark color to set.
        #[arg(long)]
        sheet: Option<String>,
        /// The dimension whose member color to set.
        #[arg(long)]
        field: Option<String>,
        /// The member (value) of --field, as shown, without quotes.
        #[arg(long)]
        member: Option<String>,
        /// The data source of --field, when its name is in more than one.
        #[arg(long)]
        datasource: Option<String>,
        #[command(flatten)]
        common: PatchCommon,
    },
    /// Set a field's number format (p0.0% percent, c"$"#,##0 currency, n#,##0.00 number).
    SetFormat {
        /// The field's caption or internal name.
        field: String,
        /// The Tableau format string.
        format: String,
        /// Change the format this sheet gives the field instead of the default.
        #[arg(long)]
        sheet: Option<String>,
        /// The data source, when the name is in more than one.
        #[arg(long)]
        datasource: Option<String>,
        #[command(flatten)]
        common: PatchCommon,
    },
}

impl PatchKind {
    fn split(&self) -> (patch::Patch, &PatchCommon) {
        match self {
            PatchKind::RenameField {
                field,
                new_name,
                datasource,
                common,
            } => (
                patch::Patch::RenameField {
                    field: field.clone(),
                    new_caption: new_name.clone(),
                    datasource: datasource.clone(),
                },
                common,
            ),
            PatchKind::SwapDatasource {
                datasource,
                project,
                dataset,
                billing_project,
                tables,
                columns,
                common,
            } => (
                patch::Patch::SwapDatasource {
                    datasource: datasource.clone(),
                    project: project.clone(),
                    dataset: dataset.clone(),
                    billing_project: billing_project.clone(),
                    tables: tables.clone(),
                    columns: columns.clone(),
                },
                common,
            ),
            PatchKind::SetColor {
                color,
                sheet,
                field,
                member,
                datasource,
                common,
            } => (
                patch::Patch::SetColor {
                    color: color.clone(),
                    sheet: sheet.clone(),
                    field: field.clone(),
                    member: member.clone(),
                    datasource: datasource.clone(),
                },
                common,
            ),
            PatchKind::SetFormat {
                field,
                format,
                sheet,
                datasource,
                common,
            } => (
                patch::Patch::SetFormat {
                    format: format.clone(),
                    field: field.clone(),
                    sheet: sheet.clone(),
                    datasource: datasource.clone(),
                },
                common,
            ),
        }
    }
}

fn open_workbook(file: &Path) -> Result<bi_workbook::Workbook, Failure> {
    bi_workbook::open_workbook(file).map_err(|e| fail(e.to_string()))
}

fn suffix(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default()
}

pub fn workbook(args: &WorkbookArgs) -> Outcome {
    match &args.command {
        WorkbookCommand::Show {
            file,
            json,
            sheet,
            datasource,
            max_chars,
            sql_lines,
        } => {
            let view = open_workbook(file)?.view();
            if *json {
                emit(&pretty(&view), None)?;
            } else {
                let options = bi_workbook::TextOptions {
                    max_chars: *max_chars,
                    sheet: sheet.clone(),
                    datasource: datasource.clone(),
                    sql_lines: *sql_lines,
                };
                say(&bi_workbook::render_text(&view, &options))?;
            }
            Ok(OK)
        }
        WorkbookCommand::Find {
            file,
            field,
            table,
            datasource,
            json,
        } => {
            if field.is_some() == table.is_some() {
                return Err(fail("find needs a FIELD or --table, not both"));
            }
            let view = open_workbook(file)?.view();
            if let Some(table) = table {
                let result = bi_workbook::find_table(&view, table);
                if *json {
                    emit(&pretty(&result), None)?;
                } else {
                    say(&bi_workbook::render_find_table(&result))?;
                }
                return Ok(if result.reads.is_empty() {
                    NOT_FOUND
                } else {
                    OK
                });
            }
            let result = bi_workbook::find_field(
                &view,
                field.as_deref().unwrap_or(""),
                datasource.as_deref(),
            );
            if *json {
                emit(&pretty(&result), None)?;
            } else {
                say(&bi_workbook::render_find(&result))?;
            }
            Ok(if result.matches.is_empty() {
                NOT_FOUND
            } else {
                OK
            })
        }
        WorkbookCommand::Tables { file, json } => {
            let view = open_workbook(file)?.view();
            if *json {
                emit(&pretty(&bi_workbook::tables_read(&view)), None)?;
            } else {
                let text = bi_workbook::render_tables(&view);
                say(if text.trim().is_empty() {
                    "no data sources"
                } else {
                    &text
                })?;
            }
            Ok(OK)
        }
        WorkbookCommand::Patch { file, kind } => workbook_patch(file, kind),
    }
}

fn workbook_patch(file: &Path, kind: &PatchKind) -> Outcome {
    let (plan, common) = kind.split();
    let book = open_workbook(file)?;
    let result = match patch::run(&book, &plan) {
        Ok(result) => result,
        Err(refused) => {
            if common.json {
                emit_json(
                    &json!({"patch": plan.kind(), "file": book.label(), "refused": refused.0, "written": null}),
                    None,
                )?;
            } else {
                eprintln!(
                    "REFUSED ({}): {}\nNothing was written.",
                    plan.kind(),
                    refused.0
                );
            }
            return Ok(GATE);
        }
    };
    let target = if common.apply {
        Some(file.to_path_buf())
    } else {
        common.output.clone()
    };
    if let Some(target) = &target {
        if suffix(target) != suffix(file) {
            return Err(fail(format!(
                "--output must have the same suffix as {} ({})",
                file.file_name().unwrap_or_default().to_string_lossy(),
                suffix(file)
            )));
        }
    }
    let mut written = None;
    if let Some(target) = &target {
        if let Err(e) = patch::write_result(&result, target) {
            eprintln!("REFUSED ({}): {}", plan.kind(), e.0);
            return Ok(GATE);
        }
        written = Some(target.display().to_string());
    }
    if common.json {
        let mut out = result.report(Some(common.max_diff_lines));
        out["written"] = json!(written);
        emit_json(&out, None)?;
    } else {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        say(&result.render(common.max_diff_lines, written.as_deref(), &name))?;
    }
    Ok(OK)
}

// ---------------------------------------------------------------------------------- notebook

#[derive(Args, Debug)]
pub struct NotebookArgs {
    #[command(subcommand)]
    pub command: NotebookCommand,
}

#[derive(Subcommand, Debug)]
pub enum NotebookCommand {
    /// Cells, outputs and errors as compact text: each cut to a few lines with a note of what was cut, images and HTML named with their size; a header lists every error and whether the cells ran in order. Only prints.
    Timeline {
        /// An .ipynb file.
        file: PathBuf,
        /// Hard cap on the printed text in characters.
        #[arg(long, default_value_t = notebook_text::DEFAULT_MAX_CHARS)]
        max_chars: usize,
        /// Source lines per code cell.
        #[arg(long, default_value_t = notebook_text::DEFAULT_SOURCE_LINES)]
        source_lines: usize,
        /// Lines per markdown cell.
        #[arg(long, default_value_t = notebook_text::DEFAULT_MARKDOWN_LINES)]
        markdown_lines: usize,
        /// Lines per output; a traceback keeps its last lines.
        #[arg(long, default_value_t = notebook_text::DEFAULT_OUTPUT_LINES)]
        output_lines: usize,
        /// Only these cells, numbered from 1: 3,7-12,40-.
        #[arg(long)]
        cells: Option<String>,
        /// Only the cells that raised an error.
        #[arg(long)]
        errors_only: bool,
        /// Print the timeline as JSON (per-cell limits apply; no total cap).
        #[arg(long)]
        json: bool,
    },
}

pub fn notebook(args: &NotebookArgs) -> Outcome {
    let NotebookCommand::Timeline {
        file,
        max_chars,
        source_lines,
        markdown_lines,
        output_lines,
        cells,
        errors_only,
        json,
    } = &args.command;
    let book = notebook_text::read_notebook(file).map_err(|e| fail(e.0))?;
    let options = notebook_text::TimelineOptions {
        source_lines: *source_lines,
        output_lines: *output_lines,
        markdown_lines: *markdown_lines,
        cells: cells.clone(),
        errors_only: *errors_only,
    };
    let data = notebook_text::timeline(&book, &options).map_err(|e| fail(e.0))?;
    if *json {
        emit(&pretty(&data), None)?;
    } else {
        say(&notebook_text::render_timeline(&data, *max_chars))?;
    }
    Ok(OK)
}

// ---------------------------------------------------------------------------------- assets

#[derive(Args, Debug)]
pub struct AssetsArgs {
    /// The index file (default: asset-index/assets.json in the KumoSQL data folder).
    #[arg(long, value_name = "FILE", global = true)]
    pub index: Option<PathBuf>,
    #[command(subcommand)]
    pub command: AssetsCommand,
}

#[derive(Args, Debug, Clone)]
pub struct HashOption {
    /// Store job-history principals only as salted hashes (decided when the index file is created).
    #[arg(long)]
    pub hash_principals: bool,
}

#[derive(Args, Debug, Clone)]
pub struct CodeOptions {
    #[command(flatten)]
    pub hash: HashOption,
    /// Do not ask git when each file last changed.
    #[arg(long)]
    pub no_git: bool,
    /// Another folder (docs, a wiki export) searched by references(); repeatable.
    #[arg(long, value_name = "DIR")]
    pub scan: Vec<PathBuf>,
}

#[derive(Args, Debug, Clone)]
pub struct AskOptions {
    /// Size bound of the answer in bytes (from 1,000 to 20,000).
    #[arg(long, default_value_t = kumosql_assets::answer::DEFAULT_BYTES)]
    pub max_bytes: usize,
    /// Skip this many items of the main list.
    #[arg(long, default_value_t = 0)]
    pub offset: usize,
    /// How job-history principals are shown (redact pseudonymises people; hide drops them).
    #[arg(long, default_value = "show", value_parser = ["show", "redact", "hide"])]
    pub principals: String,
    /// The time "now" is (for tests).
    #[arg(long, hide = true)]
    pub now: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum AssetsCommand {
    /// Read one source into the index (writes only the index file, never a project file).
    Ingest {
        #[command(subcommand)]
        kind: IngestKind,
    },
    /// Read every recorded source again (writes only the index file).
    Refresh,
    /// The sources in the index, when each was read, and the gaps found.
    #[command(alias = "status")]
    Sources,
    /// What writes a table: code, jobs and principals, with each edge's evidence.
    Writers {
        table: String,
        #[command(flatten)]
        ask: AskOptions,
    },
    /// Who reads a table: principals and projects from job history, and readers in code.
    Readers {
        table: String,
        /// Only reads since then: 90d, 12w, 6m, 24h or a date.
        #[arg(long)]
        since: Option<String>,
        /// Only readers that run outside the table's own project.
        #[arg(long)]
        outside_project: bool,
        /// Leave out readers in code (models, job files, workbooks).
        #[arg(long)]
        no_code: bool,
        #[command(flatten)]
        ask: AskOptions,
    },
    /// When a table was last loaded, its typical interval, and whether it is late.
    Freshness {
        table: String,
        #[command(flatten)]
        ask: AskOptions,
    },
    /// Who owns a table: declared owners, CODEOWNERS, observed writers, git.
    Owner {
        table: String,
        #[command(flatten)]
        ask: AskOptions,
    },
    /// Which tables compute, declare or pass through a column.
    WhereDefined {
        column: String,
        /// Only this table.
        #[arg(long)]
        table: Option<String>,
        #[command(flatten)]
        ask: AskOptions,
    },
    /// Every place a table is named in code, docs, YAML and Markdown.
    References {
        name: String,
        /// Only references of this kind (framework_ref, qualified_name, yaml_name, markdown_link, ...).
        #[arg(long)]
        kind: Option<String>,
        /// Leave out generated files (dbt target/, manifests).
        #[arg(long)]
        no_generated: bool,
        /// Add character offsets, name parts and file hashes (what a rename needs).
        #[arg(long)]
        exact: bool,
        #[command(flatten)]
        ask: AskOptions,
    },
}

#[derive(Subcommand, Debug)]
pub enum IngestKind {
    /// A Dataform project folder, a folder of .sql models, or dataform compile --json output.
    Dataform {
        path: PathBuf,
        /// JSON mapping of source tables to columns, e.g. {"p.d.t": {"id": "INT64"}}.
        #[arg(long, value_name = "FILE")]
        source_schema: Option<PathBuf>,
        #[command(flatten)]
        code: CodeOptions,
    },
    /// A folder of scheduled-job SQL (scheduled queries, Airflow or cron SQL).
    SqlJobs {
        path: PathBuf,
        /// jobs.yml / jobs.json naming each file's destination, project, dataset, owner, schedule (default: one in the folder).
        #[arg(long, value_name = "FILE")]
        manifest: Option<PathBuf>,
        /// The project the jobs run in (qualifies dataset.table names).
        #[arg(long, default_value = "")]
        project: String,
        /// The dataset that qualifies bare table names.
        #[arg(long, default_value = "")]
        dataset: String,
        #[command(flatten)]
        code: CodeOptions,
    },
    /// A job-history export: INFORMATION_SCHEMA.JOBS rows or API job resources (JSON, JSON lines, CSV).
    Jobs {
        /// Export files (none: only record --unavailable).
        paths: Vec<PathBuf>,
        /// The project of jobs whose rows do not say (also qualifies dataset.table references).
        #[arg(long, default_value = "")]
        project: String,
        /// A project whose job history the export covers completely; repeatable.
        #[arg(long, value_name = "PROJECT")]
        covers: Vec<String>,
        /// A project whose job history could not be read, e.g. "analytics-prod=403 access denied"; repeatable.
        #[arg(long, value_name = "PROJECT=REASON")]
        unavailable: Vec<String>,
        #[command(flatten)]
        hash: HashOption,
    },
    /// Tableau workbooks (.twb, .twbx) or folders of them.
    Workbooks {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        #[command(flatten)]
        hash: HashOption,
    },
    /// Jupyter notebooks (.ipynb) or folders of them: the tables their SQL cells read and write.
    Notebooks {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// The project their SQL runs in.
        #[arg(long, default_value = "")]
        project: String,
        /// The dataset that qualifies bare table names.
        #[arg(long, default_value = "")]
        dataset: String,
        #[command(flatten)]
        hash: HashOption,
    },
    /// A boundary file of producers and consumers outside the repository (YAML or JSON).
    Boundary {
        path: PathBuf,
        #[command(flatten)]
        hash: HashOption,
    },
    /// A folder of docs (Markdown, YAML) searched by references().
    Docs {
        path: PathBuf,
        #[command(flatten)]
        hash: HashOption,
    },
}

impl IngestKind {
    fn hash_principals(&self) -> bool {
        match self {
            IngestKind::Dataform { code, .. } | IngestKind::SqlJobs { code, .. } => {
                code.hash.hash_principals
            }
            IngestKind::Jobs { hash, .. }
            | IngestKind::Workbooks { hash, .. }
            | IngestKind::Notebooks { hash, .. }
            | IngestKind::Boundary { hash, .. }
            | IngestKind::Docs { hash, .. } => hash.hash_principals,
        }
    }
}

fn unavailable(values: &[String]) -> Result<BTreeMap<String, String>, Failure> {
    let mut out = BTreeMap::new();
    for value in values {
        let (project, reason) = value.split_once('=').unwrap_or((value, ""));
        if project.trim().is_empty() {
            return Err(fail(format!("expected PROJECT=REASON, got {value:?}")));
        }
        let reason = reason.trim();
        out.insert(
            project.trim().to_string(),
            if reason.is_empty() {
                "not accessible".to_string()
            } else {
                reason.to_string()
            },
        );
    }
    Ok(out)
}

fn index_path(given: Option<&Path>) -> PathBuf {
    given
        .map(Path::to_path_buf)
        .unwrap_or_else(asset_index::default_index_path)
}

fn ingest_failure(e: ingest::IngestError) -> Failure {
    fail(format!("kumosql assets: {}", e.0))
}

pub fn assets(args: &AssetsArgs) -> Outcome {
    let path = index_path(args.index.as_deref());
    match &args.command {
        AssetsCommand::Ingest { kind } => ingest_source(&path, kind),
        AssetsCommand::Refresh => {
            let mut index =
                AssetIndex::open(&path, None).map_err(|e| fail(format!("kumosql assets: {e}")))?;
            let results = ingest::refresh(&mut index).map_err(ingest_failure)?;
            emit_json(
                &json!({"index": path.display().to_string(), "sources": results}),
                None,
            )?;
            Ok(OK)
        }
        command => {
            let index = AssetIndex::open_read_only(&path)
                .map_err(|e| fail(format!("kumosql assets: {e}")))?;
            if matches!(command, AssetsCommand::Sources) {
                emit_json(&asset_index::sources_report(&index), None)?;
                return Ok(OK);
            }
            ask(command, &index)
        }
    }
}

fn ingest_source(path: &Path, kind: &IngestKind) -> Outcome {
    let hash = kind.hash_principals().then_some(true);
    let mut index =
        AssetIndex::open(path, hash).map_err(|e| fail(format!("kumosql assets: {e}")))?;
    let read: Value = match kind {
        IngestKind::Dataform {
            path,
            source_schema,
            code,
        } => json!(ingest::ingest_dataform(
            &mut index,
            path,
            source_schema.as_deref(),
            !code.no_git,
            &code.scan
        )
        .map_err(ingest_failure)?),
        IngestKind::SqlJobs {
            path,
            manifest,
            project,
            dataset,
            code,
        } => json!(ingest::ingest_sql_jobs(
            &mut index,
            path,
            manifest.as_deref(),
            project,
            dataset,
            !code.no_git,
            &code.scan
        )
        .map_err(ingest_failure)?),
        IngestKind::Jobs {
            paths,
            project,
            covers,
            unavailable: missing,
            ..
        } => {
            let missing = unavailable(missing)?;
            if paths.is_empty() {
                json!(ingest::ingest_jobs(&mut index, None, "", &[], &missing)
                    .map_err(ingest_failure)?)
            } else {
                let mut all = Vec::new();
                for p in paths {
                    all.push(
                        ingest::ingest_jobs(&mut index, Some(p), project, covers, &missing)
                            .map_err(ingest_failure)?,
                    );
                }
                json!(all)
            }
        }
        IngestKind::Workbooks { paths, .. } => {
            json!(ingest::ingest_workbooks(&mut index, paths).map_err(ingest_failure)?)
        }
        IngestKind::Notebooks {
            paths,
            project,
            dataset,
            ..
        } => json!(
            ingest::ingest_notebooks(&mut index, paths, project, dataset)
                .map_err(ingest_failure)?
        ),
        IngestKind::Boundary { path, .. } => {
            json!(ingest::ingest_boundary(&mut index, path).map_err(ingest_failure)?)
        }
        IngestKind::Docs { path, .. } => {
            json!(ingest::ingest_docs(&mut index, path).map_err(ingest_failure)?)
        }
    };
    let scanned = ingest::rescan_references(&mut index).map_err(ingest_failure)?;
    emit_json(
        &json!({"index": path.display().to_string(), "read": read, "references": scanned}),
        None,
    )?;
    Ok(OK)
}

fn ask(command: &AssetsCommand, index: &AssetIndex) -> Outcome {
    let options = match command {
        AssetsCommand::Writers { ask, .. }
        | AssetsCommand::Readers { ask, .. }
        | AssetsCommand::Freshness { ask, .. }
        | AssetsCommand::Owner { ask, .. }
        | AssetsCommand::WhereDefined { ask, .. }
        | AssetsCommand::References { ask, .. } => ask,
        _ => return Err(fail("not a question")),
    };
    let now = match &options.now {
        Some(text) => Some(
            asset_index::store::parse_time_text(text)
                .ok_or_else(|| fail(format!("--now {text:?} is not a time")))?,
        ),
        None => None,
    };
    let asker = Asker::new(index, &options.principals, now);
    let max_bytes = kumosql_assets::answer::bytes_wanted(Some(options.max_bytes));
    let offset = options.offset;
    let answer = match command {
        AssetsCommand::Writers { table, .. } => asker.writers(table, offset),
        AssetsCommand::Readers {
            table,
            since,
            outside_project,
            no_code,
            ..
        } => asker.readers(table, since.as_deref(), *outside_project, !no_code, offset),
        AssetsCommand::Freshness { table, .. } => asker.freshness(table),
        AssetsCommand::Owner { table, .. } => asker.owner(table),
        AssetsCommand::WhereDefined { column, table, .. } => {
            asker.where_defined(column, table.as_deref(), offset)
        }
        AssetsCommand::References {
            name,
            kind,
            no_generated,
            exact,
            ..
        } => asker.references(name, kind.as_deref(), !no_generated, *exact, offset),
        _ => return Err(fail("not a question")),
    };
    match answer {
        Ok(answer) => {
            emit_json(&kumosql_assets::answer::render(&answer, max_bytes), None)?;
            Ok(OK)
        }
        Err(error) => {
            emit_json(&error.body(), None)?;
            Ok(NOT_FOUND)
        }
    }
}

// ---------------------------------------------------------------------------------- rename-asset

#[derive(Args, Debug)]
#[command(after_help = "\
Exit codes (rename-asset): 0 planned / applied and clean / check passed; 1 old references left;
2 a usage error, an unknown table or no index; 3 refused (a file changed since the plan, or a
rename would replace a file): nothing was written.

Examples:
  kumosql rename-asset sales.orders orders_v2 sales.customers clients --plan -o rename.json
  kumosql rename-asset --apply rename.json          (writes, then checks)
  kumosql rename-asset --check rename.json          (CI: exit 1 if an old name is left)
  kumosql rename-asset sales.orders sales.orders_v2 --check --root .   (CI without an index)")]
pub struct RenameArgs {
    /// Tables in pairs, OLD NEW [OLD NEW ...]; NEW may give only the parts that change (orders_v2 keeps OLD's project and dataset).
    #[arg(value_name = "OLD NEW")]
    pub names: Vec<String>,
    /// More pairs from a file: one 'OLD NEW' per line (OLD,NEW and OLD=NEW too; # comments), or JSON/YAML {old: new} or [{old, new}].
    #[arg(long, value_name = "FILE")]
    pub pairs: Option<PathBuf>,
    /// List every reference, sorted by kind, with its edit; writes nothing (the default).
    #[arg(long, conflicts_with_all = ["apply", "check"])]
    pub plan: bool,
    /// Write the edits of PLAN (a saved plan), or with no PLAN of a plan made now from the names; then check.
    #[arg(long, value_name = "PLAN", num_args = 0..=1, default_missing_value = "", conflicts_with = "check")]
    pub apply: Option<String>,
    /// Search again for the old names of PLAN, or of the names given; exit 1 if any reference is left.
    #[arg(long, value_name = "PLAN", num_args = 0..=1, default_missing_value = "")]
    pub check: Option<String>,
    /// The asset index (default: asset-index/assets.json in the KumoSQL data folder).
    #[arg(long, value_name = "FILE")]
    pub index: Option<PathBuf>,
    /// Save the plan as JSON (for --apply PLAN and --check PLAN).
    #[arg(short, long, value_name = "PLAN")]
    pub output: Option<PathBuf>,
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
    /// Edit generated files too (dbt target/, manifests) instead of listing them to regenerate.
    #[arg(long)]
    pub edit_generated: bool,
    /// Also rename references that may name another table with the same name.
    #[arg(long)]
    pub include_ambiguous: bool,
    /// Patch workbook data sources that read an old table with the verified swap-datasource patch, instead of listing the command.
    #[arg(long)]
    pub edit_workbooks: bool,
    /// Search the index's recorded folders again before planning (updates the index file's references only).
    #[arg(long)]
    pub rescan: bool,
    /// --check: search this folder (repeatable) instead of the plan's or the index's; with names and no --index, the check needs no index.
    #[arg(long, value_name = "DIR")]
    pub root: Vec<PathBuf>,
    /// --check: pass even if generated files still name an old table.
    #[arg(long)]
    pub ignore_generated: bool,
    /// --check: pass even if a workbook data source still reads an old table.
    #[arg(long)]
    pub ignore_workbooks: bool,
    /// References shown per kind in text output (--json and -o keep all).
    #[arg(long, default_value_t = 50)]
    pub limit: usize,
}

fn rename_error(e: impl std::fmt::Display) -> Failure {
    fail(format!("kumosql rename-asset: {e}"))
}

fn open_index(path: &Path, writable: bool) -> Result<AssetIndex, Failure> {
    if !path.is_file() {
        return Err(rename_error(format!(
            "no asset index at {}; build one with: kumosql assets ingest ...",
            path.display()
        )));
    }
    if writable {
        AssetIndex::open(path, None).map_err(rename_error)
    } else {
        AssetIndex::open_read_only(path).map_err(rename_error)
    }
}

pub fn rename_asset(args: &RenameArgs) -> Outcome {
    let pairs = rename::read_pairs(&args.names, args.pairs.as_deref()).map_err(rename_error)?;
    let options = rename::CheckOptions {
        ignore_generated: args.ignore_generated,
        ignore_workbooks: args.ignore_workbooks,
    };
    if let Some(check) = &args.check {
        return run_check(args, check, &pairs, options);
    }
    let plan = match args.apply.as_deref() {
        Some(saved) if !saved.is_empty() => {
            if !pairs.is_empty() {
                return Err(rename_error("give a plan file (--apply PLAN.json) or the names (OLD NEW --apply), not both; to plan and apply in one go, put --apply after the names"));
            }
            rename::load_plan(Path::new(saved)).map_err(rename_error)?
        }
        _ => {
            let path = index_path(args.index.as_deref());
            let mut index = open_index(&path, args.rescan)?;
            if args.rescan {
                ingest::rescan_references(&mut index).map_err(|e| rename_error(e.0))?;
            }
            let plan = rename::make_plan(
                &index,
                &pairs,
                rename::PlanOptions {
                    edit_generated: args.edit_generated,
                    include_ambiguous: args.include_ambiguous,
                    edit_workbooks: args.edit_workbooks,
                },
            )
            .map_err(rename_error)?;
            if let Some(output) = &args.output {
                if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        rename_error(format!("cannot create {}: {e}", parent.display()))
                    })?;
                }
                emit(&json_text(&plan), Some(output))?;
            }
            plan
        }
    };
    if args.apply.is_none() {
        let mut text = if args.json {
            json_text(&plan)
        } else {
            rename::render_plan(&plan, args.limit)
        };
        if let Some(output) = &args.output {
            if !args.json {
                text.push_str(&format!(
                    "\nSaved the plan to {}; apply it with: kumosql rename-asset --apply {}",
                    output.display(),
                    output.display()
                ));
            }
        }
        say(&text)?;
        return Ok(if plan["ready"].as_bool() == Some(true) {
            OK
        } else {
            GATE
        });
    }
    let (result, checked, code) = rename::apply_and_check(&plan, options);
    if args.json {
        emit_json(
            &json!({"apply": result, "check": checked, "renames": plan["renames"], "summary": plan["summary"]}),
            None,
        )?;
    } else {
        let mut text = rename::render_apply(&result, &plan);
        if let Some(checked) = &checked {
            text.push_str("\n\n");
            text.push_str(&rename::render_check(checked, args.limit));
            let wrote = ["written", "renamed"]
                .iter()
                .any(|k| result[*k].as_array().is_some_and(|a| !a.is_empty()));
            if wrote {
                text.push_str("\n\nThe index still holds the old names: kumosql assets refresh reads the renamed files again.");
            }
        }
        say(&text)?;
    }
    Ok(u8::try_from(code).unwrap_or(ERROR))
}

fn run_check(
    args: &RenameArgs,
    check: &str,
    pairs: &[(String, String)],
    options: rename::CheckOptions,
) -> Outcome {
    let result = if !check.is_empty() {
        if !pairs.is_empty() {
            return Err(rename_error(
                "give a plan file (--check PLAN.json) or the names (OLD NEW --check), not both",
            ));
        }
        let plan = rename::load_plan(Path::new(check)).map_err(rename_error)?;
        rename::plan_check(&plan, &args.root, options).map_err(rename_error)?
    } else {
        if pairs.is_empty() {
            return Err(rename_error(
                "--check needs a plan file (--check PLAN.json) or the names (OLD NEW --check)",
            ));
        }
        if !args.root.is_empty() && args.index.is_none() {
            let renames = rename::resolve_pairs(None, pairs, None, false).map_err(rename_error)?;
            rename::check(&renames, &args.root, &[], &[], options)
        } else {
            let index = open_index(&index_path(args.index.as_deref()), false)?;
            rename::index_check(&index, pairs, &args.root, options).map_err(rename_error)?
        }
    };
    say(&if args.json {
        json_text(&result)
    } else {
        rename::render_check(&result, args.limit)
    })?;
    Ok(if result["passed"].as_bool() == Some(true) {
        OK
    } else {
        NOT_FOUND
    })
}
