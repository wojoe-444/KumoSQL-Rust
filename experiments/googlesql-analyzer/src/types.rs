//! Type text normalization shared by both sides.

use kumosql_types::GType;

/// GoogleSQL debug type text (`DOUBLE`, `STRUCT<a INT64>`) to KumoSQL's canonical spelling
/// (`FLOAT64`, ...). Text KumoSQL cannot read is kept, with `DOUBLE` renamed.
pub fn normalize_type(text: &str) -> String {
    let renamed = rename_word(text.trim(), "DOUBLE", "FLOAT64");
    match GType::parse(&renamed) {
        Some(t) => t.to_string(),
        None => renamed,
    }
}

fn rename_word(text: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(from) {
        let before = rest[..pos].chars().last();
        let after = rest[pos + from.len()..].chars().next();
        let boundary = |c: Option<char>| c.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        out.push_str(&rest[..pos]);
        out.push_str(if boundary(before) && boundary(after) {
            to
        } else {
            from
        });
        rest = &rest[pos + from.len()..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_double_only_as_a_word() {
        assert_eq!(normalize_type("DOUBLE"), "FLOAT64");
        assert_eq!(
            normalize_type("ARRAY<STRUCT<x DOUBLE, y STRING>>"),
            "ARRAY<STRUCT<x FLOAT64, y STRING>>"
        );
        assert_eq!(
            rename_word("DOUBLEX DOUBLE", "DOUBLE", "FLOAT64"),
            "DOUBLEX FLOAT64"
        );
    }
}
