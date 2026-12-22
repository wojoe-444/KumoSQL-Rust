//! Argument parsing for `workbook view|find|tables|patch` and `notebook timeline`.

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};
use kumosql_cli::{
    AsText, NotebookPart, PatchTarget, Request, WorkbookChange, WorkbookPart, WorkbookPatchArgs,
    WorkbookRequest,
};

/// What the command prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TextFormat {
    /// The command's JSON document.
    Json,
    /// Compact text, for a terminal or an agent.
    Text,
}

#[derive(Debug, Args)]
pub struct Printed {
    /// Output format: json (default) or text.
    #[arg(long, value_enum, default_value = "json")]
    pub format: TextFormat,
    /// Read local files only (the only mode).
    #[arg(long)]
    offline: bool,
    /// Indent the JSON.
    #[arg(long)]
    pub pretty: bool,
}

impl Printed {
    fn text(&self) -> bool {
        self.format == TextFormat::Text
    }
}

/// Where a patched workbook goes, and how much of the change is shown.
#[derive(Debug, Args)]
pub struct PatchOutput {
    /// Change the workbook itself. Without --apply or --output nothing is written.
    #[arg(long, conflicts_with = "output")]
    apply: bool,
    /// Write the changed workbook to this new file instead. An existing file is never replaced.
    #[arg(long, short = 'o', value_name = "FILE")]
    output: Option<PathBuf>,
    /// The most lines of the XML diff shown (default: all in JSON, 60 in text).
    #[arg(long, value_name = "N")]
    max_diff_lines: Option<usize>,
    #[command(flatten)]
    printed: Printed,
}

/// One change to a workbook.
#[derive(Debug, Subcommand)]
pub enum PatchKind {
    /// Rename a field or parameter as people see it: its caption, in the data source and in every
    /// sheet's copy.
    RenameField {
        /// The field, by caption or internal name.
        field: String,
        /// The new caption.
        caption: String,
        /// The data source of the field, when several have one of that name.
        #[arg(long, value_name = "NAME")]
        datasource: Option<String>,
        #[command(flatten)]
        to: PatchOutput,
    },
    /// Point a data source at other warehouse tables: its connection, its tables and the tables
    /// its custom SQL names. BigQuery connections only.
    SwapDatasource {
        /// The data source, by caption or internal name.
        datasource: String,
        /// The project its tables move to.
        #[arg(long, value_name = "PROJECT")]
        project: Option<String>,
        /// The dataset its tables move to.
        #[arg(long, value_name = "DATASET")]
        dataset: Option<String>,
        /// The project its queries are billed to.
        #[arg(long, value_name = "PROJECT")]
        billing_project: Option<String>,
        /// A table to replace; repeatable.
        #[arg(long = "table", value_name = "OLD=NEW")]
        tables: Vec<String>,
        /// A warehouse column that has a new name; repeatable.
        #[arg(long = "column", value_name = "OLD=NEW")]
        columns: Vec<String>,
        #[command(flatten)]
        to: PatchOutput,
    },
    /// Set a sheet's fixed mark color, or the color of one member of a dimension.
    SetColor {
        /// The color as #rrggbb.
        color: String,
        /// The sheet whose mark color to set.
        #[arg(long, value_name = "NAME", conflicts_with_all = ["field", "member"])]
        sheet: Option<String>,
        /// The dimension whose member to color.
        #[arg(long, value_name = "FIELD", requires = "member")]
        field: Option<String>,
        /// The value of the dimension to color.
        #[arg(long, value_name = "VALUE", requires = "field")]
        member: Option<String>,
        /// The data source of the dimension, when several have one of that name.
        #[arg(long, value_name = "NAME")]
        datasource: Option<String>,
        #[command(flatten)]
        to: PatchOutput,
    },
    /// Set a field's default number format, or the format one sheet gives it.
    SetFormat {
        /// The format as Tableau stores it, for example p0.0% or n#,##0.
        #[arg(value_name = "FORMAT")]
        number_format: String,
        /// The field, by caption or internal name.
        field: String,
        /// Set the format of this sheet, not the default.
        #[arg(long, value_name = "NAME")]
        sheet: Option<String>,
        /// The data source of the field, when several have one of that name.
        #[arg(long, value_name = "NAME")]
        datasource: Option<String>,
        #[command(flatten)]
        to: PatchOutput,
    },
}

/// Read or change one Tableau workbook (.twb or .twbx).
#[derive(Debug, Subcommand)]
pub enum WorkbookCmd {
    /// The data sources, fields, formulas, custom SQL, parameters, sheets and dashboards.
    View {
        /// The .twb or .twbx file.
        #[arg(value_name = "WORKBOOK")]
        path: PathBuf,
        /// Only this worksheet, its data sources and the dashboards that show it.
        #[arg(long, value_name = "NAME", conflicts_with = "datasource")]
        sheet: Option<String>,
        /// Only this data source and the sheets and dashboards that use it.
        #[arg(long, value_name = "NAME")]
        datasource: Option<String>,
        /// The most characters of the text form.
        #[arg(long, value_name = "N", default_value_t = 12_000)]
        max_chars: usize,
        /// Lines of each custom SQL query in the text form.
        #[arg(long, value_name = "N", default_value_t = 30)]
        sql_lines: usize,
        #[command(flatten)]
        printed: Printed,
    },
    /// Which sheets, filters and dashboards use a field, directly or through calculated fields,
    /// and what its formula is.
    Find {
        /// The .twb or .twbx file.
        #[arg(value_name = "WORKBOOK")]
        path: PathBuf,
        /// A field or parameter, by caption or internal name.
        field: String,
        /// Only in this data source.
        #[arg(long, value_name = "NAME")]
        datasource: Option<String>,
        #[command(flatten)]
        printed: Printed,
    },
    /// The warehouse tables each data source reads, custom SQL included.
    Tables {
        /// The .twb or .twbx file.
        #[arg(value_name = "WORKBOOK")]
        path: PathBuf,
        /// Also say which sheets and dashboards read this table (dataset.table or
        /// project.dataset.table).
        #[arg(long, value_name = "TABLE")]
        table: Option<String>,
        #[command(flatten)]
        printed: Printed,
    },
    /// Rename a field, move a data source to other tables, or change a color or a format.
    ///
    /// The change is verified by parsing the edited workbook again and is only shown unless
    /// --apply or --output is given. A refused patch exits with status 3.
    Patch {
        /// The .twb or .twbx file.
        #[arg(value_name = "WORKBOOK")]
        path: PathBuf,
        #[command(subcommand)]
        change: PatchKind,
    },
}

/// Read one Jupyter notebook.
#[derive(Debug, Subcommand)]
pub enum NotebookCmd {
    /// The cells in order with their outputs and errors, cut to a few lines each. Images and HTML
    /// are named with their size.
    Timeline {
        /// The .ipynb file (nbformat 4).
        #[arg(value_name = "NOTEBOOK")]
        path: PathBuf,
        /// Only these cells, numbered from 1: 3,7-12,40-.
        #[arg(long, value_name = "CELLS")]
        cells: Option<String>,
        /// Only the cells that raised an error.
        #[arg(long)]
        errors_only: bool,
        /// Lines of source per code cell.
        #[arg(long, value_name = "N", default_value_t = 20)]
        source_lines: usize,
        /// Lines per output.
        #[arg(long, value_name = "N", default_value_t = 12)]
        output_lines: usize,
        /// Lines per Markdown cell.
        #[arg(long, value_name = "N", default_value_t = 6)]
        markdown_lines: usize,
        /// The most characters of the text form.
        #[arg(long, value_name = "N", default_value_t = 12_000)]
        max_chars: usize,
        #[command(flatten)]
        printed: Printed,
    },
}

/// The lines of the XML diff in the text form.
const TEXT_DIFF_LINES: usize = 60;

fn patch(path: PathBuf, change: PatchKind) -> (WorkbookRequest, bool) {
    let (patch, to) = match change {
        PatchKind::RenameField {
            field,
            caption,
            datasource,
            to,
        } => (
            WorkbookChange::RenameField {
                field,
                new_caption: caption,
                datasource,
            },
            to,
        ),
        PatchKind::SwapDatasource {
            datasource,
            project,
            dataset,
            billing_project,
            tables,
            columns,
            to,
        } => (
            WorkbookChange::SwapDatasource {
                datasource,
                project,
                dataset,
                billing_project,
                tables,
                columns,
            },
            to,
        ),
        PatchKind::SetColor {
            color,
            sheet,
            field,
            member,
            datasource,
            to,
        } => (
            WorkbookChange::SetColor {
                color,
                sheet,
                field,
                member,
                datasource,
            },
            to,
        ),
        PatchKind::SetFormat {
            number_format,
            field,
            sheet,
            datasource,
            to,
        } => (
            WorkbookChange::SetFormat {
                format: number_format,
                field,
                sheet,
                datasource,
            },
            to,
        ),
    };
    let text = to.printed.text();
    let target = match to.output {
        Some(file) => PatchTarget::Copy(file),
        None if to.apply => PatchTarget::InPlace,
        None => PatchTarget::Preview,
    };
    let request = WorkbookRequest::Patch {
        args: Box::new(WorkbookPatchArgs {
            path,
            patch,
            target,
            max_diff_lines: to.max_diff_lines.or(text.then_some(TEXT_DIFF_LINES)),
        }),
        text,
    };
    (request, to.printed.pretty)
}

impl WorkbookCmd {
    pub fn request(self) -> (Request, bool) {
        let (request, pretty) = match self {
            Self::View {
                path,
                sheet,
                datasource,
                max_chars,
                sql_lines,
                printed,
            } => (
                WorkbookRequest::View {
                    path,
                    part: WorkbookPart { sheet, datasource },
                    text: printed.text().then_some((AsText { max_chars }, sql_lines)),
                },
                printed.pretty,
            ),
            Self::Find {
                path,
                field,
                datasource,
                printed,
            } => (
                WorkbookRequest::Find {
                    path,
                    field,
                    datasource,
                    text: printed.text(),
                },
                printed.pretty,
            ),
            Self::Tables {
                path,
                table,
                printed,
            } => (
                WorkbookRequest::Tables {
                    path,
                    table,
                    text: printed.text(),
                },
                printed.pretty,
            ),
            Self::Patch { path, change } => patch(path, change),
        };
        (Request::Workbook(request), pretty)
    }
}

impl NotebookCmd {
    pub fn request(self) -> (Request, bool) {
        let Self::Timeline {
            path,
            cells,
            errors_only,
            source_lines,
            output_lines,
            markdown_lines,
            max_chars,
            printed,
        } = self;
        let request = WorkbookRequest::Timeline {
            path,
            part: NotebookPart {
                cells,
                errors_only,
                source_lines,
                output_lines,
                markdown_lines,
            },
            text: printed.text().then_some(AsText { max_chars }),
        };
        (Request::Workbook(request), printed.pretty)
    }
}
