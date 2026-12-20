//! `--format`, `--json-link` and `--max-chars` of `change-report`, `untangle` and
//! `project-checks`.

use clap::{Args, ValueEnum};
use kumosql_cli::{OutputFormat, RenderedRequest, Request};

/// What the command prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FormatArg {
    /// The command's JSON document.
    Json,
    /// A pull request comment: a summary table and collapsible details.
    Markdown,
    /// SARIF 2.1.0 for code scanning (findings at the .sqlx file and line).
    Sarif,
}

#[derive(Args, Debug, Clone)]
pub struct FormatArgs {
    /// Output format: json (default), markdown (a pull request comment) or sarif (SARIF 2.1.0).
    #[arg(long, value_enum, default_value = "json")]
    pub format: FormatArg,
    /// A link to the full JSON document, written into the Markdown (http:// or https://).
    #[arg(long = "json-link", value_name = "URL")]
    pub json_link: Option<String>,
    /// The most characters of the Markdown (200 to 1000000; default 60000: GitHub rejects a
    /// comment over 65536). Whole sections are left out, never half a row.
    #[arg(long = "max-chars", value_name = "N")]
    pub max_chars: Option<usize>,
}

impl FormatArgs {
    /// `request`, printed in the format asked. JSON without options is the request itself.
    pub fn apply(self, request: Request) -> Request {
        let format = match self.format {
            FormatArg::Json => OutputFormat::Json,
            FormatArg::Markdown => OutputFormat::Markdown,
            FormatArg::Sarif => OutputFormat::Sarif,
        };
        if format == OutputFormat::Json && self.json_link.is_none() && self.max_chars.is_none() {
            return request;
        }
        Request::Rendered(Box::new(RenderedRequest {
            request,
            format,
            json_link: self.json_link,
            max_chars: self.max_chars,
        }))
    }
}
