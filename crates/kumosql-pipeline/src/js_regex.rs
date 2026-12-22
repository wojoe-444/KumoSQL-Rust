//! `String.prototype.replace` as JavaScript computes it, for the include evaluator.
//!
//! A JavaScript regular expression is translated to a Rust one only when both are known to match
//! the same text and capture the same groups. Everything else is refused: lookaround,
//! backreferences, named groups, the `m`, `s`, `u` and `y` flags, a repeated group that can match
//! nothing or that holds another capturing group (JavaScript resets those captures on each
//! repetition), and characters outside the basic plane (JavaScript reads them as two units).

use regex::{Regex, RegexBuilder};

/// The largest `{n,m}` count translated.
const MAX_COUNT: u32 = 1_000;
/// Groups nested in each other.
const MAX_NESTING: usize = 32;
/// The compiled size a pattern may have.
const SIZE_LIMIT: usize = 1 << 20;

/// The characters JavaScript counts as white space or a line terminator (`\s`, `trim`,
/// `Number(text)`): not Rust's `char::is_whitespace`, which differs on U+0085 and U+FEFF.
pub(crate) fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

const SPACE_CLASS: &str = r"\x{9}-\x{d}\x{20}\x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";
const DIGIT_CLASS: &str = "0-9";
const WORD_CLASS: &str = "0-9A-Za-z_";

/// A translated JavaScript regular expression.
#[derive(Debug)]
pub(crate) struct JsRegex {
    regex: Regex,
    global: bool,
}

/// What one piece of a pattern is, as far as repeating it goes.
struct Piece {
    text: String,
    /// It can match no text at all.
    nullable: bool,
    /// Capturing groups inside it, not counting itself.
    inner_captures: usize,
    /// An assertion (`^`, `$`, `\b`), which cannot be repeated.
    assertion: bool,
}

impl Piece {
    fn one(text: String) -> Piece {
        Piece {
            text,
            nullable: false,
            inner_captures: 0,
            assertion: false,
        }
    }

    fn assertion(text: &str) -> Piece {
        Piece {
            text: text.to_string(),
            nullable: true,
            inner_captures: 0,
            assertion: true,
        }
    }
}

struct Translator<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
    ignore_case: bool,
    nesting: usize,
    captures: usize,
}

fn refused<T>(what: &str) -> Result<T, String> {
    Err(format!("a regular expression with {what}"))
}

fn literal(c: char) -> String {
    format!("\\x{{{:x}}}", u32::from(c))
}

impl Translator<'_> {
    fn alternation(&mut self) -> Result<Piece, String> {
        let before = self.captures;
        let mut all = self.sequence()?;
        while self.chars.next_if_eq(&'|').is_some() {
            let next = self.sequence()?;
            all.text.push('|');
            all.text.push_str(&next.text);
            all.nullable |= next.nullable;
        }
        all.inner_captures = self.captures - before;
        Ok(all)
    }

    fn sequence(&mut self) -> Result<Piece, String> {
        let mut text = String::new();
        let mut nullable = true;
        while !matches!(self.chars.peek(), None | Some('|' | ')')) {
            let piece = self.term()?;
            text.push_str(&piece.text);
            nullable &= piece.nullable;
        }
        Ok(Piece {
            text,
            nullable,
            inner_captures: 0,
            assertion: false,
        })
    }

    fn term(&mut self) -> Result<Piece, String> {
        let mut piece = self.atom()?;
        let (min, mut quantifier) = match self.chars.peek() {
            Some('*') => (0, "*".to_string()),
            Some('+') => (1, "+".to_string()),
            Some('?') => (0, "?".to_string()),
            Some('{') => (0, String::new()),
            _ => return Ok(piece),
        };
        let counted = self.chars.next() == Some('{');
        let min = if counted {
            let (low, text) = self.count()?;
            quantifier = text;
            low
        } else {
            min
        };
        if piece.assertion {
            return refused("a repeated assertion");
        }
        // `?` runs the group at most once, so there is no earlier repetition to reset
        if piece.inner_captures > 0 && quantifier != "?" {
            return refused("a capturing group inside a repeated group");
        }
        if piece.nullable {
            return refused("a repeated part that can match nothing");
        }
        if self.chars.next_if_eq(&'?').is_some() {
            quantifier.push('?');
        }
        if matches!(self.chars.peek(), Some('*' | '+' | '?' | '{')) {
            return refused("two quantifiers in a row");
        }
        piece.text.push_str(&quantifier);
        piece.nullable = min == 0;
        Ok(piece)
    }

    /// The rest of `{n}`, `{n,}` or `{n,m}`. A `{` that is none of these is a literal in
    /// JavaScript; it is refused rather than read.
    fn count(&mut self) -> Result<(u32, String), String> {
        let number = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
            let mut digits = String::new();
            while let Some(c) = chars.next_if(char::is_ascii_digit) {
                digits.push(c);
            }
            digits.parse::<u32>().ok().filter(|n| *n <= MAX_COUNT)
        };
        let Some(low) = number(&mut self.chars) else {
            return refused("a `{` that is not a small count");
        };
        let mut text = format!("{{{low}");
        if self.chars.next_if_eq(&',').is_some() {
            text.push(',');
            if self.chars.peek() != Some(&'}') {
                let Some(high) = number(&mut self.chars).filter(|high| *high >= low) else {
                    return refused("a count range that is not two small numbers in order");
                };
                text.push_str(&high.to_string());
            }
        }
        if self.chars.next() != Some('}') {
            return refused("a `{` that is not a count");
        }
        text.push('}');
        Ok((low, text))
    }

    fn atom(&mut self) -> Result<Piece, String> {
        let Some(c) = self.chars.next() else {
            return refused("a missing part");
        };
        Ok(match c {
            '^' => Piece::assertion("^"),
            '$' => Piece::assertion("$"),
            '.' => Piece::one(r"[^\x{a}\x{d}\x{2028}\x{2029}]".into()),
            '[' => Piece::one(self.class()?),
            '(' => self.group()?,
            '\\' => match self.chars.next() {
                Some('b') => Piece::assertion(r"(?-u:\b)"),
                Some(e) => {
                    if let Some(set) = class_escape(e) {
                        Piece::one(format!("[{set}]"))
                    } else {
                        Piece::one(self.literal_atom(control_escape(e)?)?)
                    }
                }
                None => return refused("a trailing backslash"),
            },
            '*' | '+' | '?' | '{' | '}' | ']' => return refused("a stray quantifier or bracket"),
            other => Piece::one(self.literal_atom(other)?),
        })
    }

    fn literal_atom(&self, c: char) -> Result<String, String> {
        check_char(c, self.ignore_case)?;
        Ok(if self.ignore_case && c.is_ascii_alphabetic() {
            format!("[{}{}]", c.to_ascii_lowercase(), c.to_ascii_uppercase())
        } else {
            literal(c)
        })
    }

    fn group(&mut self) -> Result<Piece, String> {
        let capturing = if self.chars.next_if_eq(&'?').is_some() {
            if self.chars.next() != Some(':') {
                return refused("lookaround, a named group or a group flag");
            }
            false
        } else {
            true
        };
        if self.nesting >= MAX_NESTING {
            return refused("groups nested too deeply");
        }
        self.nesting += 1;
        let before = self.captures;
        if capturing {
            self.captures += 1;
        }
        let inner = self.alternation()?;
        self.nesting -= 1;
        if self.chars.next() != Some(')') {
            return refused("an unclosed group");
        }
        let open = if capturing { "(" } else { "(?:" };
        Ok(Piece {
            text: format!("{open}{})", inner.text),
            nullable: inner.nullable,
            inner_captures: self.captures - before - usize::from(capturing),
            assertion: false,
        })
    }

    /// The rest of a `[...]` class.
    fn class(&mut self) -> Result<String, String> {
        let negated = self.chars.next_if_eq(&'^').is_some();
        if self.chars.peek() == Some(&']') {
            return refused("an empty class");
        }
        let mut items = String::new();
        loop {
            let low = match self.class_atom()? {
                None => break,
                Some(ClassAtom::Set(set)) => {
                    items.push_str(&format!("[{set}]"));
                    if self.chars.peek() == Some(&'-') {
                        self.chars.next();
                        if self.chars.next_if_eq(&']').is_some() {
                            items.push_str(&literal('-'));
                            break;
                        }
                        return refused("a class escape as the start of a range");
                    }
                    continue;
                }
                Some(ClassAtom::Char(c)) => c,
            };
            let mut high = low;
            let mut dash = false;
            if self.chars.next_if_eq(&'-').is_some() {
                match self.class_atom()? {
                    Some(ClassAtom::Char(c)) if c >= low => high = c,
                    Some(_) => return refused("a range that is not two characters in order"),
                    None => dash = true,
                }
            }
            self.class_range(&mut items, low, high)?;
            if dash {
                items.push_str(&literal('-'));
                break;
            }
        }
        Ok(format!("[{}{items}]", if negated { "^" } else { "" }))
    }

    fn class_range(&self, items: &mut String, low: char, high: char) -> Result<(), String> {
        check_char(low, self.ignore_case)?;
        check_char(high, self.ignore_case)?;
        let mut push = |low: char, high: char| {
            items.push_str(&literal(low));
            if high != low {
                items.push('-');
                items.push_str(&literal(high));
            }
        };
        push(low, high);
        if self.ignore_case {
            for (from, to, other) in [('a', 'z', 'A'), ('A', 'Z', 'a')] {
                let (start, end) = (low.max(from), high.min(to));
                if start <= end {
                    let shift = |c: char| char::from(other as u8 + (c as u8 - from as u8));
                    push(shift(start), shift(end));
                }
            }
        }
        Ok(())
    }

    /// One member of a class, or `None` at its closing bracket.
    fn class_atom(&mut self) -> Result<Option<ClassAtom>, String> {
        Ok(match self.chars.next() {
            None => return refused("an unclosed class"),
            Some(']') => None,
            Some('\\') => match self.chars.next() {
                // `[\b]` is a backspace
                Some('b') => return refused("a backspace escape"),
                Some(e) => Some(match class_escape(e) {
                    Some(set) => ClassAtom::Set(set),
                    None => ClassAtom::Char(control_escape(e)?),
                }),
                None => return refused("a trailing backslash"),
            },
            Some(c) => Some(ClassAtom::Char(c)),
        })
    }
}

enum ClassAtom {
    Char(char),
    Set(String),
}

/// `\d`, `\w`, `\s` and their negations, as the inside of a class.
fn class_escape(c: char) -> Option<String> {
    let set = match c.to_ascii_lowercase() {
        'd' => DIGIT_CLASS,
        'w' => WORD_CLASS,
        's' => SPACE_CLASS,
        _ => return None,
    };
    Some(if c.is_ascii_uppercase() {
        format!("[^{set}]")
    } else {
        set.to_string()
    })
}

/// The character an escape that is not a class stands for.
fn control_escape(c: char) -> Result<char, String> {
    Ok(match c {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        'f' => '\u{c}',
        'v' => '\u{b}',
        c if c.is_ascii_punctuation() || c == ' ' => c,
        _ => return refused("a backreference or an escape that is not supported"),
    })
}

fn check_char(c: char, ignore_case: bool) -> Result<(), String> {
    if u32::from(c) > 0xFFFF {
        return refused("a character outside the basic plane");
    }
    if ignore_case && !c.is_ascii() {
        return refused("a non-ASCII character and the `i` flag");
    }
    Ok(())
}

impl JsRegex {
    /// Translate `/source/flags`.
    pub(crate) fn new(source: &str, flags: &str) -> Result<JsRegex, String> {
        let (mut global, mut ignore_case) = (false, false);
        for flag in flags.chars() {
            match flag {
                'g' if !global => global = true,
                'i' if !ignore_case => ignore_case = true,
                _ => return refused("a flag other than `g` and `i`"),
            }
        }
        let mut translator = Translator {
            chars: source.chars().peekable(),
            ignore_case,
            nesting: 0,
            captures: 0,
        };
        let pattern = translator.alternation()?;
        if translator.chars.next().is_some() {
            return refused("an unmatched `)`");
        }
        // after an empty match JavaScript and Rust restart a global search at different places
        if global && pattern.nullable {
            return refused("the `g` flag and a pattern that can match nothing");
        }
        let regex = RegexBuilder::new(&pattern.text)
            .size_limit(SIZE_LIMIT)
            .build()
            .map_err(|_| "a regular expression that is too large".to_string())?;
        Ok(JsRegex { regex, global })
    }

    pub(crate) fn is_global(&self) -> bool {
        self.global
    }

    /// `subject.replace(/.../, replacement)`, refusing a result longer than `limit`.
    pub(crate) fn replace(
        &self,
        subject: &str,
        replacement: &str,
        limit: usize,
    ) -> Result<String, String> {
        if subject.chars().any(|c| u32::from(c) > 0xFFFF) {
            return refused("text outside the basic plane");
        }
        let mut out = String::new();
        let mut at = 0;
        for captures in self.regex.captures_iter(subject) {
            let Some(found) = captures.get(0) else {
                break;
            };
            out.push_str(&subject[at..found.start()]);
            let groups: Vec<Option<&str>> = (1..captures.len())
                .map(|i| captures.get(i).map(|m| m.as_str()))
                .collect();
            substitute(
                &mut out,
                replacement,
                subject,
                (found.start(), found.end()),
                &groups,
                limit,
            )?;
            at = found.end();
            if !self.global {
                break;
            }
        }
        out.push_str(&subject[at..]);
        bounded(out, limit)
    }
}

fn bounded(out: String, limit: usize) -> Result<String, String> {
    if out.len() > limit {
        return Err("a replacement that is too long".into());
    }
    Ok(out)
}

/// `subject.replace(search, replacement)` and `replaceAll` for a text `search`: the replacement's
/// `$` patterns count here too.
pub(crate) fn replace_text(
    subject: &str,
    search: &str,
    replacement: &str,
    all: bool,
    limit: usize,
) -> Result<String, String> {
    // an empty search matches between UTF-16 units
    if search.is_empty() && subject.chars().any(|c| u32::from(c) > 0xFFFF) {
        return refused("text outside the basic plane");
    }
    let mut out = String::new();
    let mut at = 0;
    for (start, found) in subject.match_indices(search) {
        out.push_str(&subject[at..start]);
        substitute(
            &mut out,
            replacement,
            subject,
            (start, start + found.len()),
            &[],
            limit,
        )?;
        at = start + found.len();
        if !all {
            break;
        }
    }
    out.push_str(&subject[at..]);
    bounded(out, limit)
}

/// ECMAScript `GetSubstitution` without named groups.
fn substitute(
    out: &mut String,
    replacement: &str,
    subject: &str,
    (start, end): (usize, usize),
    groups: &[Option<&str>],
    limit: usize,
) -> Result<(), String> {
    let mut rest = replacement;
    while let Some(dollar) = rest.find('$') {
        out.push_str(&rest[..dollar]);
        let after = &rest[dollar + 1..];
        let mut used = 1;
        match after.chars().next() {
            Some('$') => out.push('$'),
            Some('&') => out.push_str(&subject[start..end]),
            Some('`') => out.push_str(&subject[..start]),
            Some('\'') => out.push_str(&subject[end..]),
            Some(first) if first.is_ascii_digit() => {
                let digit = |c: char| c.to_digit(10).map(|d| d as usize);
                let one = digit(first).unwrap_or(0);
                let two = after.chars().nth(1).and_then(digit).map(|d| one * 10 + d);
                let exists = |n: usize| (1..=groups.len()).contains(&n);
                let group = match two {
                    Some(n) if exists(n) => {
                        used = 2;
                        Some(n)
                    }
                    _ => exists(one).then_some(one),
                };
                match group {
                    Some(n) => out.push_str(groups[n - 1].unwrap_or_default()),
                    None => {
                        out.push('$');
                        used = 0;
                    }
                }
            }
            _ => {
                out.push('$');
                used = 0;
            }
        }
        rest = &after[used..];
        if out.len() > limit {
            return Err("a replacement that is too long".into());
        }
    }
    out.push_str(rest);
    Ok(())
}
