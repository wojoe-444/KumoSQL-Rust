//! The file-based-test-driver format the compliance files use.
//!
//! This follows `ParseNextTestCase` and `TestCaseOptions::ExtractAndRemoveOptionStrings` in
//! [google/file-based-test-driver](https://github.com/google/file-based-test-driver):
//!
//! * A line starting with `==` ends a test case. A line that is `--` followed only by whitespace
//!   separates the input part from the output parts.
//! * Empty lines and lines starting with `#` before a part's text are its leading comments; after it,
//!   its trailing comments. A comment between text lines is kept as text in the input part (it is a
//!   GoogleSQL comment there) and is an error in an output part. Empty lines between text lines are
//!   text.
//! * A leading `\` is removed from a text line (`\--`, `\==`, `\#`, `\\`).
//! * Options are `[...]` groups (brackets balanced) at the start of the input part, separated by
//!   whitespace. `[default key=value]` also sets the default for the rest of the file. Keywords are
//!   case-insensitive and trimmed; values are trimmed.

use std::fmt;

use serde::Serialize;

/// A structural error in a test file. The upstream driver rejects the whole file in these cases.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FormatError {
    /// 1-based line number.
    pub line: usize,
    pub message: String,
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for FormatError {}

/// One part of a block: the input, or one output.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RawPart {
    /// 1-based line of the part's first line (for an output, the line after its `--`).
    pub start_line: usize,
    /// The text without comments and with escapes removed; each line ends with `\n`.
    pub text: String,
    pub leading_comments: String,
    pub trailing_comments: String,
}

/// One `==`-separated block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawBlock {
    /// 0-based position of the block in its file.
    pub ordinal: usize,
    /// 1-based line where the block starts.
    pub start_line: usize,
    pub input: RawPart,
    pub outputs: Vec<RawPart>,
}

impl RawBlock {
    /// A block with no input text and no outputs: only comments or blank lines.
    pub fn is_empty(&self) -> bool {
        self.input.text.is_empty() && self.outputs.is_empty()
    }
}

fn is_part_separator(line: &str) -> bool {
    line.starts_with("--") && line[2..].chars().all(char::is_whitespace)
}

/// Splits a test file into blocks.
pub fn parse_blocks(text: &str) -> Result<Vec<RawBlock>, FormatError> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    let mut blocks = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let block_start = i;
        let mut parts: Vec<RawPart> = Vec::new();
        let mut part = RawPart {
            start_line: i + 1,
            ..RawPart::default()
        };
        let mut comment_end = String::new();
        while i < lines.len() {
            let line = lines[i];
            i += 1;
            if line.is_empty() || line.starts_with('#') {
                if part.text.is_empty() {
                    part.leading_comments.push_str(line);
                    part.leading_comments.push('\n');
                } else {
                    comment_end.push_str(line);
                    comment_end.push('\n');
                }
                continue;
            }
            if is_part_separator(line) {
                part.trailing_comments = std::mem::take(&mut comment_end);
                parts.push(std::mem::take(&mut part));
                part.start_line = i + 1;
                continue;
            }
            if line.starts_with("==") {
                break;
            }
            if !comment_end.is_empty() {
                let only_blank = comment_end.bytes().all(|b| b == b'\n');
                if only_blank || parts.is_empty() {
                    part.text.push_str(&comment_end);
                    comment_end.clear();
                } else {
                    return Err(FormatError {
                        line: i,
                        message: format!(
                            "comment {:?} inside an output part",
                            comment_end.trim_end()
                        ),
                    });
                }
            }
            let line = line.strip_prefix('\\').unwrap_or(line);
            part.text.push_str(line);
            part.text.push('\n');
        }
        part.trailing_comments = comment_end;
        parts.push(part);
        let mut parts = parts.into_iter();
        let input = parts.next().expect("at least one part");
        blocks.push(RawBlock {
            ordinal: blocks.len(),
            start_line: block_start + 1,
            input,
            outputs: parts.collect(),
        });
    }
    Ok(blocks)
}

/// One `[...]` option.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RawOption {
    /// `[default key=value]`: also sets the default for the rest of the file.
    pub is_default: bool,
    /// Lower-cased and trimmed, as the driver matches it.
    pub key: String,
    /// The keyword as written (to report unusual spellings such as `required_Features`).
    pub key_as_written: String,
    /// Trimmed value; `None` for a flag such as `[prepare_database]`.
    pub value: Option<String>,
}

/// Removes the leading options from an input part; returns them and the remaining text (the SQL).
pub fn extract_options(input: &str) -> Result<(Vec<RawOption>, String), String> {
    let mut rest = input.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let mut options = Vec::new();
    while rest.starts_with('[') {
        let mut depth = 0i32;
        let mut end = None;
        for (index, byte) in rest.bytes().enumerate() {
            match byte {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                end = Some(index);
                break;
            }
        }
        let end = end.ok_or_else(|| format!("unclosed option {:?}", first_line(rest)))?;
        options.push(parse_option(&rest[1..end]));
        rest = rest[end + 1..].trim_start_matches(|c: char| c.is_ascii_whitespace());
    }
    Ok((options, rest.to_string()))
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

fn parse_option(text: &str) -> RawOption {
    let (is_default, text) = match text.get(..8) {
        Some(prefix) if prefix.eq_ignore_ascii_case("default ") => (true, &text[8..]),
        _ => (false, text),
    };
    let (key, value) = match text.split_once('=') {
        Some((key, value)) => (
            key,
            Some(
                value
                    .trim_matches(|c: char| c.is_ascii_whitespace())
                    .to_string(),
            ),
        ),
        None => (text, None),
    };
    let key_as_written = key
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .to_string();
    RawOption {
        is_default,
        key: key_as_written.to_ascii_lowercase(),
        key_as_written,
        value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_parts_comments_and_escapes() {
        let text = "# header\n[name=a]\nSELECT 1\n# kept in the input\n\\-- not a separator\n--\nARRAY<STRUCT<INT64>>[{1}]\n# trailing\n==\n\n[name=b]\nSELECT 2\n--\nERROR: x\n";
        let blocks = parse_blocks(text).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].input.leading_comments, "# header\n");
        assert_eq!(
            blocks[0].input.text,
            "[name=a]\nSELECT 1\n# kept in the input\n-- not a separator\n"
        );
        assert_eq!(blocks[0].outputs.len(), 1);
        assert_eq!(blocks[0].outputs[0].text, "ARRAY<STRUCT<INT64>>[{1}]\n");
        assert_eq!(blocks[0].outputs[0].trailing_comments, "# trailing\n");
        assert_eq!(blocks[1].start_line, 10);
        assert_eq!(blocks[1].outputs[0].text, "ERROR: x\n");
    }

    #[test]
    fn comment_inside_an_output_is_an_error() {
        let err = parse_blocks("SELECT 1\n--\nARRAY<STRUCT<INT64>>[\n# no\n{1}]\n").unwrap_err();
        assert_eq!(err.line, 5);
    }

    #[test]
    fn separator_allows_trailing_whitespace_only() {
        let blocks = parse_blocks("SELECT 1\n--  \nx\n==\nSELECT 2\n--x\n").unwrap();
        assert_eq!(blocks[0].outputs.len(), 1);
        assert_eq!(blocks[1].outputs.len(), 0);
        assert_eq!(blocks[1].input.text, "SELECT 2\n--x\n");
    }

    #[test]
    fn options_are_balanced_case_insensitive_and_trimmed() {
        let (options, sql) =
            extract_options("[ name = a ]\n[required_Features=X,\n  Y][default k=[1]][prepare_database]\nSELECT 1\n")
                .unwrap();
        assert_eq!(options.len(), 4);
        assert_eq!(options[0].key, "name");
        assert_eq!(options[0].value.as_deref(), Some("a"));
        assert_eq!(options[1].key, "required_features");
        assert_eq!(options[1].key_as_written, "required_Features");
        assert_eq!(options[1].value.as_deref(), Some("X,\n  Y"));
        assert!(options[2].is_default);
        assert_eq!(options[2].value.as_deref(), Some("[1]"));
        assert_eq!(options[3].value, None);
        assert_eq!(sql, "SELECT 1\n");
        assert!(extract_options("[name=a\nSELECT").is_err());
    }
}
