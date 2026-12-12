//! Explicit text inputs. Only this binary reads stdin.
use std::io::Read;

use clap::Args;
use kumosql_cli::malloy_input::{MalloyText, MAX_FILE};
use kumosql_cli::{CliError, ErrorKind};

#[derive(Args, Debug)]
pub(super) struct TextArgs {
    /// Analyze inline Malloy instead of a file or folder.
    #[arg(long, conflicts_with = "stdin", allow_hyphen_values = true)]
    text: Option<String>,
    /// Read the main Malloy document from standard input (UTF-8).
    #[arg(long)]
    stdin: bool,
    /// Relative name for --text or --stdin (default main.malloy).
    #[arg(long)]
    name: Option<String>,
    /// Additional named Malloy document (repeatable, memory mode only).
    #[arg(long, value_name = "NAME=TEXT")]
    buffer: Vec<String>,
}

pub(super) fn bad_args(message: &str) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

impl TextArgs {
    /// Whether the main Malloy document comes from standard input.
    pub(super) fn uses_stdin(&self) -> bool {
        self.stdin
    }

    pub(super) fn input(self, has_path: bool) -> Result<Option<MalloyText>, CliError> {
        if self.text.is_none() && !self.stdin {
            if self.name.is_some() || !self.buffer.is_empty() {
                return Err(bad_args("--name and --buffer require --text or --stdin"));
            }
            return Ok(None);
        }
        if has_path {
            return Err(bad_args("give a path, --text or --stdin only once"));
        }
        let buffers = self
            .buffer
            .iter()
            .map(|pair| {
                let (name, text) = pair
                    .split_once('=')
                    .ok_or_else(|| bad_args("expected --buffer NAME=TEXT"))?;
                Ok((name.to_owned(), text.to_owned()))
            })
            .collect::<Result<_, CliError>>()?;
        let text = match self.text {
            Some(text) => text,
            None => {
                let mut bytes = Vec::new();
                std::io::stdin()
                    .lock()
                    .take(MAX_FILE + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| {
                        CliError::new(ErrorKind::BadInput, "could not read standard input")
                    })?;
                String::from_utf8(bytes).map_err(|_| {
                    CliError::new(
                        ErrorKind::BadInput,
                        "expected UTF-8 Malloy on standard input",
                    )
                })?
            }
        };
        Ok(Some(MalloyText {
            name: self.name.unwrap_or_else(|| "main.malloy".into()),
            text,
            buffers,
        }))
    }
}
