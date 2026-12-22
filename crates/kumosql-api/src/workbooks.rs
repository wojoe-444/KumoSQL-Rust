//! One Tableau workbook or Jupyter notebook at a time: `kumosql workbook view`, `find`, `tables`
//! and `patch`, and `kumosql notebook timeline`.
//!
//! Everything is read from the file named and nothing is sent anywhere. Only
//! [`workbook_patch`] can write, and only when asked: with [`PatchTarget::InPlace`] or
//! [`PatchTarget::Copy`], after the edited workbook was parsed again and compared with the
//! original.
//!
//! The reports hold what the file holds: custom SQL, formulas, filter values, cell sources and
//! cell outputs. An error names the file and never quotes its contents.

use std::path::{Path, PathBuf};

use kumosql_analysis::baseline::GateResult;
use kumosql_assets::bi_workbook::patch::{self as patching, Patch, PatchResult};
use kumosql_assets::bi_workbook::tableau::WorkbookView;
use kumosql_assets::bi_workbook::{
    self as workbooks, norm, DatasourceTables, FindResult, FindTableResult, TextOptions, Workbook,
};
use kumosql_assets::notebook_text::{self as notebooks, Timeline, TimelineOptions};
use serde::Serialize;

use crate::{display_name, require_file, CliError, Command, Envelope, ErrorKind, Output};

fn bad_input(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadInput, message)
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

/// Open a workbook. The message of a failure names the file and what is wrong with it; the XML
/// parser's own words, which can quote the document, are left out.
fn open(path: &Path) -> Result<Workbook, CliError> {
    require_file(path, "workbook")?;
    let name = display_name(path);
    workbooks::open_workbook(path).map_err(|error| {
        let message = error.0;
        if message.starts_with("cannot read ") {
            return CliError::new(
                ErrorKind::NotReadable,
                format!("the workbook {name} could not be read"),
            );
        }
        match message.split_once(" is not well-formed XML") {
            Some((label, _)) => bad_input(format!("{label} is not well-formed XML")),
            None => bad_input(message),
        }
    })
}

// ------------------------------------------------------------------ workbook view

/// Which part of a workbook [`workbook_view`] shows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct WorkbookPart {
    /// One worksheet, with its data sources and the dashboards that show it.
    pub sheet: Option<String>,
    /// One data source, by caption or internal name, with the sheets that use it and the
    /// dashboards that show them.
    pub datasource: Option<String>,
}

fn narrow(view: &mut WorkbookView, part: &WorkbookPart) -> Result<(), CliError> {
    match (&part.sheet, &part.datasource) {
        (None, None) => return Ok(()),
        (Some(_), Some(_)) => {
            return Err(bad_args("give either --sheet or --datasource, not both"));
        }
        (Some(sheet), None) => {
            view.worksheets.retain(|s| norm(&s.name) == norm(sheet));
            let Some(kept) = view.worksheets.first() else {
                return Err(bad_input(
                    "the workbook has no worksheet with the name given by --sheet; without --sheet every worksheet is listed",
                ));
            };
            view.datasources
                .retain(|d| kept.datasources.contains(&d.caption));
            view.parameters.retain(|p| {
                kept.fields
                    .iter()
                    .chain(&kept.through_calculations)
                    .any(|f| f.name == p.name)
            });
        }
        (None, Some(source)) => {
            view.datasources
                .retain(|d| norm(source) == norm(&d.caption) || norm(source) == norm(&d.name));
            if view.datasources.is_empty() {
                return Err(bad_input(
                    "the workbook has no data source with the name given by --datasource; without --datasource every data source is listed",
                ));
            }
            view.worksheets.retain(|s| {
                view.datasources
                    .iter()
                    .any(|d| s.datasources.contains(&d.caption))
            });
        }
    }
    view.dashboards.retain(|d| {
        view.worksheets
            .iter()
            .any(|sheet| d.sheets.contains(&sheet.name))
    });
    Ok(())
}

/// `kumosql workbook view`: the data sources, fields, formulas, custom SQL, parameters, sheets
/// and dashboards of a workbook.
pub fn workbook_view(path: &Path, part: &WorkbookPart) -> Result<Envelope<WorkbookView>, CliError> {
    let mut view = open(path)?.view();
    narrow(&mut view, part)?;
    Ok(Envelope::new(Command::WorkbookView, view))
}

// ------------------------------------------------------------------ workbook find

/// Which sheets use a field, and what its formula is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkbookFindOutput {
    pub file: String,
    #[serde(flatten)]
    pub found: FindResult,
}

/// `kumosql workbook find`: a field or parameter by caption or internal name, with its formula,
/// what it reads, what reads it, and the sheets, filters and dashboards it reaches.
pub fn workbook_find(
    path: &Path,
    field: &str,
    datasource: Option<&str>,
) -> Result<Envelope<WorkbookFindOutput>, CliError> {
    let book = open(path)?;
    if norm(field).is_empty() {
        return Err(bad_args("the field name is empty"));
    }
    let found = workbooks::find_field(&book.view(), field, datasource);
    Ok(Envelope::new(
        Command::WorkbookFind,
        WorkbookFindOutput {
            file: book.label(),
            found,
        },
    ))
}

// ------------------------------------------------------------------ workbook tables

/// The warehouse tables a workbook reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkbookTablesOutput {
    pub file: String,
    /// Per data source: its tables, and the custom SQL that could not be parsed.
    pub datasources: Vec<DatasourceTables>,
    /// With `table`: who reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<FindTableResult>,
}

/// `kumosql workbook tables`: the tables each data source reads and, with `table`, the data
/// sources, sheets and dashboards that read that one.
pub fn workbook_tables(
    path: &Path,
    table: Option<&str>,
) -> Result<Envelope<WorkbookTablesOutput>, CliError> {
    let book = open(path)?;
    if table.is_some_and(|t| t.trim().trim_matches('`').is_empty()) {
        return Err(bad_args("the table name is empty"));
    }
    let view = book.view();
    Ok(Envelope::new(
        Command::WorkbookTables,
        WorkbookTablesOutput {
            file: book.label(),
            datasources: workbooks::tables_read(&view),
            search: table.map(|name| workbooks::find_table(&view, name)),
        },
    ))
}

// ------------------------------------------------------------------ workbook patch

/// Where a patched workbook goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PatchTarget {
    /// Nowhere: the change is only shown.
    #[default]
    Preview,
    /// Over the workbook itself.
    InPlace,
    /// To a new file. An existing file is never replaced.
    Copy(PathBuf),
}

/// What [`workbook_patch`] changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbookPatchArgs {
    pub path: PathBuf,
    pub patch: Patch,
    pub target: PatchTarget,
    /// The most lines of the XML diff in the report (`None`: all of them).
    pub max_diff_lines: Option<usize>,
}

/// What became of a patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchStatus {
    /// Verified and shown; no file was written.
    Preview,
    /// Verified and written.
    Written,
    /// The patch cannot be made as asked, or its result failed a check. No file was written.
    Refused,
}

/// A verified change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PatchChange {
    pub description: String,
    /// How many attribute values and texts differ in the XML.
    pub values_changed: usize,
    /// Every difference between the structured views, as `path: old -> new`.
    pub changes: Vec<String>,
    pub view_diff: Vec<String>,
    pub xml_diff: Vec<String>,
    /// The lines of the whole XML diff; more than `xml_diff` holds when it was cut.
    pub xml_diff_lines: usize,
    /// What was checked before the change counted as verified.
    pub checks: Vec<String>,
    pub warnings: Vec<String>,
    pub sha256_before: String,
    pub sha256_after: String,
}

/// The report of [`workbook_patch`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkbookPatchOutput {
    pub file: String,
    pub patch: &'static str,
    pub status: PatchStatus,
    /// The name of the file written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written: Option<String>,
    /// Why the patch was refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// The verified change; absent for a refused patch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<PatchChange>,
    /// A refused patch trips the gate `patch`. Absent otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gates: Vec<GateResult>,
}

fn suffix(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// The file a patch is written to, or `None` for a preview.
fn patch_file<'a>(args: &'a WorkbookPatchArgs) -> Result<Option<&'a Path>, CliError> {
    match &args.target {
        PatchTarget::Preview => Ok(None),
        PatchTarget::InPlace => Ok(Some(&args.path)),
        PatchTarget::Copy(copy) => {
            if copy.exists() {
                return Err(bad_args(format!(
                    "the output file {} exists; give a new name, or --apply to change the workbook itself",
                    display_name(copy)
                )));
            }
            if suffix(copy) != suffix(&args.path) {
                return Err(bad_args(format!(
                    "the output file must end in .{}, as the workbook does",
                    suffix(&args.path)
                )));
            }
            Ok(Some(copy))
        }
    }
}

/// The patch, its result when it was verified, and the file written.
type Patched = (Workbook, Result<PatchResult, String>, Option<PathBuf>);

fn run_patch(args: &WorkbookPatchArgs) -> Result<Patched, CliError> {
    let book = open(&args.path)?;
    let target = patch_file(args)?;
    let result = match patching::run(&book, &args.patch) {
        Ok(result) => result,
        Err(refused) => return Ok((book, Err(refused.0), None)),
    };
    let Some(target) = target else {
        return Ok((book, Ok(result), None));
    };
    match patching::write_result(&result, target) {
        Ok(()) => Ok((book, Ok(result), Some(target.to_path_buf()))),
        Err(refused) if refused.0.contains("changed on disk since it was read") => Ok((
            book,
            Err("the workbook changed on disk since it was read".into()),
            None,
        )),
        Err(_) => Err(CliError::new(
            ErrorKind::NotReadable,
            format!(
                "the patched workbook {} could not be written",
                display_name(target)
            ),
        )),
    }
}

/// `kumosql workbook patch`: rename a field, move a data source to other tables, or change a
/// color or a number format.
///
/// The edited workbook is parsed again and compared with the original, both as XML and as the
/// view [`workbook_view`] shows, and the patch is refused when anything but the asked change
/// differs. A preview unless [`WorkbookPatchArgs::target`] says where to write.
pub fn workbook_patch(args: &WorkbookPatchArgs) -> Result<Envelope<WorkbookPatchOutput>, CliError> {
    let (book, result, written) = run_patch(args)?;
    let mut output = WorkbookPatchOutput {
        file: book.label(),
        patch: args.patch.kind(),
        status: PatchStatus::Refused,
        written: written.as_deref().map(display_name),
        refused: None,
        change: None,
        gates: Vec::new(),
    };
    match result {
        Ok(result) => {
            output.status = if written.is_some() {
                PatchStatus::Written
            } else {
                PatchStatus::Preview
            };
            let shown = args.max_diff_lines.unwrap_or(usize::MAX);
            output.change = Some(PatchChange {
                sha256_before: kumosql_core::sha256_bytes_hex(&result.original),
                sha256_after: kumosql_core::sha256_bytes_hex(&result.patched),
                description: result.description,
                values_changed: result.values_changed,
                changes: result.changes,
                view_diff: result.view_diff,
                xml_diff_lines: result.xml_diff.len(),
                xml_diff: result.xml_diff.into_iter().take(shown).collect(),
                checks: result.checks,
                warnings: result.warnings,
            });
        }
        Err(reason) => {
            output.refused = Some(reason);
            output.gates.push(refused_gate());
        }
    }
    Ok(Envelope::new(Command::WorkbookPatch, output))
}

fn refused_gate() -> GateResult {
    GateResult {
        gate: "patch".into(),
        passed: false,
        measured: 1.0,
        threshold: 0.0,
        offenders: Vec::new(),
        message: "the patch was refused; no file was written".into(),
    }
}

// ------------------------------------------------------------------ notebook timeline

/// Which cells [`notebook_timeline`] shows, and how much of each.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NotebookPart {
    /// Only these cells, numbered from 1: `3,7-12,40-`.
    pub cells: Option<String>,
    /// Only the cells that raised an error.
    pub errors_only: bool,
    pub source_lines: usize,
    pub output_lines: usize,
    pub markdown_lines: usize,
}

impl Default for NotebookPart {
    fn default() -> Self {
        let defaults = TimelineOptions::default();
        NotebookPart {
            cells: defaults.cells,
            errors_only: defaults.errors_only,
            source_lines: defaults.source_lines,
            output_lines: defaults.output_lines,
            markdown_lines: defaults.markdown_lines,
        }
    }
}

/// `kumosql notebook timeline`: the cells of a notebook in order, with their outputs and errors
/// cut to a few lines each.
pub fn notebook_timeline(path: &Path, part: &NotebookPart) -> Result<Envelope<Timeline>, CliError> {
    require_file(path, "notebook")?;
    let notebook = notebooks::read_notebook(path).map_err(|error| {
        if error.0.starts_with("cannot read ") {
            CliError::new(
                ErrorKind::NotReadable,
                format!("the notebook {} could not be read", display_name(path)),
            )
        } else {
            bad_input(error.0)
        }
    })?;
    let options = TimelineOptions {
        source_lines: part.source_lines,
        output_lines: part.output_lines,
        markdown_lines: part.markdown_lines,
        cells: part.cells.clone(),
        errors_only: part.errors_only,
    };
    // The one failure left is a --cells value that does not parse.
    let timeline = notebooks::timeline(&notebook, &options)
        .map_err(|_| bad_args("--cells takes numbers and ranges, for example 3,7-12,40-"))?;
    Ok(Envelope::new(Command::NotebookTimeline, timeline))
}

// ------------------------------------------------------------------ requests

/// Text in place of the JSON document (`--format text`), made to be read whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AsText {
    /// The most characters printed. What is left out is said on the last line.
    pub max_chars: usize,
}

/// One of the commands of this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkbookRequest {
    /// [`workbook_view`].
    View {
        path: PathBuf,
        part: WorkbookPart,
        /// With the lines of each custom SQL query to show.
        text: Option<(AsText, usize)>,
    },
    /// [`workbook_find`].
    Find {
        path: PathBuf,
        field: String,
        datasource: Option<String>,
        text: bool,
    },
    /// [`workbook_tables`].
    Tables {
        path: PathBuf,
        table: Option<String>,
        text: bool,
    },
    /// [`workbook_patch`].
    Patch {
        args: Box<WorkbookPatchArgs>,
        text: bool,
    },
    /// [`notebook_timeline`].
    Timeline {
        path: PathBuf,
        part: NotebookPart,
        text: Option<AsText>,
    },
}

/// A text report, or the error document.
fn text(result: Result<String, CliError>, pretty: bool) -> Output {
    match result {
        Ok(body) => Output {
            stdout: format!("{}\n", body.trim_end_matches('\n')),
            stderr: None,
            exit_code: crate::EXIT_OK,
        },
        Err(error) => Output::error(&error, pretty),
    }
}

fn view_text(
    path: &Path,
    part: &WorkbookPart,
    limits: AsText,
    sql_lines: usize,
) -> Result<String, CliError> {
    let view = open(path)?.view();
    // Reports a name that matches nothing the way the JSON form does.
    narrow(&mut view.clone(), part)?;
    Ok(workbooks::render_text(
        &view,
        &TextOptions {
            max_chars: limits.max_chars,
            sheet: part.sheet.clone(),
            datasource: part.datasource.clone(),
            sql_lines,
        },
    ))
}

fn patch_text(args: &WorkbookPatchArgs, pretty: bool) -> Output {
    let (_, result, written) = match run_patch(args) {
        Ok(done) => done,
        Err(error) => return Output::error(&error, pretty),
    };
    match result {
        Ok(result) => text(
            Ok(result.render(
                args.max_diff_lines.unwrap_or(usize::MAX),
                written.as_deref().map(display_name).as_deref(),
                &display_name(&args.path),
            )),
            pretty,
        ),
        Err(reason) => crate::gates::trip(
            text(Ok(format!("refused: {reason}")), pretty),
            &crate::gates::failures(&[refused_gate()]),
        ),
    }
}

impl WorkbookRequest {
    pub(crate) fn run(&self, pretty: bool) -> Output {
        match self {
            Self::View {
                path,
                part,
                text: Some((limits, sql_lines)),
            } => text(view_text(path, part, *limits, *sql_lines), pretty),
            Self::View { path, part, .. } => Output::document(workbook_view(path, part), pretty),
            Self::Find {
                path,
                field,
                datasource,
                text: as_text,
            } => {
                let result = workbook_find(path, field, datasource.as_deref());
                if *as_text {
                    text(
                        result.map(|d| workbooks::render_find(&d.report.found)),
                        pretty,
                    )
                } else {
                    Output::document(result, pretty)
                }
            }
            Self::Tables {
                path,
                table,
                text: true,
            } => text(
                open(path).map(|book| match table {
                    Some(name) => {
                        workbooks::render_find_table(&workbooks::find_table(&book.view(), name))
                    }
                    None => workbooks::render_tables(&book.view()),
                }),
                pretty,
            ),
            Self::Tables { path, table, .. } => {
                Output::document(workbook_tables(path, table.as_deref()), pretty)
            }
            Self::Patch { args, text: true } => patch_text(args, pretty),
            Self::Patch { args, .. } => match workbook_patch(args) {
                Ok(document) => {
                    let failed = crate::gates::failures(&document.report.gates);
                    crate::gates::trip(Output::document(Ok(document), pretty), &failed)
                }
                Err(error) => Output::error(&error, pretty),
            },
            Self::Timeline {
                path,
                part,
                text: Some(limits),
            } => text(
                notebook_timeline(path, part)
                    .map(|d| notebooks::render_timeline(&d.report, limits.max_chars)),
                pretty,
            ),
            Self::Timeline { path, part, .. } => {
                Output::document(notebook_timeline(path, part), pretty)
            }
        }
    }
}
