//! Stored procedures a BigQuery script calls, read so that a `CALL` can stand for its body.
//!
//! A [`ProcedureSet`] holds `CREATE [OR REPLACE] PROCEDURE ... BEGIN ... END` definitions with a
//! SQL body: the ones a script defines itself, the ones other loaded job scripts define, and the
//! ones a caller supplies as text (for a procedure that lives in BigQuery and not in the files
//! read). [`ProcedureSet::inline_call`] turns one `CALL name(arg, ...)` statement into a
//! `BEGIN ... END` block: each parameter becomes a `DECLARE` with the argument as its default,
//! followed by the procedure's own `BEGIN ... END` body.
//!
//! Only simple calls are inlined. An argument may be any expression without a subquery (a
//! literal, `DATE '2024-01-01'`, a script variable, `CURRENT_DATE()`, arithmetic); the number of
//! arguments must match the parameters; an `OUT` or `INOUT` argument must be a variable. Anything
//! else is left as written and reported as [`CallNotInlined`]. Nothing here runs SQL, contacts
//! BigQuery or reads files: the procedure texts come from the caller.

use std::fmt;
use std::sync::OnceLock;

use kumosql_sql::scripts::{lex, script_tree, NodeKind, ScriptNode, Tok, TokKind};
use regex::Regex;

/// One parameter of a procedure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProcedureParam {
    /// The name as written (backticks kept).
    pub name: String,
    /// `IN`, `OUT` or `INOUT`.
    pub mode: String,
    /// The declared type as written (`DATE`, `STRUCT<a INT64>`); empty when none was read.
    pub data_type: String,
}

/// One stored procedure with a SQL body.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProcedureDefinition {
    /// The name as written, backticks removed (`ops.refresh`, `p.ops.refresh`).
    pub name: String,
    pub params: Vec<ProcedureParam>,
    /// The body block, `BEGIN ... END` (with any `EXCEPTION` handler), as written.
    pub body: String,
}

/// Why a `CALL` statement was not inlined.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CallNotInlined {
    /// The statement is not `CALL name(...)`.
    NotACall,
    /// No definition of the procedure is known.
    Unknown { procedure: String },
    /// Several known procedures match the name.
    Ambiguous { procedure: String },
    /// The call gives another number of arguments than the procedure has parameters.
    ArgumentCount {
        procedure: String,
        expected: usize,
        given: usize,
    },
    /// An argument (1-based) is a subquery, or an `OUT`/`INOUT` argument is not a variable.
    ComplexArgument { procedure: String, position: usize },
    /// The procedure is already being inlined (recursion) or the chain is too deep.
    TooDeep { procedure: String },
}

impl CallNotInlined {
    /// The procedure named by the call, when one was read.
    pub fn procedure(&self) -> Option<&str> {
        match self {
            CallNotInlined::NotACall => None,
            CallNotInlined::Unknown { procedure }
            | CallNotInlined::Ambiguous { procedure }
            | CallNotInlined::ArgumentCount { procedure, .. }
            | CallNotInlined::ComplexArgument { procedure, .. }
            | CallNotInlined::TooDeep { procedure } => Some(procedure),
        }
    }
}

impl fmt::Display for CallNotInlined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallNotInlined::NotACall => write!(f, "the statement is not read as CALL name(...)"),
            CallNotInlined::Unknown { procedure } => write!(
                f,
                "{procedure} is not defined in the script, the other loaded scripts or the procedures supplied"
            ),
            CallNotInlined::Ambiguous { procedure } => {
                write!(f, "{procedure} matches more than one known procedure")
            }
            CallNotInlined::ArgumentCount {
                procedure,
                expected,
                given,
            } => write!(
                f,
                "{procedure} takes {expected} argument(s) and the call gives {given}"
            ),
            CallNotInlined::ComplexArgument {
                procedure,
                position,
            } => write!(
                f,
                "argument {position} of the call to {procedure} is not a simple value (a subquery, or an OUT argument that is not a variable)"
            ),
            CallNotInlined::TooDeep { procedure } => write!(
                f,
                "{procedure} is recursive or nested more than {} calls deep",
                kumosql_sql::scripts::MAX_PROCEDURE_DEPTH
            ),
        }
    }
}

/// A `CALL` read as the block it stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InlinedCall {
    /// The definition's name as written.
    pub procedure: String,
    /// The parameter `DECLARE`s, each on its own line, then the body block and `;`. A script of
    /// its own; wrap it in `BEGIN ... END` to put it in place of the call.
    pub script: String,
}

impl InlinedCall {
    /// The call as one `BEGIN ... END` block (no trailing semicolon).
    pub fn block(&self) -> String {
        format!("BEGIN\n{}\nEND", self.script)
    }
}

/// Stored procedures that `CALL`s may be inlined from. Later definitions of one name replace
/// earlier ones (`CREATE OR REPLACE`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcedureSet {
    procedures: Vec<ProcedureDefinition>,
}

fn norm_parts(name: &str) -> Vec<String> {
    name.replace('`', "")
        .split('.')
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .collect()
}

fn qualify(mut parts: Vec<String>, project: &str, dataset: &str) -> Vec<String> {
    if parts.len() == 1 && !dataset.is_empty() {
        parts.insert(0, dataset.to_lowercase());
    }
    if parts.len() == 2 && !project.is_empty() {
        parts.insert(0, project.to_lowercase());
    }
    parts
}

fn ends_with(long: &[String], short: &[String]) -> bool {
    !short.is_empty() && long.len() >= short.len() && long[long.len() - short.len()..] == *short
}

fn walk<'n>(nodes: &'n [ScriptNode], out: &mut Vec<&'n ScriptNode>) {
    for node in nodes {
        out.push(node);
        for branch in &node.branches {
            walk(branch, out);
        }
    }
}

fn is_punct(tok: &Tok, text: &str) -> bool {
    tok.kind == TokKind::Punct && tok.text == text
}

/// The parameters of a procedure's parameter text (`(day DATE, OUT n INT64)`).
fn parameters(text: &str) -> Vec<ProcedureParam> {
    let toks = lex(text);
    // the list is the first parenthesised group
    let Some(open) = toks.iter().position(|t| is_punct(t, "(")) else {
        return Vec::new();
    };
    let mut depth = 0i32;
    let mut close = None;
    for (index, tok) in toks.iter().enumerate().skip(open) {
        if is_punct(tok, "(") {
            depth += 1;
        } else if is_punct(tok, ")") {
            depth -= 1;
            if depth == 0 {
                close = Some(index);
                break;
            }
        }
    }
    let Some(close) = close else {
        return Vec::new();
    };
    let mut groups: Vec<Vec<&Tok>> = vec![Vec::new()];
    let (mut round, mut angle) = (0i32, 0i32);
    for tok in &toks[open + 1..close] {
        match tok.text.as_str() {
            "(" if tok.kind == TokKind::Punct => round += 1,
            ")" if tok.kind == TokKind::Punct => round -= 1,
            "<" if tok.kind == TokKind::Punct => angle += 1,
            ">" if tok.kind == TokKind::Punct => angle -= 1,
            "," if tok.kind == TokKind::Punct && round == 0 && angle <= 0 => {
                groups.push(Vec::new());
                continue;
            }
            _ => {}
        }
        groups.last_mut().expect("one group").push(tok);
    }
    let mut found = Vec::new();
    for group in groups {
        let mut rest: &[&Tok] = &group;
        let mut mode = "IN".to_string();
        if let Some(first) = rest.first() {
            if first.kind == TokKind::Word && ["IN", "OUT", "INOUT"].contains(&first.up().as_str())
            {
                mode = first.up();
                rest = &rest[1..];
            }
        }
        let Some(name) = rest.first() else {
            continue;
        };
        let data_type = match (rest.get(1), rest.last()) {
            (Some(first), Some(last)) => text[first.start..last.end].trim().to_string(),
            _ => String::new(),
        };
        found.push(ProcedureParam {
            name: name.text.clone(),
            mode,
            data_type,
        });
    }
    found
}

/// The `BEGIN ... END` body of a procedure node.
fn body_of(text: &str, node: &ScriptNode) -> Option<String> {
    let end = node.end.min(text.len());
    let span = text.get(node.start..end)?;
    let mut depth = 0i32;
    for tok in lex(span) {
        if is_punct(&tok, "(") {
            depth += 1;
        } else if is_punct(&tok, ")") {
            depth -= 1;
        } else if depth == 0 && tok.up() == "BEGIN" {
            return Some(
                span[tok.start..]
                    .trim_end()
                    .trim_end_matches(';')
                    .to_string(),
            );
        }
    }
    None
}

/// The arguments of a call's argument text, split at top-level commas.
fn arguments(text: &str) -> Vec<String> {
    let toks = lex(text);
    if toks.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for tok in &toks {
        if tok.kind == TokKind::Punct && ["(", "[", "{"].contains(&tok.text.as_str()) {
            depth += 1;
        } else if tok.kind == TokKind::Punct && [")", "]", "}"].contains(&tok.text.as_str()) {
            depth -= 1;
        } else if is_punct(tok, ",") && depth == 0 {
            found.push(text[start..tok.start].trim().to_string());
            start = tok.end;
        }
    }
    found.push(text[start..].trim().to_string());
    found
}

/// `(procedure name, argument text)` of a `CALL name(...)` statement.
pub(crate) fn call_parts(statement: &str) -> Option<(String, String)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?is)^\s*CALL\s+((?:`[^`]+`|[\w.\-]+)+)\s*\((.*)\)\s*;?\s*$")
            .expect("valid regex")
    });
    let caps = re.captures(statement)?;
    Some((caps[1].replace('`', ""), caps[2].to_string()))
}

fn simple_argument(argument: &str) -> bool {
    !argument.is_empty()
        && !lex(argument)
            .iter()
            .any(|t| matches!(t.up().as_str(), "SELECT" | "WITH"))
}

fn variable(argument: &str) -> bool {
    let toks = lex(argument);
    toks.len() == 1 && matches!(toks[0].kind, TokKind::Word | TokKind::Quoted)
}

impl ProcedureSet {
    pub fn new() -> Self {
        ProcedureSet::default()
    }

    /// The procedures defined in `texts` (scripts or `CREATE PROCEDURE` statements).
    pub fn from_sql<'t>(texts: impl IntoIterator<Item = &'t str>) -> Self {
        let mut set = ProcedureSet::new();
        for text in texts {
            set.add_sql(text);
        }
        set
    }

    /// Add the procedures `text` defines; returns how many were read. A procedure whose body is
    /// not SQL (`LANGUAGE ...`) or that has no `BEGIN ... END` is not read.
    pub fn add_sql(&mut self, text: &str) -> usize {
        if !text.to_ascii_lowercase().contains("procedure") {
            return 0;
        }
        let tree = script_tree(text);
        let mut nodes = Vec::new();
        walk(&tree, &mut nodes);
        let mut added = 0;
        for node in nodes {
            if node.kind != NodeKind::Procedure || node.name.is_empty() {
                continue;
            }
            let Some(body) = body_of(text, node) else {
                continue;
            };
            self.add(ProcedureDefinition {
                name: node.name.clone(),
                params: parameters(&node.params),
                body,
            });
            added += 1;
        }
        added
    }

    /// Add one definition; one with the same name (case aside) is replaced.
    pub fn add(&mut self, definition: ProcedureDefinition) {
        let key = norm_parts(&definition.name);
        self.procedures.retain(|p| norm_parts(&p.name) != key);
        self.procedures.push(definition);
    }

    /// `self` with the definitions of `other` whose names `self` does not define.
    pub fn with_fallback(&self, other: &ProcedureSet) -> ProcedureSet {
        let mut out = self.clone();
        for definition in &other.procedures {
            let key = norm_parts(&definition.name);
            if !out.procedures.iter().any(|p| norm_parts(&p.name) == key) {
                out.procedures.push(definition.clone());
            }
        }
        out
    }

    pub fn len(&self) -> usize {
        self.procedures.len()
    }

    pub fn is_empty(&self) -> bool {
        self.procedures.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &ProcedureDefinition> {
        self.procedures.iter()
    }

    /// The definition `name` calls, unqualified parts completed by `project` and `dataset`.
    /// The first definition whose name matches exactly wins; otherwise the one whose name ends the
    /// same way, when only one does.
    pub fn find(
        &self,
        name: &str,
        project: &str,
        dataset: &str,
    ) -> Result<&ProcedureDefinition, CallNotInlined> {
        let raw = norm_parts(name);
        let wanted = qualify(raw.clone(), project, dataset);
        let exact: Vec<&ProcedureDefinition> = self
            .procedures
            .iter()
            .filter(|p| qualify(norm_parts(&p.name), project, dataset) == wanted)
            .collect();
        // several spellings may name one procedure; the first added (the calling script's own) wins
        if let Some(first) = exact.first() {
            return Ok(first);
        }
        let close: Vec<&ProcedureDefinition> = self
            .procedures
            .iter()
            .filter(|p| {
                let parts = norm_parts(&p.name);
                ends_with(&parts, &raw) || ends_with(&raw, &parts)
            })
            .collect();
        match close.as_slice() {
            [one] => Ok(one),
            [] => Err(CallNotInlined::Unknown {
                procedure: name.to_string(),
            }),
            _ => Err(CallNotInlined::Ambiguous {
                procedure: name.to_string(),
            }),
        }
    }

    /// `statement`, a `CALL`, as the block it stands for: see the module documentation.
    pub fn inline_call(
        &self,
        statement: &str,
        project: &str,
        dataset: &str,
    ) -> Result<InlinedCall, CallNotInlined> {
        let (name, argument_text) = call_parts(statement).ok_or(CallNotInlined::NotACall)?;
        let definition = self.find(&name, project, dataset)?;
        let given = arguments(&argument_text);
        if given.len() != definition.params.len() {
            return Err(CallNotInlined::ArgumentCount {
                procedure: definition.name.clone(),
                expected: definition.params.len(),
                given: given.len(),
            });
        }
        let mut lines = Vec::new();
        for (position, (param, argument)) in definition.params.iter().zip(&given).enumerate() {
            let out = param.mode == "OUT";
            let simple = if param.mode == "IN" {
                simple_argument(argument)
            } else {
                variable(argument)
            };
            if !simple {
                return Err(CallNotInlined::ComplexArgument {
                    procedure: definition.name.clone(),
                    position: position + 1,
                });
            }
            let typed = if param.data_type.is_empty() {
                String::new()
            } else {
                format!(" {}", param.data_type)
            };
            lines.push(match (out, typed.is_empty()) {
                (true, false) => format!("DECLARE {}{typed};", param.name),
                (true, true) => format!("DECLARE {} DEFAULT NULL;", param.name),
                (false, _) => format!("DECLARE {}{typed} DEFAULT {argument};", param.name),
            });
        }
        lines.push(format!("{};", definition.body));
        Ok(InlinedCall {
            procedure: definition.name.clone(),
            script: lines.join("\n"),
        })
    }
}

/// `text` on one line per line of `like`: comments dropped, the gaps between tokens closed to one
/// space, and newlines added at the end so it spans as many lines as `like`.
pub(crate) fn fit_lines(text: &str, like: &str) -> String {
    let mut out = String::new();
    let mut previous: Option<usize> = None;
    for tok in lex(text) {
        if let Some(end) = previous {
            if tok.start > end {
                out.push(' ');
            }
        }
        out.push_str(&tok.text);
        previous = Some(tok.end);
    }
    let wanted = like.matches('\n').count();
    let have = out.matches('\n').count();
    for _ in have..wanted {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFINITION: &str = "CREATE OR REPLACE PROCEDURE `p.ops.load`(day DATE, IN n INT64, OUT done STRUCT<a INT64, b STRING>)\nOPTIONS (description = 'x')\nBEGIN\n  CREATE OR REPLACE TABLE ops.a AS SELECT id FROM raw.orders WHERE dt = day;\nEND;";

    #[test]
    fn parameters_keep_modes_and_types() {
        let set = ProcedureSet::from_sql([DEFINITION]);
        let definition = set.iter().next().expect("one");
        assert_eq!(definition.name, "p.ops.load");
        let shown: Vec<(&str, &str, &str)> = definition
            .params
            .iter()
            .map(|p| (p.name.as_str(), p.mode.as_str(), p.data_type.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("day", "IN", "DATE"),
                ("n", "IN", "INT64"),
                ("done", "OUT", "STRUCT<a INT64, b STRING>")
            ]
        );
        assert!(definition.body.starts_with("BEGIN"), "{}", definition.body);
        assert!(definition.body.ends_with("END"), "{}", definition.body);
    }

    #[test]
    fn a_simple_call_is_inlined() {
        let set = ProcedureSet::from_sql([DEFINITION]);
        let inlined = set
            .inline_call("CALL ops.load(DATE '2024-01-01', 3 + 1, flag)", "p", "ops")
            .expect("inlined");
        assert!(inlined
            .script
            .starts_with("DECLARE day DATE DEFAULT DATE '2024-01-01';\nDECLARE n INT64 DEFAULT 3 + 1;\nDECLARE done STRUCT<a INT64, b STRING>;\nBEGIN"));
        // a bare name resolves through the default dataset
        assert!(set
            .inline_call("CALL load('2024-01-01', 1, x)", "p", "ops")
            .is_ok());
    }

    #[test]
    fn calls_that_are_not_simple_are_left() {
        let set = ProcedureSet::from_sql([DEFINITION]);
        assert!(matches!(
            set.inline_call("CALL ops.load('2024-01-01', 1)", "", ""),
            Err(CallNotInlined::ArgumentCount {
                expected: 3,
                given: 2,
                ..
            })
        ));
        assert!(matches!(
            set.inline_call("CALL ops.load((SELECT MAX(d) FROM t), 1, x)", "", ""),
            Err(CallNotInlined::ComplexArgument { position: 1, .. })
        ));
        assert!(matches!(
            set.inline_call("CALL ops.load('2024-01-01', 1, 'x')", "", ""),
            Err(CallNotInlined::ComplexArgument { position: 3, .. })
        ));
        assert!(matches!(
            set.inline_call("CALL other.load()", "", ""),
            Err(CallNotInlined::Unknown { .. })
        ));
        assert_eq!(
            set.inline_call("SELECT 1", "", ""),
            Err(CallNotInlined::NotACall)
        );
    }

    #[test]
    fn redefinitions_replace_and_fallbacks_do_not() {
        let mut set = ProcedureSet::from_sql(["CREATE PROCEDURE a.p() BEGIN SELECT 1; END"]);
        set.add_sql("CREATE OR REPLACE PROCEDURE A.P() BEGIN SELECT 2; END");
        assert_eq!(set.len(), 1);
        assert!(set.iter().next().expect("one").body.contains("SELECT 2"));
        let other = ProcedureSet::from_sql([
            "CREATE PROCEDURE a.p() BEGIN SELECT 3; END",
            "CREATE PROCEDURE b.p() BEGIN SELECT 4; END",
        ]);
        let merged = set.with_fallback(&other);
        assert_eq!(merged.len(), 2);
        assert!(merged
            .find("a.p", "", "")
            .expect("found")
            .body
            .contains("SELECT 2"));
        assert!(matches!(
            merged.find("p", "", ""),
            Err(CallNotInlined::Ambiguous { .. })
        ));
        // a short spelling in the script and a qualified one supplied name one procedure: the
        // script's own (added first) wins
        let own = ProcedureSet::from_sql(["CREATE PROCEDURE load() BEGIN SELECT 'own'; END"]);
        let supplied = ProcedureSet::from_sql(["CREATE PROCEDURE d.load() BEGIN SELECT 'x'; END"]);
        let known = own.with_fallback(&supplied);
        assert_eq!(known.len(), 2);
        for call in ["load", "d.load", "p.d.load"] {
            assert!(known
                .find(call, "p", "d")
                .expect("found")
                .body
                .contains("'own'"));
        }
    }

    #[test]
    fn fitted_text_keeps_the_line_count() {
        let out = fit_lines(
            "BEGIN\n  SELECT a.b -- note\n  FROM t;\nEND",
            "CALL x(\n1\n)",
        );
        assert_eq!(out, "BEGIN SELECT a.b FROM t; END\n\n");
    }
}
