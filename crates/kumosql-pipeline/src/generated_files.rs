//! Generated files: SQLX or SQL a generator wrote from a spec, marked by a header comment.
//!
//! A project that generates some of its models marks each generated file with a comment near the
//! top, for example `-- Generated from specs/orders.yaml. Do not edit.`. The next generation run
//! overwrites an edit of such a file, so analyses treat the file as owned by its spec: a refactor
//! leaves it alone unless asked (`--include-generated`) and a finding about it names the spec.
//!
//! The loader ([`crate::loader`]) reads the header of every `.sqlx` and `.sql` file and records each match in [`crate::Pipeline::generated_files`]: the file, the spec
//! path the marker names (normalized relative to the project root), the action key of the model
//! the file defines, and typed [`GeneratedReason`]s when the file is not a live, configured
//! action. Nothing is read beyond the project's own files: the spec path is recorded, never
//! opened, and a spec that points outside the project is reported as
//! [`GeneratedReason::SpecOutsideProject`] without echoing the path.
//!
//! # The marker
//!
//! The marker is a string matched case-insensitively at the start of a header line (leading
//! whitespace ignored). It is a literal prefix, never a regular expression:
//!
//! * With a `{spec}` placeholder (the default, [`DEFAULT_MARKER`]), the text where the
//!   placeholder stands is the spec path, up to whatever the marker has after the placeholder:
//!   `-- Generated from {spec}. Do not edit.` matches `-- Generated from specs/a.yaml. Do not edit.`
//! * Without a placeholder, the first word after the marker is the spec path:
//!   `-- Generated from` matches `-- Generated from specs/a.yaml (generator 3)`.
//! * An empty marker turns detection off.
//!
//! # The header
//!
//! The header is the first [`DEFAULT_HEADER_LINES`] lines of the file, or the number the project
//! sets with `generated_header_lines` (at most [`MAX_HEADER_LINES`]). A `.sqlx` file often opens
//! with a long `config { ... }` block, so a leading block is skipped and its lines do not count:
//! the marker may follow the block. The block ends at its matching brace; braces inside strings
//! (double or single quotes, backticks) and comments (`//`, `/* */`) are ignored. Only a block that
//! comes before any other code is skipped, and only when it closes within [`MAX_CONFIG_LINES`]
//! lines and [`MAX_CONFIG_BYTES`] bytes; a longer or unclosed block is read as ordinary lines.
//! Nothing after the header is searched, so the scan of a file stays bounded.
//!
//! A marker is limited to [`MAX_MARKER_BYTES`] bytes and a header line to [`MAX_LINE_BYTES`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::types::{Model, PipelineDiagnostic};

/// The marker used when `generated_marker` is not set.
pub const DEFAULT_MARKER: &str = "-- Generated from {spec}. Do not edit.";

/// How many lines at the top of a file (not counting a leading `config` block) are searched for
/// the marker when `generated_header_lines` is not set.
pub const DEFAULT_HEADER_LINES: usize = 40;

/// The former name of [`DEFAULT_HEADER_LINES`].
#[deprecated(note = "use DEFAULT_HEADER_LINES; a project can set generated_header_lines")]
pub const HEADER_LINES: usize = DEFAULT_HEADER_LINES;

/// The most header lines a project can ask for with `generated_header_lines`.
pub const MAX_HEADER_LINES: usize = 1000;

/// The longest leading `config` block, in lines, that is skipped before the header is counted.
pub const MAX_CONFIG_LINES: usize = 2000;

/// The longest leading `config` block, in bytes, that is skipped before the header is counted.
pub const MAX_CONFIG_BYTES: usize = 128 * 1024;

/// The longest marker accepted; a longer one is ignored (detection is off).
pub const MAX_MARKER_BYTES: usize = 256;

/// The longest header line looked at; a longer line never matches.
pub const MAX_LINE_BYTES: usize = 1024;

/// Why a generated file is not a live, configured action, or what is odd about its spec. Typed so
/// callers can branch on it; serialized in `snake_case`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeneratedReason {
    /// A `.sqlx` file with no `config { ... }` block: its name comes from the file name and it has
    /// no type, schema or tags of its own.
    NoConfigBlock,
    /// The action the file defines has `disabled: true`.
    DisabledAction,
    /// Another file defines the same table and the loader kept that one.
    NameCollision,
    /// The marker names a spec path outside the project (absolute, or climbing out with `..`).
    SpecOutsideProject,
    /// The marker is there but names no spec path.
    SpecNotNamed,
    /// The file could not be parsed, so it defines no action.
    UnreadableFile,
    /// The project keeps its actions under `definitions/` and the file is not in it.
    OutsideDefinitions,
    /// The file belongs to a nested Dataform project (a folder with its own config file).
    InNestedProject,
    /// The file defines no action for another reason (for example a compiled graph replaced it).
    DefinesNoAction,
}

/// One generated file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedFile {
    /// The project-relative file, forward slashes.
    pub file: String,
    /// The spec path the marker names, relative to the project root, forward slashes. `None` when
    /// the marker names none or names one outside the project (see [`Self::reasons`]).
    pub spec: Option<String>,
    /// The key of the action the file defines (`schema.name`), `None` when it defines none.
    pub action: Option<String>,
    /// Why the file is not a live, configured action, sorted. A file with an `action` and no
    /// reasons is an ordinary action.
    pub reasons: Vec<GeneratedReason>,
    /// For [`GeneratedReason::NameCollision`], the file whose definition was kept instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflicts_with: Option<String>,
}

impl GeneratedFile {
    /// Whether the file resolved to an action.
    pub fn matched(&self) -> bool {
        self.action.is_some()
    }
}

/// A parsed marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    prefix: String,
    /// `Some(text after the placeholder)` when the marker has a `{spec}` placeholder.
    suffix: Option<String>,
    /// How many header lines are searched.
    header_lines: usize,
}

impl Marker {
    /// `text` as a marker: `None` for an empty or oversized one.
    pub fn parse(text: &str) -> Option<Marker> {
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_MARKER_BYTES {
            return None;
        }
        let lower = text.to_ascii_lowercase();
        match lower.split_once("{spec}") {
            Some((prefix, suffix)) => Some(Marker {
                prefix: prefix.trim_start().to_string(),
                suffix: Some(suffix.trim_end().to_string()),
                header_lines: DEFAULT_HEADER_LINES,
            }),
            None => Some(Marker {
                prefix: lower,
                suffix: None,
                header_lines: DEFAULT_HEADER_LINES,
            }),
        }
    }

    /// The marker of `configured`, or the default when none is configured. `None` turns
    /// detection off.
    pub fn resolve(configured: Option<&str>) -> Option<Marker> {
        Marker::parse(configured.unwrap_or(DEFAULT_MARKER))
    }

    /// This marker searching `lines` header lines (`generated_header_lines`); `None` keeps
    /// [`DEFAULT_HEADER_LINES`]. The number is clamped to `1..=`[`MAX_HEADER_LINES`].
    pub fn with_header_lines(mut self, lines: Option<usize>) -> Marker {
        if let Some(lines) = lines {
            self.header_lines = lines.clamp(1, MAX_HEADER_LINES);
        }
        self
    }

    /// The raw spec text of the first header line that carries the marker: `None` when no line
    /// does, `Some("")` when one does and names no spec.
    fn find(&self, text: &str) -> Option<String> {
        let mut offset = 0;
        let mut counted = 0;
        let mut config_allowed = true;
        while offset < text.len() && counted < self.header_lines {
            let end = text[offset..]
                .find('\n')
                .map_or(text.len(), |i| offset + i + 1);
            let line = text[offset..end].trim();
            if config_allowed && starts_config_block(line) {
                config_allowed = false;
                if let Some(after) = config_block_end(text, offset) {
                    offset = after;
                    continue;
                }
            }
            offset = end;
            counted += 1;
            if !line.is_empty() && !is_comment(line) {
                config_allowed = false;
            }
            if line.len() > MAX_LINE_BYTES {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            let Some(rest) = lower.strip_prefix(self.prefix.as_str()) else {
                continue;
            };
            // `lower` and `line` have the same byte offsets: only ASCII is folded.
            let rest_original = &line[line.len() - rest.len()..];
            match &self.suffix {
                Some(suffix) if !suffix.is_empty() => {
                    let Some(end) = rest.find(suffix.as_str()) else {
                        continue;
                    };
                    return Some(rest_original[..end].trim().to_string());
                }
                Some(_) => return Some(rest_original.trim().to_string()),
                None => {
                    let word = rest_original.split_whitespace().next().unwrap_or("");
                    return Some(word.to_string());
                }
            }
        }
        None
    }
}

fn is_comment(line: &str) -> bool {
    ["--", "//", "/*", "*", "#"]
        .iter()
        .any(|start| line.starts_with(start))
}

/// Whether the trimmed `line` opens a `config { ... }` block.
fn starts_config_block(line: &str) -> bool {
    line.strip_prefix("config")
        .is_some_and(|rest| rest.trim_start().starts_with('{'))
}

/// Where the line after the `config { ... }` block that starts on the line at `start` begins:
/// `None` when the block does not close within [`MAX_CONFIG_LINES`] lines and
/// [`MAX_CONFIG_BYTES`] bytes. Braces in strings and comments do not count.
fn config_block_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let limit = bytes.len().min(start + MAX_CONFIG_BYTES);
    let mut i = start + text[start..].find('{')?;
    let mut depth = 0usize;
    let mut lines = 1usize;
    while i < limit {
        match bytes[i] {
            b'\n' => {
                lines += 1;
                if lines > MAX_CONFIG_LINES {
                    return None;
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(text[i..].find('\n').map_or(text.len(), |n| i + n + 1));
                }
            }
            quote @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < limit && bytes[i] != quote {
                    match bytes[i] {
                        b'\\' => i += 1,
                        b'\n' => lines += 1,
                        _ => {}
                    }
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < limit && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < limit && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    if bytes[i] == b'\n' {
                        lines += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The spec path `raw` as a project-relative path with forward slashes and no `.` or `..`
/// segments: `Err(true)` when it points outside the project, `Err(false)` when it names nothing.
pub fn normalize_spec(raw: &str) -> Result<String, bool> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '<' | '>'))
        .trim_end_matches(['.', ',', ';']);
    if trimmed.is_empty() {
        return Err(false);
    }
    if trimmed.chars().any(char::is_control) {
        return Err(true);
    }
    let text = trimmed.replace('\\', "/");
    if text.starts_with('/') || text.starts_with('~') {
        return Err(true);
    }
    let mut parts: Vec<&str> = Vec::new();
    for (index, part) in text.split('/').enumerate() {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(true);
                }
            }
            part => {
                // `C:` or `https:` as the first segment is a drive or a URL, not a project path
                if index == 0 && part.contains(':') {
                    return Err(true);
                }
                parts.push(part);
            }
        }
    }
    if parts.is_empty() {
        return Err(false);
    }
    Ok(parts.join("/"))
}

/// What the loader knows about the project, for [`detect`].
pub(crate) struct Detection<'a> {
    pub files: &'a BTreeMap<String, String>,
    pub models: &'a BTreeMap<String, Model>,
    pub source_paths: &'a BTreeMap<String, String>,
    pub diagnostics: &'a [PipelineDiagnostic],
    /// `(file, table key)` of each definition a later file replaced.
    pub replaced: &'a [(String, String)],
    /// The file's reason for being left out of the project, when it is.
    pub skipped: &'a dyn Fn(&str) -> Option<GeneratedReason>,
}

fn has_config_block(text: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start()
            .strip_prefix("config")
            .is_some_and(|rest| rest.trim_start().starts_with('{'))
    })
}

/// Every generated file of the project, ordered by file.
pub(crate) fn detect(marker: Option<&Marker>, ctx: &Detection<'_>) -> Vec<GeneratedFile> {
    let Some(marker) = marker else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (path, text) in ctx.files {
        let is_sqlx = path.len() >= 5
            && path.is_char_boundary(path.len() - 5)
            && path[path.len() - 5..].eq_ignore_ascii_case(".sqlx");
        let is_sql = !is_sqlx
            && path.len() >= 4
            && path.is_char_boundary(path.len() - 4)
            && path[path.len() - 4..].eq_ignore_ascii_case(".sql");
        if !(is_sqlx || is_sql) || path.contains("node_modules/") {
            continue;
        }
        let Some(raw_spec) = marker.find(text) else {
            continue;
        };
        let mut reasons = Vec::new();
        let spec = match normalize_spec(&raw_spec) {
            Ok(spec) => Some(spec),
            Err(true) => {
                reasons.push(GeneratedReason::SpecOutsideProject);
                None
            }
            Err(false) => {
                reasons.push(GeneratedReason::SpecNotNamed);
                None
            }
        };
        let model = ctx
            .models
            .iter()
            .find(|(_, m)| m.path.as_deref() == Some(path.as_str()));
        let declared = ctx
            .source_paths
            .iter()
            .find(|(_, p)| p.as_str() == path.as_str())
            .map(|(key, _)| key.clone());
        let mut conflicts_with = None;
        let action = match (model, declared) {
            (Some((key, model)), _) => {
                if model.disabled {
                    reasons.push(GeneratedReason::DisabledAction);
                }
                Some(key.clone())
            }
            (None, Some(key)) => Some(key),
            (None, None) => {
                if let Some((_, key)) = ctx.replaced.iter().find(|(file, _)| file == path) {
                    reasons.push(GeneratedReason::NameCollision);
                    conflicts_with = ctx.models.get(key).and_then(|m| m.path.clone());
                } else if let Some(reason) = (ctx.skipped)(path) {
                    reasons.push(reason);
                } else if ctx
                    .diagnostics
                    .iter()
                    .any(|d| d.model == *path && d.code == "sqlx_parse_error")
                {
                    reasons.push(GeneratedReason::UnreadableFile);
                } else {
                    reasons.push(GeneratedReason::DefinesNoAction);
                }
                None
            }
        };
        if is_sqlx && !has_config_block(text) {
            reasons.push(GeneratedReason::NoConfigBlock);
        }
        reasons.sort();
        reasons.dedup();
        found.push(GeneratedFile {
            file: path.clone(),
            spec,
            action,
            reasons,
            conflicts_with,
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_marker_names_the_spec() {
        let marker = Marker::resolve(None).unwrap();
        assert_eq!(
            marker
                .find("-- generated FROM specs/orders.yaml. Do not edit.\nSELECT 1")
                .as_deref(),
            Some("specs/orders.yaml")
        );
        assert_eq!(
            marker.find("SELECT 1\n-- Generated from x. Do not edit."),
            Some("x".into())
        );
        assert_eq!(marker.find("-- Generated from x"), None);
        assert_eq!(marker.find("-- hand written"), None);
    }

    #[test]
    fn marker_without_placeholder_takes_the_first_word() {
        let marker = Marker::parse("-- Generated from").unwrap();
        assert_eq!(
            marker
                .find("-- Generated from specs/a.yaml (generator 3)")
                .as_deref(),
            Some("specs/a.yaml")
        );
        assert_eq!(marker.find("-- Generated from").as_deref(), Some(""));
    }

    #[test]
    fn only_the_header_is_searched() {
        let marker = Marker::resolve(None).unwrap();
        let mut text = "SELECT 1\n".repeat(DEFAULT_HEADER_LINES);
        text.push_str("-- Generated from a.yaml. Do not edit.\n");
        assert_eq!(marker.find(&text), None);
        let wider = marker
            .clone()
            .with_header_lines(Some(DEFAULT_HEADER_LINES + 1));
        assert_eq!(wider.find(&text).as_deref(), Some("a.yaml"));
    }

    fn after_config(lines: usize, tail: &str) -> String {
        let mut text = String::from("config {\n  type: \"table\",\n");
        for n in 0..lines {
            text.push_str(&format!("  // line {n}\n"));
        }
        text.push_str("  description: \"has } and { in it\",\n}\n");
        text.push_str(tail);
        text
    }

    #[test]
    fn a_marker_after_a_long_config_block_is_found() {
        let marker = Marker::resolve(None).unwrap();
        let text = after_config(
            60,
            "-- Generated from specs/a.yaml. Do not edit.\nselect 1\n",
        );
        assert_eq!(marker.find(&text).as_deref(), Some("specs/a.yaml"));
        // the same text without the skipped block lines would be past the default header
        assert!(text.lines().count() > DEFAULT_HEADER_LINES);
    }

    #[test]
    fn config_block_braces_in_strings_and_comments_do_not_end_it() {
        let marker = Marker::resolve(None).unwrap();
        let text = "config {\n  description: 'a } b',\n  /* } */\n  other: `}`, // }\n  tags: [\"x\"]\n}\n-- Generated from a.yaml. Do not edit.\n";
        assert_eq!(marker.find(text).as_deref(), Some("a.yaml"));
    }

    #[test]
    fn a_marker_before_the_config_block_is_found_too() {
        let marker = Marker::resolve(None).unwrap();
        let mut text = String::from("-- Generated from a.yaml. Do not edit.\n");
        text.push_str(&after_config(100, "select 1\n"));
        assert_eq!(marker.find(&text).as_deref(), Some("a.yaml"));
    }

    #[test]
    fn the_header_after_a_config_block_is_still_bounded() {
        let marker = Marker::resolve(None).unwrap();
        let mut tail = "select 1\n".repeat(DEFAULT_HEADER_LINES);
        tail.push_str("-- Generated from a.yaml. Do not edit.\n");
        let text = after_config(60, &tail);
        assert_eq!(marker.find(&text), None);
        let wider = marker.with_header_lines(Some(DEFAULT_HEADER_LINES + 5));
        assert_eq!(wider.find(&text).as_deref(), Some("a.yaml"));
    }

    #[test]
    fn only_a_leading_config_block_is_skipped() {
        let marker = Marker::resolve(None).unwrap();
        let mut text = String::from("select 1\nconfig {\n");
        text.push_str(&"  a: 1,\n".repeat(DEFAULT_HEADER_LINES));
        text.push_str("}\n-- Generated from a.yaml. Do not edit.\n");
        assert_eq!(marker.find(&text), None);
    }

    #[test]
    fn an_unclosed_or_oversized_config_block_is_read_as_lines() {
        let marker = Marker::resolve(None).unwrap();
        let unclosed = "config {\n  a: 1,\n-- Generated from a.yaml. Do not edit.\n";
        assert_eq!(marker.find(unclosed).as_deref(), Some("a.yaml"));
        let huge = after_config(MAX_CONFIG_LINES, "-- Generated from a.yaml. Do not edit.\n");
        assert_eq!(marker.find(&huge), None);
    }

    #[test]
    fn configured_header_lines_are_clamped() {
        let marker = Marker::resolve(None).unwrap();
        assert_eq!(marker.clone().with_header_lines(Some(0)).header_lines, 1);
        assert_eq!(
            marker
                .clone()
                .with_header_lines(Some(usize::MAX))
                .header_lines,
            MAX_HEADER_LINES
        );
        assert_eq!(
            marker.with_header_lines(None).header_lines,
            DEFAULT_HEADER_LINES
        );
    }

    #[test]
    fn empty_and_oversized_markers_turn_detection_off() {
        assert!(Marker::parse("  ").is_none());
        assert!(Marker::parse(&"x".repeat(MAX_MARKER_BYTES + 1)).is_none());
    }

    #[test]
    fn spec_paths_are_normalized_inside_the_project() {
        assert_eq!(normalize_spec("./specs//a.yaml"), Ok("specs/a.yaml".into()));
        assert_eq!(
            normalize_spec("specs\\b\\..\\a.yaml."),
            Ok("specs/a.yaml".into())
        );
        assert_eq!(normalize_spec("`specs/a.yaml`"), Ok("specs/a.yaml".into()));
        assert_eq!(normalize_spec("../a.yaml"), Err(true));
        assert_eq!(normalize_spec("specs/../../a.yaml"), Err(true));
        assert_eq!(normalize_spec("/etc/a.yaml"), Err(true));
        assert_eq!(normalize_spec("C:/specs/a.yaml"), Err(true));
        assert_eq!(normalize_spec("https://example.test/a.yaml"), Err(true));
        assert_eq!(normalize_spec("~/a.yaml"), Err(true));
        assert_eq!(normalize_spec(""), Err(false));
        assert_eq!(normalize_spec("."), Err(false));
    }

    #[test]
    fn reasons_serialize_in_snake_case() {
        assert_eq!(
            serde_json::to_string(&GeneratedReason::SpecOutsideProject).unwrap(),
            "\"spec_outside_project\""
        );
    }
}
