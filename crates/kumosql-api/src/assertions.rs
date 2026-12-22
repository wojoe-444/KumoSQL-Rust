//! `kumosql assertions`: which declared assertions became facts, which documented keys have the
//! assertions they should, and how the checks KumoSQL would generate compare with the declared ones.
//!
//! The analysis is [`kumosql_analysis::assertion_audit`] over [`kumosql_analysis::assertion_facts`].
//! This module reads the files: the project, the documents named by the caller (or by the
//! `documented_keys` key of `kumosql.yaml`) and an optional contracts manifest. It writes nothing
//! and makes no network call.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kumosql_analysis::assertion_audit::{
    audit, is_comparable, parse_documented_descriptions, parse_documented_keys, AuditInput,
    DiffCounts, DocumentedDescription, DocumentedKey, DocumentedKeyStatus, Expected, ExpectedFrom,
    KeyStatus, RoundTrip,
};
use kumosql_analysis::assertion_facts::{
    mine_pipeline_entries, AssertionEntry, EntryStatus, ReasonCode,
};
use kumosql_pipeline::{InputResolution, SchemaFile};
use serde::Serialize;

use crate::input::read_text_file;
use crate::proofs::load_contracts;
use crate::{display_name, load_project_with, load_schema, CliError, Command, Envelope, ErrorKind};

/// The most documents read in one run.
pub const MAX_DOC_FILES: usize = 5_000;
/// The largest document read, in bytes.
pub const MAX_DOC_BYTES: u64 = 1024 * 1024;
const MAX_DEPTH: usize = 8;

/// Counts over the whole report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    /// Declared assertions (each inline claim, merge key and assertion action).
    pub assertions: usize,
    pub mined: usize,
    pub partly_mined: usize,
    pub unmined: usize,
    /// Assertions that are disabled or possibly disabled, mined or not.
    pub not_running: usize,
    /// How often each reason code occurs (an assertion with two reasons counts in both).
    pub reasons: BTreeMap<String, usize>,
    /// Documented keys by status.
    pub documented_keys: BTreeMap<String, usize>,
    pub round_trip: DiffCounts,
}

/// A document that could not be read as documented keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DocProblem {
    pub doc: String,
    pub problem: String,
}

/// What was read for the documented keys.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DocsRead {
    /// Files read (Markdown and YAML files of the documents named).
    pub files: usize,
    /// Files that documented at least one key.
    pub files_with_keys: usize,
    /// Files that could not be read as keys, with the reason.
    pub problems: Vec<DocProblem>,
}

/// The code of the hint given when documents were scanned and none held a `keys:` block.
pub const NO_DOCUMENTED_KEYS: &str = "no_documented_keys";

/// A fixed explanation of an input that was read but yielded nothing. A hint carries a count and
/// fixed text, never a file name or file contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hint {
    /// A stable code, such as `no_documented_keys`.
    pub code: String,
    pub message: String,
    /// Files read for the documented keys.
    pub files_scanned: usize,
    /// The expected shape of a `keys:` block, as the front matter of a Markdown file.
    pub example: String,
}

fn no_documented_keys(files_scanned: usize) -> Hint {
    Hint {
        code: NO_DOCUMENTED_KEYS.to_string(),
        message: "The scanned files hold no `keys:` block, so no documented keys were checked. \
                  Add a block like the example to the YAML front matter of a Markdown file (between \
                  `---` lines) or to a YAML file: each table maps to a key column, or to a list of \
                  key columns and composite key column lists."
            .to_string(),
        files_scanned,
        example: "---\nkeys:\n  dataset.orders: [order_id]\n  dataset.order_items: [[order_id, line_no]]\n---"
            .to_string(),
    }
}

/// The body of a `kumosql/assertions/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssertionsOutput {
    pub summary: Summary,
    /// One entry per declared assertion: its facts or its reason codes.
    pub assertions: Vec<AssertionEntry>,
    /// Each documented key with its assertion status. Empty without documents.
    pub documented_keys: Vec<DocumentedKeyStatus>,
    /// Expected checks (documented keys, contracts) against declared assertions.
    pub round_trip: RoundTrip,
    pub docs: DocsRead,
    /// Notes on inputs that were read but gave nothing. Left out when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<Hint>,
    /// How many actions were resolved from a compiled graph (`--compiled`) and how many from raw
    /// files.
    pub resolution: InputResolution,
}

/// Audit the assertions of a Dataform project.
///
/// `documented` are files or folders holding documented keys (see
/// [`kumosql_analysis::assertion_audit::parse_documented_keys`]); `contracts` is an optional
/// manifest whose enabled unique, not-null and row-predicate facts are expected too.
pub fn assertions(
    project_dir: &Path,
    documented: &[PathBuf],
    contracts: Option<&Path>,
    schema: Option<&Path>,
) -> Result<Envelope<AssertionsOutput>, CliError> {
    assertions_with_schema(
        project_dir,
        None,
        documented,
        contracts,
        load_schema(schema)?.as_ref(),
    )
}

pub(crate) fn assertions_with_schema(
    project_dir: &Path,
    compiled: Option<&Path>,
    documented: &[PathBuf],
    contracts: Option<&Path>,
    schema: Option<&SchemaFile>,
) -> Result<Envelope<AssertionsOutput>, CliError> {
    let pipeline = load_project_with(project_dir, schema, compiled)?;
    let (docs, keys) = read_documents(documented)?;
    let mut expected: Vec<Expected> = Vec::new();
    let mut not_compared = 0;
    if let Some(path) = contracts {
        let set = load_contracts(path)?;
        for c in set.contracts() {
            if c.disabled || !is_comparable(&c.fact) {
                not_compared += 1;
                continue;
            }
            expected.push(Expected {
                fact: c.fact.clone(),
                from: ExpectedFrom::Contract {
                    label: c.label.clone(),
                },
            });
        }
    }
    let (mined, entries) = mine_pipeline_entries(&pipeline);
    let report = audit(&AuditInput {
        pipeline: &pipeline,
        mined: &mined,
        entries: &entries,
        documented: &keys,
        contracts: &expected,
        contracts_not_compared: not_compared,
    });
    let mut entries = entries;
    entries.sort_by(|a, b| {
        (
            &a.model,
            &a.path,
            a.span.as_ref().map(|s| (s.line, s.column)),
            &a.config_key,
        )
            .cmp(&(
                &b.model,
                &b.path,
                b.span.as_ref().map(|s| (s.line, s.column)),
                &b.config_key,
            ))
    });
    let summary = summarize(&entries, &report.documented_keys, &report.round_trip);
    let hints = if !documented.is_empty() && docs.files_with_keys == 0 {
        vec![no_documented_keys(docs.files)]
    } else {
        Vec::new()
    };
    Ok(Envelope::new(
        Command::Assertions,
        AssertionsOutput {
            summary,
            assertions: entries,
            documented_keys: report.documented_keys,
            round_trip: report.round_trip,
            docs,
            hints,
            resolution: pipeline.input_resolution(),
        },
    ))
}

fn summarize(
    entries: &[AssertionEntry],
    keys: &[DocumentedKeyStatus],
    round_trip: &RoundTrip,
) -> Summary {
    let mut s = Summary {
        assertions: entries.len(),
        round_trip: round_trip.counts.clone(),
        ..Summary::default()
    };
    for e in entries {
        match e.status {
            EntryStatus::Mined => s.mined += 1,
            EntryStatus::PartlyMined => s.partly_mined += 1,
            EntryStatus::Unmined => s.unmined += 1,
        }
        if e.not_running() {
            s.not_running += 1;
        }
        for r in &e.reasons {
            *s.reasons.entry(r.code.as_str().to_string()).or_default() += 1;
        }
    }
    for k in keys {
        let name = match k.status {
            KeyStatus::Declared => "declared",
            KeyStatus::MissingUnique => "missing_unique",
            KeyStatus::MissingNonNull => "missing_non_null",
            KeyStatus::ModelNotFound => "model_not_found",
        };
        *s.documented_keys.entry(name.to_string()).or_default() += 1;
    }
    let _ = ReasonCode::Disabled;
    s
}

/// The files of `paths` that can hold documented keys, with the label each is reported under: a
/// file by its name, a file of a folder by the folder's name and its path below it.
fn collect_docs(paths: &[PathBuf]) -> Result<Vec<(String, PathBuf)>, CliError> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for path in paths {
        if path.is_file() {
            out.push((display_name(path), path.clone()));
        } else if path.is_dir() {
            let root = display_name(path);
            walk(path, &root, 0, &mut out)?;
        } else if path.exists() {
            return Err(CliError::new(
                ErrorKind::NotReadable,
                format!(
                    "the documented keys path {} is not a file or folder",
                    display_name(path)
                ),
            ));
        } else {
            return Err(CliError::new(
                ErrorKind::NotFound,
                format!(
                    "the documented keys path {} does not exist",
                    display_name(path)
                ),
            ));
        }
        if out.len() > MAX_DOC_FILES {
            return Err(CliError::new(
                ErrorKind::BadInput,
                format!("more than {MAX_DOC_FILES} documents to read"),
            ));
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn walk(
    dir: &Path,
    label: &str,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), CliError> {
    let read = std::fs::read_dir(dir).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!(
                "cannot read the documented keys folder {}",
                display_name(dir)
            ),
        )
    })?;
    let mut children: Vec<(String, PathBuf)> = read
        .filter_map(Result::ok)
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    children.sort();
    for (name, path) in children {
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let child = format!("{label}/{name}");
        if path.is_dir() {
            if depth < MAX_DEPTH {
                walk(&path, &child, depth + 1, out)?;
            }
        } else if path.is_file() && has_doc_extension(&name) {
            out.push((child, path));
        }
        if out.len() > MAX_DOC_FILES {
            break;
        }
    }
    Ok(())
}

fn has_doc_extension(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".md", ".markdown", ".yaml", ".yml"]
        .iter()
        .any(|e| lower.ends_with(e))
}

fn read_documents(paths: &[PathBuf]) -> Result<(DocsRead, Vec<DocumentedKey>), CliError> {
    let (docs, keys, _) = read_documents_with(paths, false)?;
    Ok((docs, keys))
}

/// The documented keys of the documents, and with `descriptions` their documented table
/// descriptions too (a document that cannot be read as either is reported in `problems`).
pub(crate) fn read_documents_with(
    paths: &[PathBuf],
    descriptions: bool,
) -> Result<(DocsRead, Vec<DocumentedKey>, Vec<DocumentedDescription>), CliError> {
    let mut docs = DocsRead::default();
    let mut keys = Vec::new();
    let mut described = Vec::new();
    for (label, path) in collect_docs(paths)? {
        docs.files += 1;
        let text = match read_text_file(
            &path,
            "documented keys file",
            MAX_DOC_BYTES,
            ErrorKind::NotReadable,
        ) {
            Ok(text) => text,
            Err(e) => {
                docs.problems.push(DocProblem {
                    doc: label,
                    problem: e.message,
                });
                continue;
            }
        };
        match parse_documented_keys(&label, &text) {
            Ok(found) => {
                if !found.is_empty() {
                    docs.files_with_keys += 1;
                }
                keys.extend(found);
            }
            Err(e) => docs.problems.push(DocProblem {
                doc: label.clone(),
                problem: e.to_string(),
            }),
        }
        if descriptions {
            match parse_documented_descriptions(&label, &text) {
                Ok(found) => described.extend(found),
                Err(e) => docs.problems.push(DocProblem {
                    doc: label,
                    problem: e.to_string(),
                }),
            }
        }
    }
    Ok((docs, keys, described))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions() {
        assert!(has_doc_extension("Tables.MD"));
        assert!(has_doc_extension("keys.yml"));
        assert!(!has_doc_extension("keys.json"));
    }
}
