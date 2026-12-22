//! Where a JSON or JSON lines input stops being JSON, without quoting it.

use serde::de::IgnoredAny;

/// ` (line L, column C)` of the first syntax error of `text`, read as one JSON value or, when its
/// first line is a whole value, as JSON lines. Empty when it has none.
pub(crate) fn json_place(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let error = |text: &str| serde_json::from_str::<IgnoredAny>(text).err();
    let Some(whole) = error(text) else {
        return String::new();
    };
    let mut lines = text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty());
    let of_lines = lines
        .next()
        .is_some_and(|(_, first)| error(first).is_none());
    if of_lines {
        return lines
            .find_map(|(n, line)| Some((n, error(line)?)))
            .map_or(String::new(), |(n, e)| at(n + 1, e.column()));
    }
    at(whole.line(), whole.column())
}

pub(crate) fn at(line: usize, column: usize) -> String {
    format!(" (line {line}, column {column})")
}

#[cfg(test)]
mod tests {
    use super::json_place;

    #[test]
    fn the_first_error_has_a_place() {
        assert_eq!(json_place("{\"a\": 1}"), "");
        assert_eq!(json_place("{\"a\": 1}\n\n{\"b\": 2}\n"), "");
        assert_eq!(json_place("[\n 1,\n ]"), " (line 3, column 2)");
        assert_eq!(json_place("{\"a\": 1}\n{\"b\": }\n"), " (line 2, column 7)");
    }
}
