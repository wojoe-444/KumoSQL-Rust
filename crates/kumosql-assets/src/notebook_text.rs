//! A Jupyter notebook as a compact timeline of cells, outputs and errors.
//!
//! A notebook of 50,000 tokens does not fit in an agent's context, and most of it is output: images
//! as base64, HTML tables, progress bars, long tracebacks. The timeline keeps what a reader needs to
//! follow the work:
//!
//! * a header: cell counts, the kernel, which cells ran and whether they ran in order, and every
//!   error (cell, exception and message), so an error is never hidden by the size cap;
//! * one entry per cell, numbered from 1 as it appears in the notebook: its type, execution count,
//!   source and outputs;
//! * per-cell limits: source and each output are cut to a few lines, a long line to a few hundred
//!   characters, and every cut says what was left out (`... 37 more lines cut (1,204 characters)`);
//!   images and HTML are named with their size and never inlined; a traceback keeps its last
//!   lines, where the error is raised;
//! * a hard cap on the whole text ([`DEFAULT_MAX_CHARS`] characters by default): cells past it are
//!   not shown, and the last line says which cells were left out and how to see them
//!   (`--cells 41-120`).
//!
//! READ-ONLY: it only reads the notebook. It reads nbformat 4 (`.ipynb`) files. Lengths and caps
//! count characters.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bi_workbook::thousands;

pub const DEFAULT_MAX_CHARS: usize = 12_000;
pub const DEFAULT_SOURCE_LINES: usize = 20;
pub const DEFAULT_OUTPUT_LINES: usize = 12;
pub const DEFAULT_MARKDOWN_LINES: usize = 6;
pub const LINE_CHARS: usize = 300;

/// The file is not a notebook this module can read; the message says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NotebookError(pub String);

/// A parsed notebook: its JSON and the file name it was read from.
#[derive(Debug, Clone, PartialEq)]
pub struct Notebook {
    pub name: String,
    pub json: serde_json::Map<String, Value>,
}

fn ansi() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new("\x1b\\[[0-9;?]*[ -/]*[@-~]").expect("valid pattern"))
}

/// Read and parse an `.ipynb` file.
pub fn read_notebook(path: impl AsRef<Path>) -> Result<Notebook, NotebookError> {
    let path = path.as_ref();
    let text = kumosql_core::fs_paths::read_to_string(path).map_err(|e| {
        NotebookError(format!(
            "cannot read {}: {e}",
            kumosql_core::fs_paths::display_path(path)
        ))
    })?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "notebook.ipynb".into());
    parse_notebook(&text, &name)
}

/// Parse a notebook's text; `name` is used in messages and the timeline.
pub fn parse_notebook(text: &str, name: &str) -> Result<Notebook, NotebookError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let value: Value = serde_json::from_str(text)
        .map_err(|e| NotebookError(format!("{name} is not JSON: {e}")))?;
    let Value::Object(map) = value else {
        return Err(NotebookError(format!(
            "{name} is JSON but not a Jupyter notebook (no list of cells)"
        )));
    };
    if !matches!(map.get("cells"), Some(Value::Array(_))) {
        if map.contains_key("worksheets") {
            return Err(NotebookError(format!(
                "{name} is an nbformat 3 notebook; open and save it in Jupyter to upgrade it to nbformat 4"
            )));
        }
        return Err(NotebookError(format!(
            "{name} is JSON but not a Jupyter notebook (no list of cells)"
        )));
    }
    Ok(Notebook {
        name: name.to_string(),
        json: map,
    })
}

fn str_of(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

/// A notebook string: a list of parts joined, or one string.
fn text_of(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::Array(parts)) => parts.iter().map(str_of).collect(),
        Some(other) => str_of(other),
    }
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

fn clip_line(line: &str) -> String {
    let n = chars(line);
    if n <= LINE_CHARS {
        return line.to_string();
    }
    let head: String = line.chars().take(LINE_CHARS).collect();
    format!("{head} ... (+{} characters)", thousands(n - LINE_CHARS))
}

fn lines_of(text: &str) -> Vec<String> {
    let text = ansi().replace_all(text, "").replace("\r\n", "\n");
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|line| match line.rfind('\r') {
            // a progress bar redraws its line: keep what was shown last
            Some(at) => line[at + 1..].to_string(),
            None => line.to_string(),
        })
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

/// What a per-cell limit left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    pub lines: usize,
    pub characters: usize,
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

fn cut_of(rest: &[String], at: Option<&str>) -> Cut {
    Cut {
        lines: rest.len(),
        characters: rest.iter().map(|x| chars(x) + 1).sum(),
        at: at.map(str::to_string),
    }
}

/// The first `limit` lines, and what was cut.
fn head(lines: &[String], limit: usize) -> (Vec<String>, Option<Cut>) {
    if lines.len() <= limit {
        return (lines.iter().map(|l| clip_line(l)).collect(), None);
    }
    (
        lines[..limit].iter().map(|l| clip_line(l)).collect(),
        Some(cut_of(&lines[limit..], None)),
    )
}

/// The first and last lines (a stream's start and its end), with a note in the middle.
fn head_tail(lines: &[String], limit: usize) -> (Vec<String>, Option<Cut>) {
    if lines.len() <= limit {
        return (lines.iter().map(|l| clip_line(l)).collect(), None);
    }
    let first = (limit / 3).max(1);
    let last = limit.saturating_sub(first);
    let cut = cut_of(&lines[first..lines.len() - last], Some("middle"));
    let mut kept: Vec<String> = lines[..first].iter().map(|l| clip_line(l)).collect();
    kept.push(cut_note(&cut, "output"));
    kept.extend(lines[lines.len() - last..].iter().map(|l| clip_line(l)));
    (kept, Some(cut))
}

fn tail(lines: &[String], limit: usize) -> (Vec<String>, Option<Cut>) {
    if lines.len() <= limit {
        return (lines.iter().map(|l| clip_line(l)).collect(), None);
    }
    let start = lines.len() - limit;
    (
        lines[start..].iter().map(|l| clip_line(l)).collect(),
        Some(cut_of(&lines[..start], Some("start"))),
    )
}

fn size_of(value: &Value) -> usize {
    text_of(Some(value)).len()
}

fn kb(size: usize) -> String {
    if size < 1024 * 1024 {
        format!("{:.1} KB", size as f64 / 1024.0)
    } else {
        format!("{:.1} MB", size as f64 / 1024.0 / 1024.0)
    }
}

/// One output of a code cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Output {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evalue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceback: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_shown: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<Cut>,
}

impl Output {
    fn new(kind: &str) -> Self {
        Output {
            kind: kind.to_string(),
            name: None,
            ename: None,
            evalue: None,
            traceback: None,
            text: None,
            not_shown: None,
            cut: None,
        }
    }
}

fn output_of(output: &serde_json::Map<String, Value>, output_lines: usize) -> Output {
    let kind = output
        .get("output_type")
        .map(str_of)
        .unwrap_or_else(|| "?".into());
    match kind.as_str() {
        "stream" => {
            let (lines, cut) = head_tail(&lines_of(&text_of(output.get("text"))), output_lines);
            let mut item = Output::new("stream");
            item.name = Some(
                output
                    .get("name")
                    .map(str_of)
                    .unwrap_or_else(|| "stdout".into()),
            );
            item.text = Some(lines);
            item.cut = cut;
            item
        }
        "error" => {
            let joined: Vec<String> = match output.get("traceback") {
                Some(Value::Array(lines)) => lines.iter().map(|l| text_of(Some(l))).collect(),
                _ => Vec::new(),
            };
            let (lines, cut) = tail(&lines_of(&joined.join("\n")), output_lines);
            let mut item = Output::new("error");
            item.ename = Some(
                output
                    .get("ename")
                    .map(str_of)
                    .unwrap_or_else(|| "?".into()),
            );
            item.evalue = Some(clip_line(
                &ansi().replace_all(&text_of(output.get("evalue")), ""),
            ));
            item.traceback = Some(lines);
            item.cut = cut;
            item
        }
        "execute_result" | "display_data" => {
            let empty = serde_json::Map::new();
            let data = output
                .get("data")
                .and_then(Value::as_object)
                .unwrap_or(&empty);
            let mut item = Output::new(&kind);
            if let Some(plain) = data.get("text/plain") {
                let (lines, cut) = head(&lines_of(&text_of(Some(plain))), output_lines);
                item.text = Some(lines);
                item.cut = cut;
            }
            let mut mimes: Vec<&String> = data.keys().collect();
            mimes.sort();
            let mut others = Vec::new();
            for mime in mimes {
                if mime == "text/plain" {
                    continue;
                }
                let mut size = size_of(&data[mime]);
                if mime.starts_with("image/") && mime != "image/svg+xml" {
                    size = size * 3 / 4; // base64
                }
                others.push(format!("{mime} {}", kb(size)));
            }
            if !others.is_empty() {
                item.not_shown = Some(others);
            }
            item
        }
        other => Output::new(other),
    }
}

/// One cell of the timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub cell: usize,
    #[serde(rename = "type")]
    pub kind: String,
    pub source: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_cut: Option<Cut>,
    /// For a code cell: its execution count (`null` when it never ran).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_count: Option<Option<i64>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<Output>,
}

/// An error a cell raised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellError {
    pub cell: usize,
    pub ename: String,
    pub evalue: String,
}

/// The notebook as a timeline (the JSON form); [`render_timeline`] applies the size cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timeline {
    pub file: String,
    pub nbformat: String,
    pub kernel: Option<String>,
    pub language: Option<String>,
    pub cells: usize,
    pub cell_types: BTreeMap<String, usize>,
    pub code_cells_run: usize,
    pub code_cells_not_run: usize,
    pub run_in_order: bool,
    pub run_order: Vec<usize>,
    pub ran_after_a_later_cell: Vec<usize>,
    pub errors: Vec<CellError>,
    /// The cells shown, when only some were asked for.
    pub selected: Option<Vec<usize>>,
    pub entries: Vec<Entry>,
}

/// Options of [`timeline`].
#[derive(Debug, Clone)]
pub struct TimelineOptions {
    pub source_lines: usize,
    pub output_lines: usize,
    pub markdown_lines: usize,
    /// Only these cells, numbered from 1: `3,7-12,40-`.
    pub cells: Option<String>,
    /// Only the cells that raised an error.
    pub errors_only: bool,
}

impl Default for TimelineOptions {
    fn default() -> Self {
        TimelineOptions {
            source_lines: DEFAULT_SOURCE_LINES,
            output_lines: DEFAULT_OUTPUT_LINES,
            markdown_lines: DEFAULT_MARKDOWN_LINES,
            cells: None,
            errors_only: false,
        }
    }
}

fn parse_cells(spec: Option<&str>, count: usize) -> Result<Option<Vec<usize>>, NotebookError> {
    let Some(spec) = spec.filter(|s| !s.trim().is_empty()) else {
        return Ok(None);
    };
    let bad = || {
        NotebookError(format!(
            "--cells {spec:?}: use numbers and ranges such as 3,7-12,40-"
        ))
    };
    let mut chosen = std::collections::BTreeSet::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (low, dash, high) = match part.split_once('-') {
            Some((low, high)) => (low, true, high),
            None => (part, false, ""),
        };
        let start: i64 = low.trim().parse().map_err(|_| bad())?;
        let end: i64 = if dash && !high.trim().is_empty() {
            high.trim().parse().map_err(|_| bad())?
        } else if dash {
            count as i64
        } else {
            start
        };
        let from = start.max(1);
        let to = end.min(count as i64);
        if from <= to {
            chosen.extend((from as usize)..=(to as usize));
        }
    }
    Ok(Some(chosen.into_iter().collect()))
}

/// The notebook as a timeline (the JSON form); [`render_timeline`] applies the size cap.
pub fn timeline(notebook: &Notebook, options: &TimelineOptions) -> Result<Timeline, NotebookError> {
    let json = &notebook.json;
    let raw_cells = json
        .get("cells")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let empty = serde_json::Map::new();
    let metadata = json
        .get("metadata")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let kernelspec = metadata.get("kernelspec").and_then(Value::as_object);
    let kernel = kernelspec
        .and_then(|k| k.get("name"))
        .map(str_of)
        .filter(|k| !k.is_empty());
    let language = metadata
        .get("language_info")
        .and_then(Value::as_object)
        .and_then(|l| l.get("name"))
        .map(str_of)
        .filter(|l| !l.is_empty())
        .or_else(|| {
            kernelspec
                .and_then(|k| k.get("language"))
                .map(str_of)
                .filter(|l| !l.is_empty())
        });
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    let mut executed: Vec<(i64, usize)> = Vec::new();
    for (index, cell) in raw_cells.iter().enumerate() {
        let number = index + 1;
        let cell = cell.as_object().unwrap_or(&empty);
        let kind = cell
            .get("cell_type")
            .map(str_of)
            .unwrap_or_else(|| "?".into());
        let source = lines_of(&text_of(cell.get("source")));
        let limit = if kind == "code" {
            options.source_lines
        } else {
            options.markdown_lines
        };
        let (shown, cut) = head(&source, limit);
        let mut entry = Entry {
            cell: number,
            kind: kind.clone(),
            source: shown,
            source_cut: cut,
            execution_count: None,
            outputs: Vec::new(),
        };
        if kind == "code" {
            let count = cell.get("execution_count").and_then(Value::as_i64);
            entry.execution_count = Some(count);
            if let Some(count) = count {
                executed.push((count, number));
            }
            if let Some(Value::Array(outputs)) = cell.get("outputs") {
                entry.outputs = outputs
                    .iter()
                    .filter_map(Value::as_object)
                    .map(|o| output_of(o, options.output_lines))
                    .collect();
            }
            for output in &entry.outputs {
                if output.kind == "error" {
                    errors.push(CellError {
                        cell: number,
                        ename: output.ename.clone().unwrap_or_default(),
                        evalue: output.evalue.clone().unwrap_or_default(),
                    });
                }
            }
        }
        entries.push(entry);
    }
    executed.sort();
    let order: Vec<usize> = executed.iter().map(|(_, n)| *n).collect();
    let mut sorted = order.clone();
    sorted.sort();
    let in_order = order == sorted;
    let late: Vec<usize> = order
        .iter()
        .enumerate()
        .filter(|(position, number)| order[..*position].iter().any(|other| other > number))
        .map(|(_, n)| *n)
        .collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for entry in &entries {
        *counts.entry(entry.kind.clone()).or_default() += 1;
    }
    let code = entries.iter().filter(|e| e.kind == "code").count();
    let chosen = parse_cells(options.cells.as_deref(), entries.len())?;
    let total = entries.len();
    let shown: Vec<Entry> = entries
        .into_iter()
        .filter(|e| chosen.as_ref().is_none_or(|c| c.contains(&e.cell)))
        .filter(|e| !options.errors_only || e.outputs.iter().any(|o| o.kind == "error"))
        .collect();
    let selected =
        (chosen.is_some() || options.errors_only).then(|| shown.iter().map(|e| e.cell).collect());
    let field = |key: &str| json.get(key).map(str_of).unwrap_or_else(|| "?".into());
    Ok(Timeline {
        file: notebook.name.clone(),
        nbformat: format!("{}.{}", field("nbformat"), field("nbformat_minor")),
        kernel,
        language,
        cells: total,
        cell_types: counts,
        code_cells_run: executed.len(),
        code_cells_not_run: code - executed.len(),
        run_in_order: in_order,
        run_order: order,
        ran_after_a_later_cell: late,
        errors,
        selected,
        entries: shown,
    })
}

fn cut_note(cut: &Cut, what: &str) -> String {
    let at = match cut.at.as_deref() {
        Some("middle") => " from the middle",
        Some("start") => " from the start",
        _ => "",
    };
    format!(
        "... {} more {what} lines cut{at} ({} characters)",
        thousands(cut.lines),
        thousands(cut.characters)
    )
}

fn plural(number: usize, noun: &str) -> String {
    if number == 1 {
        format!("{number} {noun}")
    } else {
        format!("{number} {noun}s")
    }
}

fn joined(numbers: &[usize]) -> String {
    numbers
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn entry_lines(entry: &Entry) -> Vec<String> {
    let head = if entry.kind == "code" {
        match entry.execution_count.flatten() {
            Some(count) => format!("[{}] code, run {count}", entry.cell),
            None => format!("[{}] code, not run", entry.cell),
        }
    } else {
        format!("[{}] {}", entry.cell, entry.kind)
    };
    let mut lines = vec![head];
    lines.extend(entry.source.iter().map(|l| format!("    {l}")));
    if let Some(cut) = &entry.source_cut {
        lines.push(format!("    {}", cut_note(cut, "source")));
    }
    for output in &entry.outputs {
        match output.kind.as_str() {
            "error" => {
                lines.push(format!(
                    "  ERROR {}: {}",
                    output.ename.as_deref().unwrap_or("?"),
                    output.evalue.as_deref().unwrap_or("")
                ));
                if let Some(cut) = &output.cut {
                    lines.push(format!("    | {}", cut_note(cut, "traceback")));
                }
                lines.extend(
                    output
                        .traceback
                        .iter()
                        .flatten()
                        .map(|l| format!("    | {l}")),
                );
            }
            "stream" => {
                lines.push(format!("  {}:", output.name.as_deref().unwrap_or("stdout")));
                lines.extend(output.text.iter().flatten().map(|l| format!("    > {l}")));
            }
            "execute_result" | "display_data" => {
                let label = if output.kind == "execute_result" {
                    "result"
                } else {
                    "display"
                };
                let text = output.text.clone().unwrap_or_default();
                let not_shown = output.not_shown.clone().unwrap_or_default();
                if text.is_empty() && !not_shown.is_empty() {
                    lines.push(format!("  {label}: {}, not shown", not_shown.join(", ")));
                } else {
                    let note = if !not_shown.is_empty() && !text.is_empty() {
                        format!(" (also {}, not shown)", not_shown.join(", "))
                    } else {
                        String::new()
                    };
                    lines.push(format!("  {label}{note}:"));
                    lines.extend(text.iter().map(|l| format!("    = {l}")));
                    if let Some(cut) = &output.cut {
                        lines.push(format!("    = {}", cut_note(cut, "output")));
                    }
                }
            }
            other => lines.push(format!("  output of type {other}")),
        }
    }
    lines
}

fn take_chars(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// The timeline as text, never longer than `max_chars` characters: the header always, then cells
/// until the cap.
pub fn render_timeline(data: &Timeline, max_chars: usize) -> String {
    let types = data
        .cell_types
        .iter()
        .map(|(t, n)| format!("{n} {t}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut header = vec![format!(
        "notebook {} (nbformat {}, kernel {}, language {}): {} cells ({})",
        data.file,
        data.nbformat,
        data.kernel.as_deref().unwrap_or("?"),
        data.language.as_deref().unwrap_or("?"),
        data.cells,
        if types.is_empty() {
            "no cells".to_string()
        } else {
            types
        }
    )];
    let mut run = format!(
        "code cells: {} run, {} not run",
        data.code_cells_run, data.code_cells_not_run
    );
    if !data.run_order.is_empty() {
        if data.run_in_order {
            run.push_str("; run top to bottom");
        } else {
            let late = &data.ran_after_a_later_cell;
            let order = &data.run_order;
            let shown = format!(
                "{}{}",
                joined(&order[..order.len().min(30)]),
                if order.len() > 30 { ", ..." } else { "" }
            );
            run.push_str(&format!(
                "; NOT run top to bottom: {} ran after a cell below {} ({}{}); run order: {shown}",
                plural(late.len(), "cell"),
                if late.len() == 1 { "it" } else { "them" },
                joined(&late[..late.len().min(15)]),
                if late.len() > 15 { ", ..." } else { "" }
            ));
        }
    }
    header.push(run);
    if data.errors.is_empty() {
        header.push("errors: none".into());
    } else {
        header.push(format!("errors ({}):", data.errors.len()));
        for error in data.errors.iter().take(20) {
            header.push(format!(
                "  cell {}: {}: {}",
                error.cell, error.ename, error.evalue
            ));
        }
        if data.errors.len() > 20 {
            header.push(format!(
                "  ... {} more errors (use --errors-only)",
                data.errors.len() - 20
            ));
        }
    }
    if data.selected.is_some() {
        header.push(format!(
            "showing {} of {} cells",
            data.entries.len(),
            data.cells
        ));
    }
    let head = header.join("\n");
    let head_len = chars(&head);
    if head_len + 1 > max_chars {
        // the cap is hard: even a header with many errors is cut to fit
        let marker =
            "\n... header cut at the character cap; use --errors-only or a larger --max-chars";
        let marker_len = chars(marker);
        if max_chars <= marker_len {
            return take_chars(&head, max_chars).to_string();
        }
        let kept = take_chars(&head, max_chars - marker_len);
        let kept = match kept.rfind('\n') {
            Some(at) => &kept[..at],
            None => kept,
        };
        return format!("{kept}{marker}");
    }
    let mut blocks: Vec<(usize, String)> = Vec::new();
    let mut used = head_len + 1;
    let note_for = |rest: &[usize]| {
        let span = if rest.len() > 1 {
            format!("{}-{}", rest[0], rest[rest.len() - 1])
        } else {
            rest[0].to_string()
        };
        format!(
            "... {} not shown ({span}): the {}-character cap was reached; use --cells {span}, --errors-only or a larger --max-chars",
            plural(rest.len(), "cell"),
            thousands(max_chars)
        )
    };
    for (position, entry) in data.entries.iter().enumerate() {
        let block = entry_lines(entry).join("\n");
        let block_len = chars(&block);
        if used + block_len + 2 > max_chars {
            let mut rest: Vec<usize> = data.entries[position..].iter().map(|e| e.cell).collect();
            // drop whole cells, never half of one
            while !blocks.is_empty() && used + chars(&note_for(&rest)) + 2 > max_chars {
                let (cell, dropped) = blocks.pop().expect("not empty");
                used -= chars(&dropped) + 1;
                rest.insert(0, cell);
            }
            let note = note_for(&rest);
            if used + chars(&note) + 2 > max_chars {
                return head;
            }
            let mut parts = vec![head, String::new()];
            parts.extend(blocks.into_iter().map(|(_, b)| b));
            parts.push(note);
            return parts.join("\n");
        }
        used += block_len + 1;
        blocks.push((entry.cell, block));
    }
    let mut parts = vec![head, String::new()];
    parts.extend(blocks.into_iter().map(|(_, b)| b));
    parts.join("\n").trim_end_matches('\n').to_string()
}
