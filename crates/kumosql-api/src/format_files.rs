//! `kumosql format` and `kumosql fix` on files and folders of SQLX.
//!
//! The commands take SQL text. Given paths, they read each `.sqlx` file (a folder is searched
//! recursively, skipping hidden folders, `node_modules` and symbolic links; its `.sql` files are
//! read with `include_sql`, else counted; a file named on the command line is read whatever its
//! extension), edit it the way the text commands do, and
//! return a unified diff. Nothing is written unless `write` is set: then each changed file is
//! replaced in place through [`kumosql_core::fs_paths`]. That is the only file write these two
//! commands make, and it is limited to the files they were given.
//!
//! The formatter follows the project's `.sqlfluff` (see [`kumosql_sql::sqlfluff_config`]): the
//! files from the folder of each SQLX file up to the repository root (the first folder holding
//! `.git`) are layered, the nearest winning, or `sqlfluff` names one file for every path. Every
//! configured rule that cannot be honored is listed in the output by name.
//!
//! A file is replaced only when all of this holds, else it is reported `skipped` and left as it
//! is: it is UTF-8 with uniform line endings, it parses, every config block, `js` block,
//! operations block and `${...}` expression is the same bytes in the same order afterwards, and
//! the edit changed nothing but what the command is for. A byte-order mark and CRLF line
//! endings are kept.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use kumosql_sql::formatting::{format_with_diagnostics, FormatPreferences};
use kumosql_sql::sqlfluff_config::{NotHonored, SqlfluffConfig};
use kumosql_sql::sqlx::is_table_reference;
use kumosql_sql::{mask_sqlx, split_sqlx_sections};
use serde::Serialize;

use crate::sql::catalog_from_schema;
use crate::{fs_paths, CliError, Command, Envelope, ErrorKind};

/// The exit status of `--check` when a file would change.
pub const EXIT_CHANGES: i32 = 1;

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_FILES: usize = 50_000;

/// Which files to edit and whether to write them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileOptions {
    /// Files and folders. At least one.
    pub paths: Vec<PathBuf>,
    /// A `.sqlfluff` file to use for every path instead of looking for them.
    pub sqlfluff: Option<PathBuf>,
    /// Replace each changed file. Without it nothing is written.
    pub write: bool,
    /// Report success only when no file would change (the exit status is [`EXIT_CHANGES`]
    /// otherwise). Cannot be combined with `write`.
    pub check: bool,
    /// Also edit the `.sql` files of the folders. A file that is named is read either way.
    pub include_sql: bool,
}

/// One file in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileReport {
    /// The path as given, forward slashes; a path under a folder keeps the folder's name.
    pub path: String,
    /// `unchanged`, `changed` or `skipped`.
    pub status: &'static str,
    /// Why a file was skipped (a code, never SQL).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The first line that could not be read, when that is why the file was skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// The fix codes that changed the file (`fix` only).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub applied: Vec<String>,
    /// Statements the formatter could not parse and left as written (`format` only).
    #[serde(skip_serializing_if = "is_zero")]
    pub unparsed_statements: usize,
    /// Whether the file was replaced on disk.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub written: bool,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// What was read from `.sqlfluff` and what could not be honored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqlfluffReport {
    /// Whether any `.sqlfluff` was found.
    pub found: bool,
    /// The files read, relative to the folder given (`..` for a parent), forward slashes.
    pub sources: Vec<String>,
    /// The rules applied: formatting rule names for `format`, SQLFluff codes for `fix`.
    pub applied_rules: Vec<String>,
    /// Every configured rule or setting that cannot be honored, by rule name.
    pub not_honored: Vec<NotHonored>,
}

/// The document of `format` and `fix` on paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FilesOutput {
    /// Whether any file changed or, without `write`, would change.
    pub changed: bool,
    /// `diff`, `write` or `check`.
    pub mode: &'static str,
    pub files: Vec<FileReport>,
    /// `.sql` files in the folders given that were not read, for want of `include_sql`.
    #[serde(skip_serializing_if = "is_zero")]
    pub sql_files_not_read: usize,
    /// How many files were replaced.
    pub written: usize,
    pub sqlfluff: SqlfluffReport,
    /// One unified diff (`git apply` compatible) of every changed file.
    pub diff: String,
}

impl FilesOutput {
    /// The exit status: [`EXIT_CHANGES`] when `--check` found a change, else 0.
    pub fn exit_code(&self) -> i32 {
        if self.mode == "check" && self.changed {
            EXIT_CHANGES
        } else {
            0
        }
    }
}

enum Op<'a> {
    Format,
    Fix {
        rules: &'a [String],
        catalog: kumosql_types::TypeCatalog,
        unique_keys: &'a kumosql_rewrite::UniqueKeys,
    },
}

/// Format the SQLX files under `options.paths` with the project's `.sqlfluff`.
pub fn format_files(options: &FileOptions) -> Result<Envelope<FilesOutput>, CliError> {
    run(Command::Format, options, &Op::Format)
}

/// Apply SQLFluff fixes to the SQLX files under `options.paths`. With no `rules` the codes the
/// project's `.sqlfluff` selects (all eight without one) are applied.
pub fn fix_files(
    options: &FileOptions,
    rules: &[String],
    schema: Option<&kumosql_pipeline::SchemaFile>,
    unique_keys: &kumosql_rewrite::UniqueKeys,
) -> Result<Envelope<FilesOutput>, CliError> {
    if rules.iter().any(|r| {
        !kumosql_rewrite::FIX_RULES
            .iter()
            .any(|code| code.eq_ignore_ascii_case(r))
    }) {
        return Err(CliError::new(
            ErrorKind::BadArguments,
            "unknown SQLFluff rule",
        ));
    }
    run(
        Command::Fix,
        options,
        &Op::Fix {
            rules,
            catalog: catalog_from_schema(schema),
            unique_keys,
        },
    )
}

struct Item {
    abs: PathBuf,
    label: String,
    /// The folder `.sqlfluff` paths are shown relative to.
    anchor: PathBuf,
}

fn bad_args(message: &str) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".to_string())
}

/// `path` as given: forward slashes, no `.` parts. An absolute path shows only its last part.
fn given_label(path: &Path) -> String {
    if path.is_absolute() {
        return name_of(path);
    }
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::CurDir => None,
            other => Some(other.as_os_str().to_string_lossy().into_owned()),
        })
        .collect();
    parts.join("/")
}

fn join_label(prefix: &str, rest: &str) -> String {
    match (prefix.is_empty(), rest.is_empty()) {
        (true, _) => rest.to_string(),
        (_, true) => prefix.to_string(),
        _ => format!("{prefix}/{rest}"),
    }
}

/// The files to edit, and how many `.sql` files of the folders are not among them.
fn collect(paths: &[PathBuf], include_sql: bool) -> Result<(Vec<Item>, usize), CliError> {
    let mut sql_files = BTreeSet::new();
    let mut items: BTreeMap<PathBuf, Item> = BTreeMap::new();
    for arg in paths {
        let name = name_of(arg);
        let meta = fs_paths::metadata(arg).map_err(|_| {
            CliError::new(
                ErrorKind::NotFound,
                format!("the path {name} does not exist"),
            )
        })?;
        let abs = absolute(arg);
        if meta.is_file() {
            let anchor = abs.parent().map(Path::to_path_buf).unwrap_or_default();
            let label = given_label(arg);
            let label = if label.is_empty() { name } else { label };
            items
                .entry(abs.clone())
                .or_insert(Item { abs, label, anchor });
        } else if meta.is_dir() {
            let prefix = given_label(arg);
            let prefix = if arg.is_absolute() {
                name_of(arg)
            } else {
                prefix
            };
            let mut found = Vec::new();
            walk(arg, "", &mut found)?;
            for (path, rel) in found {
                let abs = absolute(&path);
                if !include_sql && !is_sqlx(&rel) {
                    sql_files.insert(abs);
                    continue;
                }
                let label = join_label(&prefix, &rel);
                items.entry(abs.clone()).or_insert(Item {
                    abs,
                    label,
                    anchor: absolute(arg),
                });
            }
        } else {
            return Err(CliError::new(
                ErrorKind::NotReadable,
                format!("the path {name} is neither a file nor a folder"),
            ));
        }
        if items.len() > MAX_FILES {
            return Err(CliError::new(
                ErrorKind::BadInput,
                format!("more than {MAX_FILES} files"),
            ));
        }
    }
    let mut list: Vec<Item> = items.into_values().collect();
    list.sort_by(|a, b| a.label.cmp(&b.label));
    // a `.sql` file can be named beside its folder
    let not_read = sql_files
        .iter()
        .filter(|file| !list.iter().any(|item| item.abs == **file))
        .count();
    Ok((list, not_read))
}

fn is_sqlx(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".sqlx")
}

/// The `.sqlx` and `.sql` files under `dir`.
fn walk(dir: &Path, rel: &str, out: &mut Vec<(PathBuf, String)>) -> Result<(), CliError> {
    let entries = fs_paths::read_dir(dir).map_err(|_| {
        CliError::new(
            ErrorKind::NotReadable,
            format!("cannot read the folder {}", name_of(dir)),
        )
    })?;
    let mut list: Vec<_> = entries.filter_map(Result::ok).collect();
    list.sort_by_key(|e| e.file_name());
    for entry in list {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        if kind.is_dir() {
            if name.starts_with('.') || name == "node_modules" {
                continue;
            }
            walk(&entry.path(), &child, out)?;
        } else if kind.is_file() && (is_sqlx(&name) || name.to_ascii_lowercase().ends_with(".sql"))
        {
            out.push((entry.path(), child));
        }
    }
    Ok(())
}

/// The `.sqlfluff` files from the repository root (or the filesystem root) down to `dir`.
fn config_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut at = Some(dir);
    while let Some(d) = at {
        let candidate = d.join(".sqlfluff");
        if fs_paths::is_file(&candidate) {
            found.push(candidate);
        }
        if fs_paths::exists(d.join(".git")) {
            break;
        }
        at = d.parent();
    }
    found.reverse();
    found
}

fn read_config(path: &Path) -> Result<String, CliError> {
    let name = name_of(path);
    let bad = || {
        CliError::new(
            ErrorKind::NotReadable,
            format!("cannot read the SQLFluff config {name} as UTF-8"),
        )
    };
    let meta = fs_paths::metadata(path).map_err(|_| {
        CliError::new(
            ErrorKind::NotFound,
            format!("the SQLFluff config {name} does not exist"),
        )
    })?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return Err(bad());
    }
    fs_paths::read_to_string(path).map_err(|_| bad())
}

/// The formatting style a `.sqlfluff` file asks for, with what was read from it.
pub(crate) fn style_of(path: &Path) -> Result<(FormatPreferences, SqlfluffReport), CliError> {
    let config = SqlfluffConfig::from_layers(&[read_config(path)?.as_str()]);
    let settings = config.format_settings();
    let report = SqlfluffReport {
        found: config.is_present(),
        sources: vec![name_of(path)],
        applied_rules: settings.active,
        not_honored: settings.not_honored,
    };
    Ok((settings.preferences, report))
}

/// `target` shown relative to `anchor`, with `..` for each folder above it.
fn relative_label(anchor: &Path, target: &Path) -> String {
    let a: Vec<_> = anchor.components().collect();
    let t: Vec<_> = target.components().collect();
    let common = a.iter().zip(&t).take_while(|(x, y)| x == y).count();
    if common == 0 {
        return name_of(target);
    }
    let mut parts: Vec<String> = vec!["..".to_string(); a.len() - common];
    parts.extend(
        t[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

struct Resolved {
    config: SqlfluffConfig,
    /// The files read, with their labels.
    sources: Vec<String>,
}

struct Text {
    bom: bool,
    crlf: bool,
    lf: String,
}

fn decode(bytes: &[u8]) -> Result<Text, &'static str> {
    let (bom, body) = match bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        Some(rest) => (true, rest),
        None => (false, bytes),
    };
    let text = std::str::from_utf8(body).map_err(|_| "not_utf8")?;
    if !text.contains('\r') {
        return Ok(Text {
            bom,
            crlf: false,
            lf: text.to_string(),
        });
    }
    let rest = text.replace("\r\n", "");
    if rest.contains('\r') || rest.contains('\n') {
        return Err("mixed_line_endings");
    }
    Ok(Text {
        bom,
        crlf: true,
        lf: text.replace("\r\n", "\n"),
    })
}

fn encode(original: &Text, lf: &str) -> String {
    let body = if original.crlf {
        lf.replace('\n', "\r\n")
    } else {
        lf.to_string()
    };
    if original.bom {
        format!("\u{feff}{body}")
    } else {
        body
    }
}

struct TemplateSpans {
    /// SQLX blocks (`config`, `js`, `pre_operations`, `post_operations`, `input`) and non-relation
    /// `${...}` expressions, kept strictly in order.
    ordered: Vec<String>,
    /// Pure literal relation calls (`${ref(...)}`, `${resolve(...)}`, `${self()}`).
    relations: Vec<String>,
}

fn collect_template_spans(text: &str) -> Option<TemplateSpans> {
    let mut ordered = Vec::new();
    let mut relations = Vec::new();
    for section in split_sqlx_sections(text).ok()? {
        if section.is_block() {
            ordered.push(format!("block:{:?}:{}", section.kind, section.text));
        } else {
            for r in mask_sqlx(&section.text).ok()?.restorations {
                if is_table_reference(&r.original) {
                    relations.push(r.original);
                } else {
                    ordered.push(format!("expr:{}", r.original));
                }
            }
        }
    }
    Some(TemplateSpans { ordered, relations })
}

/// Verify that SQLX blocks and interpolations are preserved byte-for-byte.
/// Blocks and non-relation expressions must stay in exact order; pure literal relation calls may
/// only change order (preserving exact multiset multiplicity) when `allow_relation_reorder` is
/// true (e.g., after `ST05` lifts a derived table into a `WITH` CTE).
pub(crate) fn template_spans_match(
    before: &str,
    after: &str,
    allow_relation_reorder: bool,
) -> bool {
    let (Some(b), Some(a)) = (
        collect_template_spans(before),
        collect_template_spans(after),
    ) else {
        return false;
    };
    if b.ordered != a.ordered {
        return false;
    }
    if b.relations == a.relations {
        return true;
    }
    if !allow_relation_reorder {
        return false;
    }
    let mut before_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for rel in &b.relations {
        *before_counts.entry(rel.as_str()).or_default() += 1;
    }
    let mut after_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for rel in &a.relations {
        *after_counts.entry(rel.as_str()).or_default() += 1;
    }
    before_counts == after_counts
}

enum Edit {
    Same,
    New {
        text: String,
        applied: Vec<String>,
        unparsed: usize,
    },
    /// A code, and the line that could not be read.
    Skip(String, Option<usize>),
}

fn edit_text(text: &str, op: &Op<'_>, prefs: &FormatPreferences, codes: Option<&[String]>) -> Edit {
    let (after, applied, unparsed) = match op {
        Op::Format => {
            if prefs.rules.is_empty() {
                return Edit::Same;
            }
            let outcome = format_with_diagnostics(text, prefs);
            if let Some(d) = outcome
                .diagnostics
                .iter()
                .find(|d| d.code != "statements_not_formatted")
            {
                // the formatter does not place every error
                let line = usize::try_from(d.line).ok().filter(|line| *line > 0);
                let line = line.or_else(|| crate::sql::syntax_error_line(text));
                return Edit::Skip(d.code.clone(), line);
            }
            (outcome.sql, Vec::new(), outcome.kept_statements)
        }
        Op::Fix {
            catalog,
            unique_keys,
            ..
        } => {
            let selected: Vec<&str> = codes
                .map(|c| c.iter().map(String::as_str).collect())
                .unwrap_or_default();
            if matches!(codes, Some([])) {
                return Edit::Same;
            }
            match kumosql_rewrite::fix_sql(text, &selected, catalog, unique_keys) {
                Ok(out) => (
                    out.sql,
                    out.applied.iter().map(|c| c.to_string()).collect(),
                    0,
                ),
                Err(_) => {
                    let line = crate::sql::syntax_error_line(text);
                    return Edit::Skip("not_one_parseable_query".into(), line);
                }
            }
        }
    };
    if after == text {
        return Edit::Same;
    }
    let allow_relation_reorder =
        matches!(op, Op::Fix { .. }) && applied.iter().any(|r| r == "ST05");
    if template_spans_match(text, &after, allow_relation_reorder) {
        Edit::New {
            text: after,
            applied,
            unparsed,
        }
    } else {
        Edit::Skip("template_changed".into(), None)
    }
}

fn run(
    command: Command,
    options: &FileOptions,
    op: &Op<'_>,
) -> Result<Envelope<FilesOutput>, CliError> {
    if options.paths.is_empty() {
        return Err(bad_args("give at least one file or folder"));
    }
    if options.write && options.check {
        return Err(bad_args("--write and --check cannot be combined"));
    }
    let explicit = match &options.sqlfluff {
        Some(path) => Some((read_config(path)?, name_of(path))),
        None => None,
    };
    let (items, sql_files_not_read) = collect(&options.paths, options.include_sql)?;
    let mut resolved: BTreeMap<Vec<PathBuf>, Resolved> = BTreeMap::new();
    let mut files = Vec::new();
    let mut diffs = String::new();
    let mut written = 0usize;
    let mut sources: BTreeSet<String> = BTreeSet::new();
    let mut applied_rules: BTreeSet<String> = BTreeSet::new();
    let mut not_honored: BTreeSet<NotHonored> = BTreeSet::new();
    let mut found = false;
    for item in &items {
        let skipped = |reason: &str| FileReport {
            path: item.label.clone(),
            status: "skipped",
            reason: Some(reason.to_string()),
            line: None,
            applied: Vec::new(),
            unparsed_statements: 0,
            written: false,
        };
        let layers = match &explicit {
            Some(_) => Vec::new(),
            None => config_files(item.abs.parent().unwrap_or(&item.abs)),
        };
        if !resolved.contains_key(&layers) {
            let value = match &explicit {
                Some((text, name)) => Resolved {
                    config: SqlfluffConfig::from_layers(&[text.as_str()]),
                    sources: vec![name.clone()],
                },
                None => {
                    let mut texts = Vec::new();
                    let mut labels = Vec::new();
                    for path in &layers {
                        texts.push(read_config(path)?);
                        labels.push(relative_label(&item.anchor, path));
                    }
                    let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
                    Resolved {
                        config: SqlfluffConfig::from_layers(&refs),
                        sources: labels,
                    }
                }
            };
            resolved.insert(layers.clone(), value);
        }
        let r = &resolved[&layers];
        found |= r.config.is_present();
        sources.extend(r.sources.iter().cloned());
        let (prefs, codes) = match op {
            Op::Format => {
                let s = r.config.format_settings();
                applied_rules.extend(s.active.iter().cloned());
                not_honored.extend(s.not_honored.iter().cloned());
                (s.preferences, None)
            }
            Op::Fix { rules, .. } => {
                let codes: Option<Vec<String>> = if !rules.is_empty() {
                    Some(rules.iter().map(|c| c.to_ascii_uppercase()).collect())
                } else if r.config.is_present() {
                    Some(r.config.fix_settings().codes)
                } else {
                    None
                };
                if r.config.is_present() {
                    not_honored.extend(r.config.fix_settings().not_honored);
                }
                match &codes {
                    Some(c) => applied_rules.extend(c.iter().cloned()),
                    None => applied_rules
                        .extend(kumosql_rewrite::FIX_RULES.iter().map(|c| c.to_string())),
                }
                (FormatPreferences::default(), codes)
            }
        };
        let too_big = fs_paths::metadata(&item.abs)
            .map(|m| m.len() > MAX_FILE_BYTES)
            .unwrap_or(false);
        if too_big {
            files.push(skipped("file_too_large"));
            continue;
        }
        let Ok(bytes) = fs_paths::read(&item.abs) else {
            files.push(skipped("not_readable"));
            continue;
        };
        let text = match decode(&bytes) {
            Ok(t) => t,
            Err(reason) => {
                files.push(skipped(reason));
                continue;
            }
        };
        match edit_text(&text.lf, op, &prefs, codes.as_deref()) {
            Edit::Same => files.push(FileReport {
                path: item.label.clone(),
                status: "unchanged",
                reason: None,
                line: None,
                applied: Vec::new(),
                unparsed_statements: 0,
                written: false,
            }),
            Edit::Skip(reason, line) => files.push(FileReport {
                line,
                ..skipped(&reason)
            }),
            Edit::New {
                text: after,
                applied,
                unparsed,
            } => {
                let new_text = encode(&text, &after);
                let old_text = encode(&text, &text.lf);
                diffs.push_str(&kumosql_refactor::util::unified_diff(
                    &item.label,
                    Some(&old_text),
                    Some(&new_text),
                ));
                let mut did_write = false;
                if options.write {
                    fs_paths::write(&item.abs, new_text.as_bytes()).map_err(|_| {
                        CliError::new(
                            ErrorKind::NotReadable,
                            format!("cannot write the file {}", name_of(&item.abs)),
                        )
                    })?;
                    did_write = true;
                    written += 1;
                }
                files.push(FileReport {
                    path: item.label.clone(),
                    status: "changed",
                    reason: None,
                    line: None,
                    applied,
                    unparsed_statements: unparsed,
                    written: did_write,
                });
            }
        }
    }
    let changed = files.iter().any(|f| f.status == "changed");
    Ok(Envelope::new(
        command,
        FilesOutput {
            changed,
            mode: if options.write {
                "write"
            } else if options.check {
                "check"
            } else {
                "diff"
            },
            files,
            sql_files_not_read,
            written,
            sqlfluff: SqlfluffReport {
                found,
                sources: sources.into_iter().collect(),
                applied_rules: applied_rules.into_iter().collect(),
                not_honored: not_honored.into_iter().collect(),
            },
            diff: diffs,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::template_spans_match;

    #[test]
    fn template_guard_allows_relation_reorder_only_when_requested() {
        let before =
            "config { type: \"view\" }\nSELECT * FROM ${ref(\"orders\")} JOIN ${ref(\"items\")} ON TRUE\n";
        let swapped =
            "config { type: \"view\" }\nSELECT * FROM ${ref(\"items\")} JOIN ${ref(\"orders\")} ON TRUE\n";
        assert!(!template_spans_match(before, swapped, false));
        assert!(template_spans_match(before, swapped, true));
        // Dropping or duplicating a relation ref is always rejected even with ST05.
        let dropped = "config { type: \"view\" }\nSELECT * FROM ${ref(\"orders\")}\n";
        let dup =
            "config { type: \"view\" }\nSELECT * FROM ${ref(\"orders\")} JOIN ${ref(\"orders\")} ON TRUE\n";
        assert!(!template_spans_match(before, dropped, true));
        assert!(!template_spans_match(before, dup, true));
        // Reordering non-relation expressions or changing config blocks is always rejected.
        let dyn_before = "config { type: \"view\" }\nSELECT * FROM ${ref(\"orders\")} ${when(true, \"WHERE 1=1\")} ${when(false, \"AND 2=2\")}\n";
        let dyn_swapped = "config { type: \"view\" }\nSELECT * FROM ${ref(\"orders\")} ${when(false, \"AND 2=2\")} ${when(true, \"WHERE 1=1\")}\n";
        assert!(!template_spans_match(dyn_before, dyn_swapped, true));
        let cfg_changed =
            "config { type: \"table\" }\nSELECT * FROM ${ref(\"items\")} JOIN ${ref(\"orders\")} ON TRUE\n";
        assert!(!template_spans_match(before, cfg_changed, true));
    }
}
