//! `convert_to_sqlx`: GoogleSQL (a workbook, a job's script, DDL and DML) as Dataform SQLX files.
//!
//! A thin wrapper over [`kumosql_pipeline::to_sqlx::convert`]. Offline and read-only: the files
//! come back in the answer, nothing is written and no SQL runs. No project is needed.
//!
//! * `converted`: every statement became a file; `files` holds `path` and `contents`;
//! * `cannot_convert`: the conversion refused the input as a whole (it is atomic).
//!
//! A file is never shortened: one that does not fit the size bound is left off the page and the
//! answer names `offset` or `max_bytes` to ask for it; one too large for any answer is listed with
//! its size and no `contents`.

use crate::answer::{clip, Answer, Listing, ToolError, MAX_BYTES};
use crate::json::J;
use crate::project::Project;
use crate::registry::{string, Args, Tool};

/// Longest input accepted, in bytes.
pub const MAX_TEXT: usize = 100_000;
/// Most files on one page.
const PAGE: usize = 20;
/// A file whose contents are longer than this cannot fit any answer whole.
const MAX_CONTENTS: usize = MAX_BYTES - 2_000;

pub fn tool() -> Tool {
    Tool {
        name: "convert_to_sqlx",
        title: "Convert SQL to Dataform SQLX",
        description: "Convert GoogleSQL (a workbook, a scheduled job's script, CREATE TABLE AS, views, INSERT, UPDATE, MERGE, CALL) into Dataform SQLX files. No project required. Offline: writes nothing and runs no SQL. Returns each file's path and contents, and warnings to review before deploying.",
        properties: vec![(
            "sql",
            string("The SQL to convert (a workbook, a job's script, or ordered statements)."),
        )],
        required: &["sql"],
        open_world: false,
        run: convert,
        assets: None,
    }
}

fn convert(_: &Project, args: &Args) -> Result<Answer, ToolError> {
    let text = args
        .str("sql")
        .ok_or_else(|| ToolError::new("supply SQL to convert"))?;
    if text.len() > MAX_TEXT {
        return Err(ToolError::new(
            "the SQL is too long (100,000 bytes at most)",
        ));
    }
    let mut answer = Answer::new("");
    let conversion = match kumosql_pipeline::to_sqlx::convert(text) {
        Ok(conversion) => conversion,
        Err(reason) => {
            answer.summary = "Cannot convert this SQL; no files were proposed.".into();
            answer.field("verdict", "cannot_convert");
            answer.unknown("conversion", clip(&reason, 200));
            answer.next("Fix the reported statement or split the script, then convert again.");
            return Ok(answer);
        }
    };
    let total = conversion.files.len();
    answer.summary = format!(
        "Converted to {total} SQLX file{} with {} warning{}; nothing was written.",
        crate::answer::plural(total),
        conversion.warnings.len(),
        crate::answer::plural(conversion.warnings.len()),
    );
    answer.field("verdict", "converted");
    answer.count("files", total);
    answer.count("warnings", conversion.warnings.len());
    let mut too_large = Vec::new();
    let files: Vec<J> = conversion
        .files
        .iter()
        .map(|file| {
            let entry = J::map()
                .with("path", file.path.as_str())
                .with("bytes", file.contents.len());
            if file.contents.len() > MAX_CONTENTS {
                too_large.push(file.path.clone());
                entry
            } else {
                entry.with("contents", file.contents.as_str())
            }
        })
        .collect();
    let warnings: Vec<J> = conversion
        .warnings
        .iter()
        .map(|w| J::from(w.as_str()))
        .collect();
    answer.list(
        "warnings",
        Listing::new(warnings).must_show("the conversion warnings"),
    );
    answer.list(
        "files",
        Listing::page(&files, args.offset(), PAGE).primary(),
    );
    for path in &too_large {
        answer.unknown(
            format!("contents of {}", clip(path, 80)),
            format!("the file is longer than {MAX_CONTENTS} bytes, more than one answer holds"),
        );
    }
    if !too_large.is_empty() {
        answer.next("Convert the statements of a file that is too large on their own, or use `kumosql to-sqlx`.");
    }
    answer.next("Review the warnings, then write each file at its path in your Dataform project.");
    Ok(answer)
}
