//! DuckDB's type text (`DESCRIBE`'s `column_type`) as a column tree.
//!
//! `STRUCT(a INTEGER, b VARCHAR[])[]` is a repeated STRUCT with two children, the second repeated.
//! Fixed-size arrays (`INTEGER[3]`), lists of lists, maps and unions are left as one value of that
//! type, the same shapes the Python `kumosql` reads.

/// One column, or one field of a STRUCT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeNode {
    pub name: String,
    /// The type text, `STRUCT` for a struct (its fields are in `children`); a list's element type
    /// when `repeated`.
    pub type_name: String,
    /// A LIST of this type.
    pub repeated: bool,
    pub children: Option<Vec<TypeNode>>,
}

/// The column `name` of DuckDB type `type_text`.
pub fn node(name: &str, type_text: &str) -> TypeNode {
    let text = type_text.trim();
    match parse(text) {
        Some(ty) => from_ty(name, &ty),
        None => plain(name, text),
    }
}

fn plain(name: &str, text: &str) -> TypeNode {
    TypeNode {
        name: name.to_string(),
        type_name: text.to_string(),
        repeated: false,
        children: None,
    }
}

#[derive(Debug, Clone)]
struct Ty {
    /// The source text of the whole type.
    text: String,
    shape: Shape,
}

#[derive(Debug, Clone)]
enum Shape {
    Plain,
    Struct(Vec<(String, Ty)>),
    List(Box<Ty>),
    /// `T[3]`
    Fixed,
}

fn from_ty(name: &str, ty: &Ty) -> TypeNode {
    match &ty.shape {
        Shape::Struct(fields) => TypeNode {
            name: name.to_string(),
            type_name: "STRUCT".into(),
            repeated: false,
            children: Some(fields.iter().map(|(n, t)| from_ty(n, t)).collect()),
        },
        Shape::List(inner) => {
            let element = from_ty(name, inner);
            if element.repeated || matches!(inner.shape, Shape::Fixed) {
                plain(name, &ty.text)
            } else {
                TypeNode {
                    repeated: true,
                    ..element
                }
            }
        }
        Shape::Plain | Shape::Fixed => plain(name, &ty.text),
    }
}

// ------------------------------------------------------------------------------------ parsing

fn parse(text: &str) -> Option<Ty> {
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    let ty = parse_type(&chars, &mut at)?;
    skip_space(&chars, &mut at);
    (at == chars.len()).then_some(ty)
}

fn skip_space(chars: &[char], at: &mut usize) {
    while chars.get(*at).is_some_and(|c| c.is_whitespace()) {
        *at += 1;
    }
}

fn parse_type(chars: &[char], at: &mut usize) -> Option<Ty> {
    skip_space(chars, at);
    let start = *at;
    while let Some(c) = chars.get(*at) {
        if matches!(c, '(' | '[' | ',' | ')' | ']') {
            break;
        }
        *at += 1;
    }
    let base: String = chars[start..*at]
        .iter()
        .collect::<String>()
        .trim()
        .to_string();
    if base.is_empty() {
        return None;
    }
    let mut shape = Shape::Plain;
    let mut text = base.clone();
    if chars.get(*at) == Some(&'(') {
        let open = *at;
        let close = matching(chars, open)?;
        let inner: String = chars[open + 1..close].iter().collect();
        *at = close + 1;
        text = format!("{base}({inner})");
        if base.eq_ignore_ascii_case("STRUCT") {
            let mut fields = Vec::new();
            for part in split_top(&inner) {
                let (name, rest) = field_name(part.trim())?;
                fields.push((name, parse(rest.trim())?));
            }
            shape = Shape::Struct(fields);
        }
    }
    let mut ty = Ty { text, shape };
    while chars.get(*at) == Some(&'[') {
        let close = (*at..chars.len()).find(|i| chars[*i] == ']')?;
        let inside: String = chars[*at + 1..close].iter().collect();
        *at = close + 1;
        let text = format!("{}[{}]", ty.text, inside.trim());
        ty = if inside.trim().is_empty() {
            Ty {
                text,
                shape: Shape::List(Box::new(ty)),
            }
        } else {
            Ty {
                text,
                shape: Shape::Fixed,
            }
        };
    }
    Some(ty)
}

/// The index of the `)` that closes the `(` at `open`, skipping quoted text.
fn matching(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (i, c) in chars.iter().enumerate().skip(open) {
        match quote {
            Some(q) => {
                if *c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(*c),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            },
        }
    }
    None
}

/// `text` split at the commas outside parentheses, brackets and quotes.
fn split_top(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for c in text.chars() {
        match quote {
            Some(q) => {
                current.push(c);
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    current.push(c);
                }
                '(' | '[' => {
                    depth += 1;
                    current.push(c);
                }
                ')' | ']' => {
                    depth -= 1;
                    current.push(c);
                }
                ',' if depth == 0 => parts.push(std::mem::take(&mut current)),
                _ => current.push(c),
            },
        }
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

/// A STRUCT field's name (bare or `"quoted"`, `""` for a quote) and the rest of its text.
fn field_name(field: &str) -> Option<(String, &str)> {
    if let Some(rest) = field.strip_prefix('"') {
        let mut name = String::new();
        let mut chars = rest.char_indices();
        while let Some((i, c)) = chars.next() {
            if c == '"' {
                if rest[i + 1..].starts_with('"') {
                    name.push('"');
                    chars.next();
                } else {
                    return Some((name, &rest[i + 1..]));
                }
            } else {
                name.push(c);
            }
        }
        return None;
    }
    let end = field.find(char::is_whitespace)?;
    Some((field[..end].to_string(), &field[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(n: &TypeNode) -> String {
        let children = n
            .children
            .as_ref()
            .map(|c| format!("({})", c.iter().map(flat).collect::<Vec<_>>().join(", ")));
        format!(
            "{}:{}{}{}",
            n.name,
            n.type_name,
            if n.repeated { "[]" } else { "" },
            children.unwrap_or_default()
        )
    }

    #[test]
    fn plain_types_stay_as_written() {
        for text in [
            "INTEGER",
            "DECIMAL(18,3)",
            "TIMESTAMP WITH TIME ZONE",
            "ENUM('a', 'b')",
        ] {
            assert_eq!(flat(&node("c", text)), format!("c:{text}"));
        }
    }

    #[test]
    fn lists_are_repeated_columns() {
        assert_eq!(flat(&node("l", "INTEGER[]")), "l:INTEGER[]");
        assert_eq!(flat(&node("l", "DECIMAL(5,2)[]")), "l:DECIMAL(5,2)[]");
    }

    #[test]
    fn structs_have_fields_and_lists_of_structs_are_repeated() {
        assert_eq!(
            flat(&node("s", "STRUCT(a INTEGER, b VARCHAR[])[]")),
            "s:STRUCT[](a:INTEGER, b:VARCHAR[])"
        );
        assert_eq!(
            flat(&node(
                "s",
                "STRUCT(\"my col\" INTEGER, \"q\"\"x\" STRUCT(z DOUBLE))"
            )),
            "s:STRUCT(my col:INTEGER, q\"x:STRUCT(z:DOUBLE))"
        );
        assert_eq!(
            flat(&node(
                "s",
                "STRUCT(m MAP(VARCHAR, INTEGER), d DECIMAL(3,2))"
            )),
            "s:STRUCT(m:MAP(VARCHAR, INTEGER), d:DECIMAL(3,2))"
        );
    }

    #[test]
    fn what_is_not_a_single_list_is_one_value() {
        for text in [
            "INTEGER[3]",
            "INTEGER[][]",
            "INTEGER[3][]",
            "MAP(VARCHAR, INTEGER)",
            "UNION(n INTEGER, s VARCHAR)",
        ] {
            assert_eq!(flat(&node("c", text)), format!("c:{text}"), "{text}");
        }
    }

    #[test]
    fn unreadable_text_is_still_a_column() {
        assert_eq!(flat(&node("c", "STRUCT(a")), "c:STRUCT(a");
        assert_eq!(flat(&node("c", "")), "c:");
    }
}
