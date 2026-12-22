//! What JavaScript outside `includes/` can do to a project: change a module every action shares,
//! or have an include or a package define actions.
//!
//! Dataform loads each module once, so a `js` block, a `${...}` expression or a file under
//! `definitions/` that writes to one changes what every other action reads from it. Neither is
//! evaluated; both are only noticed, and doubt counts as yes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use kumosql_sql::sqlx::{split_sqlx_sections, SqlxSectionKind};
use regex::Regex;

use crate::includes_eval::{code_tokens, Tok, MUTATORS};
use crate::templates::interpolation_end;

const ACTION_FUNCTIONS: [&str; 4] = ["declare", "publish", "assert", "operate"];

fn action_word() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(declare|publish|assert|operate)\b").expect("valid regex"))
}

/// Tokens with the lookups the scans below share.
struct Code {
    toks: Vec<Tok>,
    closes: Vec<usize>,
    opens: Vec<usize>,
}

impl Code {
    fn new(toks: Vec<Tok>) -> Code {
        let mut code = Code {
            closes: vec![toks.len(); toks.len()],
            opens: vec![0; toks.len()],
            toks,
        };
        let mut open = Vec::new();
        for i in 0..code.toks.len() {
            if code.any(i, &["(", "[", "{"]) {
                open.push(i);
            } else if code.any(i, &[")", "]", "}"]) {
                if let Some(at) = open.pop() {
                    code.closes[at] = i;
                    code.opens[i] = at;
                }
            }
        }
        code
    }

    fn punct(&self, i: usize, p: &str) -> bool {
        matches!(self.toks.get(i), Some(Tok::Punct(q)) if *q == p)
    }

    fn any(&self, i: usize, set: &[&str]) -> bool {
        matches!(self.toks.get(i), Some(Tok::Punct(q)) if set.contains(q))
    }

    fn word(&self, i: usize) -> Option<&str> {
        match self.toks.get(i) {
            Some(Tok::Ident(n)) => Some(n.as_str()),
            _ => None,
        }
    }

    fn member(&self, i: usize) -> bool {
        i > 0 && self.any(i - 1, &[".", "?."])
    }

    /// Whether token `i` is a name read as a variable: not a member, and not an object's key.
    fn variable(&self, i: usize) -> Option<&str> {
        let key = self.punct(i + 1, ":") && i > 0 && self.any(i - 1, &["{", ","]);
        self.word(i).filter(|_| !self.member(i) && !key)
    }

    /// The token the expression ending at `end` starts from, and whether that is not `end`.
    fn root(&self, mut end: usize) -> (usize, bool) {
        let from = end;
        loop {
            if self.member(end) && self.word(end).is_some() && end >= 2 {
                end -= 2;
            } else if self.any(end, &["]", ")"]) && self.opens[end] > 0 {
                let before = self.opens[end] - 1;
                if self.word(before).is_none() && !self.any(before, &["]", ")"]) {
                    // `(helpers).a`: what is inside the parentheses
                    if self.punct(end, ")") && end - self.opens[end] == 2 {
                        end -= 1;
                        continue;
                    }
                    break;
                }
                end = before;
            } else {
                break;
            }
        }
        (end, end != from)
    }

    /// The names declared here only as an array or object literal, and all the names declared.
    fn declared(&self) -> (HashSet<&str>, HashSet<&str>) {
        // whether every place that binds the name gives it a literal of its own
        let mut own: HashMap<&str, bool> = HashMap::new();
        for i in 0..self.toks.len() {
            if self.any(i, &["(", "[", "{"]) {
                let close = self.closes[i];
                let before = i.checked_sub(1).and_then(|b| self.word(b));
                let binds = if self.punct(i, "(") {
                    self.punct(close + 1, "=>")
                        || (self.punct(close + 1, "{")
                            && !matches!(before, Some("if" | "while" | "for" | "switch")))
                } else {
                    matches!(before, Some("const" | "let" | "var")) || self.punct(close + 1, "=")
                };
                if binds {
                    for name in (i + 1..close).filter_map(|j| self.word(j)) {
                        own.insert(name, false);
                    }
                }
                continue;
            }
            let Some(name) = self.variable(i) else {
                continue;
            };
            let before = i.checked_sub(1).and_then(|b| self.word(b));
            let declares = matches!(before, Some("const" | "let" | "var" | "function" | "class"));
            let literal = self.punct(i + 1, "=")
                && self.any(i + 2, &["[", "{"])
                // the literal is the whole value: not `[list][0]`
                && !self.any(
                    self.closes[i + 2] + 1,
                    &[".", "?.", "[", "(", "||", "&&", "??", "?"],
                );
            // in `const a = 1, b = 2` the second name follows a comma
            if declares || self.punct(i + 1, "=") || self.punct(i + 1, "=>") {
                let all = own.entry(name).or_insert(true);
                *all &= literal;
            }
        }
        let literal = own.iter().filter(|(_, own)| **own).map(|(n, _)| *n);
        (literal.collect(), own.keys().copied().collect())
    }

    /// The token each write goes to: the `a.b` of `a.b.push(1)`, `a.b[0] = 1` or `delete a.b.c`.
    fn writes(&self) -> Vec<usize> {
        let mut out = Vec::new();
        for (i, tok) in self.toks.iter().enumerate() {
            match tok {
                Tok::Ident(n)
                    if (n == "push" || MUTATORS.contains(&n.as_str()))
                        && self.member(i)
                        && self.any(i + 1, &["(", ".", "?."])
                        && i >= 2 =>
                {
                    out.push(i - 2);
                }
                Tok::Str(n)
                    if (n == "push" || MUTATORS.contains(&n.as_str()))
                        && i >= 2
                        && self.punct(i - 1, "[")
                        && self.punct(i + 1, "]") =>
                {
                    out.push(i - 2);
                }
                Tok::Ident(n)
                    if (n == "Object" || n == "Reflect")
                        && !self.member(i)
                        && self.punct(i + 1, ".")
                        && self.punct(i + 3, "(")
                        && matches!(
                            self.word(i + 2),
                            Some(
                                "assign"
                                    | "defineProperty"
                                    | "defineProperties"
                                    | "setPrototypeOf"
                                    | "set"
                                    | "deleteProperty"
                            )
                        ) =>
                {
                    let mut end = i + 4;
                    while end + 1 < self.toks.len() && !self.any(end + 1, &[",", ")"]) {
                        end = match self.any(end + 1, &["(", "[", "{"]) {
                            true => self.closes[end + 1],
                            false => end + 1,
                        };
                    }
                    if end < self.toks.len() && !self.any(i + 4, &["{", "["]) {
                        out.push(end);
                    }
                }
                Tok::Ident(n) if n == "delete" && self.variable(i).is_some() => {
                    // the first name after it is where the path starts
                    out.extend((i + 1..self.toks.len()).find(|j| self.word(*j).is_some()));
                }
                Tok::Punct("++" | "--") if i > 0 => {
                    let after = (i + 1..self.toks.len())
                        .find(|j| self.word(*j).is_some())
                        .filter(|j| self.any(j + 1, &[".", "?.", "["]));
                    if self.word(i - 1).is_some() && self.member(i - 1) && i >= 3 {
                        out.push(i - 3);
                    } else if self.punct(i - 1, "]") && self.opens[i - 1] > 0 {
                        out.push(self.opens[i - 1] - 1);
                    } else if self.word(i - 1).is_none() {
                        out.extend(after);
                    }
                }
                Tok::Punct("=" | "+=" | "-=" | "<=" | ">=") if i > 0 => {
                    // the operators of a compound assignment, such as `||=` or `<<=`
                    let mut at = i;
                    while at > 0
                        && self.any(
                            at - 1,
                            &["*", "/", "%", "&", "|", "^", "<", ">", "||", "&&", "??"],
                        )
                    {
                        at -= 1;
                    }
                    if at == 0 || (self.any(i, &["<=", ">="]) && at == i) {
                        continue;
                    }
                    let target = at - 1;
                    if self.member(target) && target >= 2 {
                        out.push(target - 2);
                    } else if self.punct(target, "]") && self.opens[target] > 0 {
                        let before = self.opens[target] - 1;
                        let declares = matches!(self.word(before), Some("const" | "let" | "var"));
                        if !declares
                            && (self.word(before).is_some() || self.any(before, &["]", ")"]))
                        {
                            out.push(before);
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// Whether text holds something that can write to an object; anything else is not looked at.
fn may_write(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"\b(push|pop|shift|unshift|splice|sort|reverse|fill|copyWithin|assign|defineProperty|defineProperties|setPrototypeOf|Reflect|delete)\b|\+\+|--|[^=!]=[^=>]|\w\s*\(\s*[\w$]+\s*[,)]",
        )
        .expect("valid regex")
    });
    re.is_match(text)
}

/// Whether the code in `pieces` (which share a scope) can change a module of `includes/`.
/// `modules` are the names in scope everywhere; `passes_on` says a function of some module may
/// change what it is handed.
fn changes_a_module(pieces: &[&str], modules: &HashSet<&str>, passes_on: bool) -> bool {
    if !pieces.iter().any(|piece| may_write(piece)) {
        return false;
    }
    let mut toks = Vec::new();
    for piece in pieces {
        match code_tokens(piece) {
            Some(read) => {
                toks.extend(read);
                toks.push(Tok::Punct(";"));
            }
            None => {
                let named = |word: &str| modules.contains(word) || word == "require";
                if may_write(piece)
                    && piece
                        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                        .any(named)
                {
                    return true;
                }
            }
        }
    }
    let code = Code::new(toks);
    let requires = |i: usize| {
        code.variable(i) == Some("require")
            && match code.toks.get(i + 2) {
                Some(Tok::Str(path)) => path.starts_with('.') || path.contains("includes/"),
                _ => true,
            }
    };
    let (literal, declared) = code.declared();
    let module = |i: usize| {
        code.variable(i)
            .is_some_and(|name| modules.contains(name) && !declared.contains(name))
    };
    if !(0..code.toks.len()).any(|i| module(i) || requires(i)) {
        return false;
    }
    let handed_over = |i: usize| {
        module(i) && i > 0 && code.any(i - 1, &["(", ","]) && code.any(i + 1, &[")", ","])
    };
    if passes_on && (0..code.toks.len()).any(handed_over) {
        return true;
    }
    code.writes().into_iter().any(|at| {
        let (root, deep) = code.root(at);
        match code.word(root) {
            // a list or object of this code's own, changed directly
            Some(name) if literal.contains(name) => deep,
            Some(name) if declared.contains(name) => true,
            Some(_) => module(root) || requires(root),
            // a new array or object, or the result of an expression
            None => !code.any(root, &["]", "}"]),
        }
    })
}

/// Whether the `js` blocks, config or `${...}` expressions of a `.sqlx` file can change a module.
pub(crate) fn sqlx_changes_a_module(text: &str, modules: &HashSet<&str>, passes_on: bool) -> bool {
    let sections = split_sqlx_sections(text).unwrap_or_default();
    let mut pieces: Vec<&str> = Vec::new();
    for section in &sections {
        match section.kind {
            SqlxSectionKind::Js => pieces.push(section.body()),
            _ => {
                let sql = section.text.as_str();
                let mut at = 0;
                while let Some(found) = sql[at..].find("${") {
                    let start = at + found;
                    let Some(end) = interpolation_end(sql, start) else {
                        break;
                    };
                    pieces.push(&sql[start + 2..end]);
                    at = end;
                }
            }
        }
    }
    changes_a_module(&pieces, modules, passes_on)
}

/// Whether a JavaScript file outside `includes/` can change a module.
pub(crate) fn js_changes_a_module(text: &str, modules: &HashSet<&str>, passes_on: bool) -> bool {
    changes_a_module(&[text], modules, passes_on)
}

/// What each `require(...)` of a file names, relative to the project (without adding `.js`);
/// `None` for one that is not a plain string.
pub(crate) fn required_paths(path: &str, text: &str) -> Vec<Option<String>> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"\brequire\s*\(\s*(?:"([^"]*)"|'([^']*)'|`([^`$]*)`)?"#).expect("valid regex")
    });
    if !text.contains("require") {
        return Vec::new();
    }
    re.captures_iter(&kumosql_sql::js::strip_comments(text))
        .map(|caps| {
            let written = caps.get(1).or(caps.get(2)).or(caps.get(3))?.as_str();
            let mut parts: Vec<&str> = Vec::new();
            if written.starts_with('.') {
                parts.extend(path.split('/'));
                parts.pop();
            }
            for part in written.split('/') {
                match part {
                    "" | "." => {}
                    ".." => {
                        parts.pop();
                    }
                    part => parts.push(part),
                }
            }
            Some(parts.join("/"))
        })
        .collect()
}

/// The JavaScript files outside `definitions/` whose code can define an action when it is called.
pub(crate) fn defining_files(files: &BTreeMap<String, String>) -> BTreeSet<&str> {
    let scripts: Vec<(&str, &str)> = files
        .iter()
        .filter(|(path, _)| path.ends_with(".js") && !path.starts_with("definitions/"))
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let mut found: BTreeSet<&str> = scripts
        .iter()
        .filter(|(_, text)| action_word().is_match(text) && names_an_action_function(text, false))
        .map(|(path, _)| *path)
        .collect();
    loop {
        let more: Vec<&str> = scripts
            .iter()
            .filter(|(path, text)| !found.contains(path) && reaches(path, text, files, &found))
            .map(|(path, _)| *path)
            .collect();
        if more.is_empty() {
            return found;
        }
        found.extend(more);
    }
}

/// Whether a file reaches one of `defining`, or a package, which can define actions too.
fn reaches(
    path: &str,
    text: &str,
    files: &BTreeMap<String, String>,
    defining: &BTreeSet<&str>,
) -> bool {
    let required = required_paths(path, text).into_iter().any(|target| {
        let Some(target) = target else {
            return true;
        };
        let file = [format!("{target}.js"), target.clone()]
            .into_iter()
            .find(|file| files.contains_key(file));
        match file {
            Some(file) => defining.contains(file.as_str()),
            None => !target.ends_with(".json"),
        }
    });
    if required {
        return true;
    }
    let modules: HashSet<&str> = defining.iter().filter_map(|p| global_name(p)).collect();
    if modules.is_empty() || !modules.iter().any(|name| text.contains(name)) {
        return false;
    }
    match code_tokens(text) {
        Some(toks) => {
            let code = Code::new(toks);
            (0..code.toks.len())
                .any(|i| code.variable(i).is_some_and(|name| modules.contains(name)))
        }
        None => true,
    }
}

/// The name a file directly under `includes/` has in every action.
pub(crate) fn global_name(path: &str) -> Option<&str> {
    path.strip_prefix("includes/")?
        .strip_suffix(".js")
        .filter(|name| !name.contains('/'))
}

/// Whether the code names `publish`, `declare`, `assert` or `operate`; with `as_value`, only
/// otherwise than by calling it on the spot.
fn names_an_action_function(text: &str, as_value: bool) -> bool {
    let Some(toks) = code_tokens(text) else {
        return true;
    };
    let code = Code::new(toks);
    (0..code.toks.len()).any(|i| {
        code.variable(i)
            .is_some_and(|name| ACTION_FUNCTIONS.contains(&name))
            && !(as_value && code.punct(i + 1, "("))
    })
}

/// Whether running a file under `definitions/` can define actions no call written in it shows:
/// it hands an action function on, or reaches code that calls one.
pub(crate) fn defines_elsewhere(
    path: &str,
    text: &str,
    files: &BTreeMap<String, String>,
    defining: &BTreeSet<&str>,
) -> bool {
    names_an_action_function(text, true) || reaches(path, text, files, defining)
}

/// Whether a file under `definitions/` loops, and reaches a module that is not known: which
/// items its loops go over is then not known either.
pub(crate) fn loops_over_unread(
    path: &str,
    text: &str,
    files: &BTreeMap<String, String>,
    unread: &BTreeSet<String>,
) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\.forEach\b|\bfor\s*\(").expect("valid regex"));
    let unread: BTreeSet<&str> = unread.iter().map(String::as_str).collect();
    !unread.is_empty() && re.is_match(text) && reaches(path, text, files, &unread)
}
