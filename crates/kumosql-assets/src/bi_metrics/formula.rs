//! Tableau calculated-field formulas: read into a small tree and written as the BigQuery SQL
//! expression that means the same, so the metric definition code of `kumosql-analysis` can read
//! them like a model's `SELECT` item.
//!
//! The reading is deliberately small. A formula using anything outside it (a level-of-detail
//! expression, a table calculation, a parameter, a function this module does not know) is an
//! error with a short reason code, never a guess.
//!
//! Tableau's `/` returns `NULL` when the denominator is zero, so it is written as
//! `SAFE_DIVIDE(a, b)`. An absent `ELSE` is `NULL`.

use std::collections::BTreeSet;

/// One token of a formula.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok {
    Num(String),
    Str(String),
    Date(String),
    /// `[name]` or `[data source].[name]`, unescaped.
    Field(Vec<String>),
    Word(String),
    Sym(&'static str),
}

const SYMBOLS: &[&str] = &[
    "<=", ">=", "<>", "!=", "==", "+", "-", "*", "/", "%", "^", "=", "<", ">", "(", ")", ",",
];

fn read_name(chars: &[char], start: usize) -> Option<(String, usize)> {
    // `chars[start] == '['`; `]]` is a literal `]`.
    let mut i = start + 1;
    let mut name = String::new();
    while i < chars.len() {
        if chars[i] == ']' {
            if chars.get(i + 1) == Some(&']') {
                name.push(']');
                i += 2;
                continue;
            }
            return Some((name, i + 1));
        }
        name.push(chars[i]);
        i += 1;
    }
    None
}

/// The tokens of a formula; `Err` is a reason code.
pub(crate) fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '{' || c == '}' {
            return Err("level_of_detail_expression".into());
        } else if c == '[' {
            let (first, next) = read_name(&chars, i).ok_or("syntax_error: unclosed field name")?;
            i = next;
            let mut parts = vec![first];
            if chars.get(i) == Some(&'.') && chars.get(i + 1) == Some(&'[') {
                let (second, next) =
                    read_name(&chars, i + 1).ok_or("syntax_error: unclosed field name")?;
                parts.push(second);
                i = next;
            }
            out.push(Tok::Field(parts));
        } else if c == '"' || c == '\'' {
            let mut text = String::new();
            i += 1;
            loop {
                let Some(&d) = chars.get(i) else {
                    return Err("syntax_error: unclosed string".into());
                };
                if d == '\\' {
                    if let Some(&e) = chars.get(i + 1) {
                        text.push(e);
                    }
                    i += 2;
                } else if d == c {
                    if chars.get(i + 1) == Some(&c) {
                        text.push(c);
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    text.push(d);
                    i += 1;
                }
            }
            out.push(Tok::Str(text));
        } else if c == '#' {
            let mut text = String::new();
            i += 1;
            while i < chars.len() && chars[i] != '#' {
                text.push(chars[i]);
                i += 1;
            }
            i += 1;
            out.push(Tok::Date(text.trim().to_string()));
        } else if c.is_ascii_digit()
            || (c == '.' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let mut text = String::new();
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                text.push(chars[i]);
                i += 1;
            }
            out.push(Tok::Num(text));
        } else if c.is_alphabetic() || c == '_' {
            let mut text = String::new();
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                text.push(chars[i]);
                i += 1;
            }
            out.push(Tok::Word(text));
        } else if let Some(sym) = SYMBOLS.iter().find(|s| {
            s.chars()
                .enumerate()
                .all(|(k, ch)| chars.get(i + k) == Some(&ch))
        }) {
            i += sym.len();
            out.push(Tok::Sym(sym));
        } else {
            return Err(format!("syntax_error: unexpected character `{c}`"));
        }
    }
    Ok(out)
}

/// A parsed formula.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ex {
    Num(String),
    Str(String),
    Date(String),
    Bool(bool),
    Null,
    Field(Vec<String>),
    Call(String, Vec<Ex>),
    Bin(&'static str, Box<Ex>, Box<Ex>),
    Neg(Box<Ex>),
    Not(Box<Ex>),
    In(Box<Ex>, Vec<Ex>, bool),
    /// `IF`/`ELSEIF` branches and the `ELSE`.
    If(Vec<(Ex, Ex)>, Option<Box<Ex>>),
    Case(Option<Box<Ex>>, Vec<(Ex, Ex)>, Option<Box<Ex>>),
}

struct Parser {
    toks: Vec<Tok>,
    at: usize,
}

fn keyword(t: &Tok, word: &str) -> bool {
    matches!(t, Tok::Word(w) if w.eq_ignore_ascii_case(word))
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.at)
    }

    fn eat_sym(&mut self, sym: &str) -> bool {
        if matches!(self.peek(), Some(Tok::Sym(s)) if *s == sym) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn eat_word(&mut self, word: &str) -> bool {
        if self.peek().is_some_and(|t| keyword(t, word)) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<(), String> {
        if self.eat_word(word) {
            Ok(())
        } else {
            Err(format!("syntax_error: expected {word}"))
        }
    }

    fn expect_sym(&mut self, sym: &str) -> Result<(), String> {
        if self.eat_sym(sym) {
            Ok(())
        } else {
            Err(format!("syntax_error: expected `{sym}`"))
        }
    }

    fn or(&mut self) -> Result<Ex, String> {
        let mut left = self.and()?;
        while self.eat_word("OR") {
            left = Ex::Bin("OR", Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Ex, String> {
        let mut left = self.not()?;
        while self.eat_word("AND") {
            left = Ex::Bin("AND", Box::new(left), Box::new(self.not()?));
        }
        Ok(left)
    }

    fn not(&mut self) -> Result<Ex, String> {
        if self.eat_word("NOT") {
            return Ok(Ex::Not(Box::new(self.not()?)));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Ex, String> {
        let left = self.additive()?;
        let negated_in = self.peek().is_some_and(|t| keyword(t, "NOT"))
            && self.toks.get(self.at + 1).is_some_and(|t| keyword(t, "IN"));
        if negated_in {
            self.at += 1;
        }
        if self.eat_word("IN") {
            self.expect_sym("(")
                .map_err(|_| "unsupported_in_list".to_string())?;
            let mut items = vec![self.or()?];
            while self.eat_sym(",") {
                items.push(self.or()?);
            }
            self.expect_sym(")")?;
            return Ok(Ex::In(Box::new(left), items, negated_in));
        }
        for (written, sql) in [
            ("==", "="),
            ("=", "="),
            ("!=", "<>"),
            ("<>", "<>"),
            ("<=", "<="),
            (">=", ">="),
            ("<", "<"),
            (">", ">"),
        ] {
            if self.eat_sym(written) {
                return Ok(Ex::Bin(sql, Box::new(left), Box::new(self.additive()?)));
            }
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<Ex, String> {
        let mut left = self.multiplicative()?;
        loop {
            let op = if self.eat_sym("+") {
                "+"
            } else if self.eat_sym("-") {
                "-"
            } else {
                return Ok(left);
            };
            left = Ex::Bin(op, Box::new(left), Box::new(self.multiplicative()?));
        }
    }

    fn multiplicative(&mut self) -> Result<Ex, String> {
        let mut left = self.unary()?;
        loop {
            let op = if self.eat_sym("*") {
                "*"
            } else if self.eat_sym("/") {
                "/"
            } else if self.eat_sym("%") {
                "%"
            } else {
                return Ok(left);
            };
            left = Ex::Bin(op, Box::new(left), Box::new(self.unary()?));
        }
    }

    fn unary(&mut self) -> Result<Ex, String> {
        if self.eat_sym("-") {
            return Ok(Ex::Neg(Box::new(self.unary()?)));
        }
        let base = self.primary()?;
        if self.eat_sym("^") {
            return Ok(Ex::Bin("^", Box::new(base), Box::new(self.unary()?)));
        }
        Ok(base)
    }

    fn branches(&mut self, first: Ex) -> Result<(Ex, Ex), String> {
        self.expect_word("THEN")?;
        Ok((first, self.or()?))
    }

    fn primary(&mut self) -> Result<Ex, String> {
        let Some(tok) = self.peek().cloned() else {
            return Err("syntax_error: the formula ends early".into());
        };
        self.at += 1;
        match tok {
            Tok::Num(n) => Ok(Ex::Num(n)),
            Tok::Str(s) => Ok(Ex::Str(s)),
            Tok::Date(d) => Ok(Ex::Date(d)),
            Tok::Field(parts) => Ok(Ex::Field(parts)),
            Tok::Sym("(") => {
                let inner = self.or()?;
                self.expect_sym(")")?;
                Ok(inner)
            }
            Tok::Word(w) => {
                let upper = w.to_uppercase();
                match upper.as_str() {
                    "TRUE" => Ok(Ex::Bool(true)),
                    "FALSE" => Ok(Ex::Bool(false)),
                    "NULL" => Ok(Ex::Null),
                    "IF" => {
                        let cond = self.or()?;
                        let mut branches = vec![self.branches(cond)?];
                        let mut otherwise = None;
                        loop {
                            if self.eat_word("ELSEIF") {
                                let cond = self.or()?;
                                branches.push(self.branches(cond)?);
                            } else if self.eat_word("ELSE") {
                                otherwise = Some(Box::new(self.or()?));
                                self.expect_word("END")?;
                                break;
                            } else {
                                self.expect_word("END")?;
                                break;
                            }
                        }
                        Ok(Ex::If(branches, otherwise))
                    }
                    "CASE" => {
                        let operand = if self.peek().is_some_and(|t| keyword(t, "WHEN")) {
                            None
                        } else {
                            Some(Box::new(self.or()?))
                        };
                        let mut whens = Vec::new();
                        while self.eat_word("WHEN") {
                            let when = self.or()?;
                            whens.push(self.branches(when)?);
                        }
                        if whens.is_empty() {
                            return Err("syntax_error: CASE without WHEN".into());
                        }
                        let otherwise = if self.eat_word("ELSE") {
                            Some(Box::new(self.or()?))
                        } else {
                            None
                        };
                        self.expect_word("END")?;
                        Ok(Ex::Case(operand, whens, otherwise))
                    }
                    _ => {
                        if !self.eat_sym("(") {
                            return Err(format!("syntax_error: unexpected word `{w}`"));
                        }
                        let mut args = Vec::new();
                        if !self.eat_sym(")") {
                            args.push(self.or()?);
                            while self.eat_sym(",") {
                                args.push(self.or()?);
                            }
                            self.expect_sym(")")?;
                        }
                        Ok(Ex::Call(upper, args))
                    }
                }
            }
            Tok::Sym(s) => Err(format!("syntax_error: unexpected `{s}`")),
        }
    }
}

/// The tree of a formula; `Err` is a reason code.
pub(crate) fn parse(src: &str) -> Result<Ex, String> {
    let toks = lex(src)?;
    if toks.is_empty() {
        return Err("syntax_error: the formula is empty".into());
    }
    let mut p = Parser { toks, at: 0 };
    let ex = p.or()?;
    if p.at != p.toks.len() {
        return Err("syntax_error: text after the end of the formula".into());
    }
    Ok(ex)
}

/// Table calculations: they compute over the cells of a view, not over rows.
const TABLE_CALCULATIONS: &[&str] = &[
    "FIRST",
    "INDEX",
    "LAST",
    "LOOKUP",
    "PREVIOUS_VALUE",
    "RANK",
    "RANK_DENSE",
    "RANK_MODIFIED",
    "RANK_PERCENTILE",
    "RANK_UNIQUE",
    "RUNNING_AVG",
    "RUNNING_COUNT",
    "RUNNING_MAX",
    "RUNNING_MIN",
    "RUNNING_SUM",
    "SIZE",
    "TOTAL",
    "WINDOW_AVG",
    "WINDOW_COUNT",
    "WINDOW_MAX",
    "WINDOW_MEDIAN",
    "WINDOW_MIN",
    "WINDOW_SUM",
    "WINDOW_STDEV",
    "WINDOW_VAR",
];

/// Tableau aggregate functions this module knows (or names as aggregates it cannot read).
const AGGREGATES: &[&str] = &[
    "SUM",
    "AVG",
    "COUNT",
    "COUNTD",
    "MIN",
    "MAX",
    "MEDIAN",
    "ATTR",
    "STDEV",
    "STDEVP",
    "VAR",
    "VARP",
    "PERCENTILE",
    "CORR",
    "COVAR",
];

/// Whether the text of a formula calls an aggregate or a table calculation, or is a
/// level-of-detail expression. Used to tell a metric that could not be read from a dimension.
pub(crate) fn looks_aggregated(src: &str) -> bool {
    if src.contains('{') {
        return true;
    }
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut in_string: Option<char> = None;
    let mut word = String::new();
    while i <= chars.len() {
        let c = chars.get(i).copied();
        match (in_string, c) {
            (Some(q), Some(ch)) if ch == q => in_string = None,
            (Some(_), _) => {}
            (None, Some(ch @ ('"' | '\''))) => {
                in_string = Some(ch);
                word.clear();
            }
            (None, Some(ch)) if ch.is_alphanumeric() || ch == '_' => word.push(ch),
            (None, other) => {
                if !word.is_empty() {
                    let upper = word.to_uppercase();
                    let mut next = i;
                    while chars.get(next).is_some_and(|c| c.is_whitespace()) {
                        next += 1;
                    }
                    if chars.get(next) == Some(&'(')
                        && (AGGREGATES.contains(&upper.as_str())
                            || TABLE_CALCULATIONS.contains(&upper.as_str()))
                    {
                        return true;
                    }
                    word.clear();
                }
                if other.is_none() {
                    break;
                }
            }
        }
        i += 1;
    }
    false
}

/// What the renderer needs from the data source: what a field reference is.
pub(crate) trait FieldSql {
    /// The SQL of a reference: a column, or the parenthesized SQL of a calculated field.
    fn field(&mut self, parts: &[String]) -> Result<String, String>;
}

/// Notes the rendering collects about what it could not carry over exactly.
#[derive(Debug, Default)]
pub(crate) struct Notes {
    /// `(part, reason)` pairs for the definition's `unresolved`.
    pub unresolved: BTreeSet<(String, String)>,
    /// The whole formula is one `MEDIAN(x)`, written as `MAX(x)` so the shape is read; the
    /// aggregate function is replaced afterwards.
    pub median: bool,
}

fn sql_string(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn args<'e>(name: &str, list: &'e [Ex], counts: &[usize]) -> Result<&'e [Ex], String> {
    if counts.contains(&list.len()) {
        Ok(list)
    } else {
        Err(format!("syntax_error: wrong number of arguments to {name}"))
    }
}

/// The SQL of a formula. `top` is whether the expression is the whole formula.
pub(crate) fn render(
    ex: &Ex,
    fields: &mut dyn FieldSql,
    notes: &mut Notes,
    top: bool,
) -> Result<String, String> {
    let sub =
        |e: &Ex, fields: &mut dyn FieldSql, notes: &mut Notes| render(e, fields, notes, false);
    Ok(match ex {
        Ex::Num(n) => n.clone(),
        Ex::Str(s) => sql_string(s),
        Ex::Date(d) => format!("DATE {}", sql_string(d)),
        Ex::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Ex::Null => "NULL".into(),
        Ex::Field(parts) => {
            if parts.first().is_some_and(|p| p == "Parameters") && parts.len() == 2 {
                return Err("parameter_reference".into());
            }
            fields.field(parts)?
        }
        Ex::Neg(e) => format!("(-{})", sub(e, fields, notes)?),
        Ex::Not(e) => format!("(NOT {})", sub(e, fields, notes)?),
        Ex::Bin(op, a, b) => {
            let (a, b) = (sub(a, fields, notes)?, sub(b, fields, notes)?);
            match *op {
                "/" => format!("SAFE_DIVIDE({a}, {b})"),
                "%" => format!("MOD({a}, {b})"),
                "^" => format!("POWER({a}, {b})"),
                _ => format!("({a} {op} {b})"),
            }
        }
        Ex::In(e, items, negated) => {
            let mut list = Vec::new();
            for item in items {
                list.push(sub(item, fields, notes)?);
            }
            format!(
                "({} {}IN ({}))",
                sub(e, fields, notes)?,
                if *negated { "NOT " } else { "" },
                list.join(", ")
            )
        }
        Ex::If(branches, otherwise) => {
            let mut text = match otherwise {
                Some(e) => sub(e, fields, notes)?,
                None => "NULL".into(),
            };
            for (cond, then) in branches.iter().rev() {
                text = format!(
                    "IF({}, {}, {})",
                    sub(cond, fields, notes)?,
                    sub(then, fields, notes)?,
                    text
                );
            }
            text
        }
        Ex::Case(operand, whens, otherwise) => {
            let mut text = String::from("CASE");
            if let Some(op) = operand {
                text.push(' ');
                text.push_str(&sub(op, fields, notes)?);
            }
            for (when, then) in whens {
                text.push_str(&format!(
                    " WHEN {} THEN {}",
                    sub(when, fields, notes)?,
                    sub(then, fields, notes)?
                ));
            }
            if let Some(e) = otherwise {
                text.push_str(&format!(" ELSE {}", sub(e, fields, notes)?));
            }
            text.push_str(" END");
            format!("({text})")
        }
        Ex::Call(name, list) => {
            let name = name.as_str();
            if TABLE_CALCULATIONS.contains(&name) {
                return Err(format!("table_calculation: {name}"));
            }
            let rendered = |count: &[usize],
                            fields: &mut dyn FieldSql,
                            notes: &mut Notes|
             -> Result<Vec<String>, String> {
                let mut out = Vec::new();
                for a in args(name, list, count)? {
                    out.push(sub(a, fields, notes)?);
                }
                Ok(out)
            };
            match name {
                "SUM" | "AVG" => {
                    let a = rendered(&[1], fields, notes)?;
                    format!("{name}({})", a[0])
                }
                "MIN" | "MAX" => {
                    let a = rendered(&[1, 2], fields, notes)?;
                    if a.len() == 1 {
                        format!("{name}({})", a[0])
                    } else {
                        let f = if name == "MIN" { "LEAST" } else { "GREATEST" };
                        format!("{f}({}, {})", a[0], a[1])
                    }
                }
                "COUNT" => format!("COUNT({})", rendered(&[1], fields, notes)?[0]),
                "COUNTD" => format!("COUNT(DISTINCT {})", rendered(&[1], fields, notes)?[0]),
                "MEDIAN" => {
                    if !top {
                        return Err("unsupported_use: MEDIAN inside another expression".into());
                    }
                    notes.median = true;
                    format!("MAX({})", rendered(&[1], fields, notes)?[0])
                }
                "ATTR" => {
                    notes.unresolved.insert((
                        "aggregate".into(),
                        "ATTR returns the value only when it is the same in every row (and `*` when it is not); it is read as ANY_VALUE".into(),
                    ));
                    format!("ANY_VALUE({})", rendered(&[1], fields, notes)?[0])
                }
                "STDEV" => format!("STDDEV({})", rendered(&[1], fields, notes)?[0]),
                "STDEVP" => format!("STDDEV_POP({})", rendered(&[1], fields, notes)?[0]),
                "VAR" => format!("VARIANCE({})", rendered(&[1], fields, notes)?[0]),
                "VARP" => format!("VAR_POP({})", rendered(&[1], fields, notes)?[0]),
                "ZN" => format!("COALESCE({}, 0)", rendered(&[1], fields, notes)?[0]),
                "IFNULL" => {
                    let a = rendered(&[2], fields, notes)?;
                    format!("COALESCE({}, {})", a[0], a[1])
                }
                "ISNULL" => format!("({} IS NULL)", rendered(&[1], fields, notes)?[0]),
                "IIF" => {
                    if list.len() == 4 {
                        return Err("unsupported_use: IIF with a fourth (unknown) branch".into());
                    }
                    let a = rendered(&[3], fields, notes)?;
                    format!("IF({}, {}, {})", a[0], a[1], a[2])
                }
                "ABS" | "FLOOR" | "SQRT" => {
                    format!("{name}({})", rendered(&[1], fields, notes)?[0])
                }
                "CEILING" => format!("CEIL({})", rendered(&[1], fields, notes)?[0]),
                "ROUND" => {
                    let a = rendered(&[1, 2], fields, notes)?;
                    format!("ROUND({})", a.join(", "))
                }
                "POWER" => {
                    let a = rendered(&[2], fields, notes)?;
                    format!("POWER({}, {})", a[0], a[1])
                }
                _ => {
                    if AGGREGATES.contains(&name) {
                        return Err(format!("unsupported_aggregate: {name}"));
                    }
                    return Err(format!("unknown_function: {name}"));
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Plain;
    impl FieldSql for Plain {
        fn field(&mut self, parts: &[String]) -> Result<String, String> {
            Ok(format!("t.{}", parts.last().unwrap()))
        }
    }

    fn sql(src: &str) -> Result<String, String> {
        let ex = parse(src)?;
        render(&ex, &mut Plain, &mut Notes::default(), true)
    }

    #[test]
    fn ratios_and_conditions() {
        assert_eq!(
            sql("SUM([a]) / SUM([b])").unwrap(),
            "SAFE_DIVIDE(SUM(t.a), SUM(t.b))"
        );
        assert_eq!(sql("COUNTD([id])").unwrap(), "COUNT(DISTINCT t.id)");
        assert_eq!(
            sql("SUM(IF [s] = \"x\" THEN [v] END)").unwrap(),
            "SUM(IF((t.s = 'x'), t.v, NULL))"
        );
        assert_eq!(
            sql("SUM(IIF([s] = 'x', 1, 0))").unwrap(),
            "SUM(IF((t.s = 'x'), 1, 0))"
        );
        assert_eq!(
            sql("ZN(SUM([a])) * 100").unwrap(),
            "(COALESCE(SUM(t.a), 0) * 100)"
        );
        assert_eq!(
            sql("IF [a] > 1 THEN 1 ELSEIF [a] > 0 THEN 2 ELSE 3 END").unwrap(),
            "IF((t.a > 1), 1, IF((t.a > 0), 2, 3))"
        );
    }

    #[test]
    fn what_is_refused() {
        assert_eq!(
            sql("{FIXED [a] : SUM([b])}").unwrap_err(),
            "level_of_detail_expression"
        );
        assert!(sql("RUNNING_SUM(SUM([b]))")
            .unwrap_err()
            .starts_with("table_calculation"));
        assert_eq!(
            sql("[Parameters].[Parameter 1] * SUM([b])").unwrap_err(),
            "parameter_reference"
        );
        assert!(sql("FOO([b])").unwrap_err().starts_with("unknown_function"));
        assert!(sql("SUM([b]").unwrap_err().starts_with("syntax_error"));
        assert!(looks_aggregated("RUNNING_SUM(x)"));
        assert!(looks_aggregated("{ FIXED : SUM(x) }"));
        assert!(!looks_aggregated("\"SUM(\" + [a]"));
        assert!(!looks_aggregated("YEAR([d])"));
    }
}
