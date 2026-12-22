//! One canonical spelling of a meaning text on both sides, Malloy expressions as meanings, and
//! meanings written back as Malloy and SQL.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use kumosql_pipeline::sqlutil;
use kumosql_pipeline::table_profile::{meaning_text, meaning_tree};
use kumosql_pipeline::{Pipeline, SchemaFile};
use kumosql_sql::ast::{BinaryOperator, Expr, FunctionArg, Ident, Literal, UnaryOperator};
use kumosql_sql::printer::expr_to_sql;
use regex::Regex;

use crate::metrics::predicate::clauses_of;

/// Deepest expression followed.
const MAX_DEPTH: usize = 32;

/// Column names and types of warehouse tables, by lower-cased table key.
pub(super) struct Types {
    tables: BTreeMap<String, BTreeMap<String, String>>,
}

impl Types {
    pub fn new(pipeline: &Pipeline, schema: Option<&SchemaFile>) -> Self {
        let mut tables: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let project = pipeline.source_schema.clone();
        let given = schema.map(SchemaFile::to_source_schema);
        for (table, columns) in project.into_iter().chain(given.into_iter().flatten()) {
            let entry = tables.entry(table.to_ascii_lowercase()).or_default();
            for (name, kind) in columns {
                entry.insert(name.to_ascii_lowercase(), kind.to_ascii_uppercase());
            }
        }
        Types { tables }
    }

    pub fn columns(&self, table: &str) -> Vec<String> {
        self.tables
            .get(table)
            .map(|c| c.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// The type of a column meaning (`col:<table>.<column>`).
    pub fn of(&self, meaning: &str) -> Option<&str> {
        let (table, column) = split_column(meaning)?;
        self.tables.get(table)?.get(column).map(String::as_str)
    }
}

/// `col:proj.raw.orders.amount` as `(proj.raw.orders, amount)`.
pub(super) fn split_column(meaning: &str) -> Option<(&str, &str)> {
    meaning.strip_prefix("col:")?.rsplit_once('.')
}

fn column_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"col:[A-Za-z0-9_\-]+(?:\.[A-Za-z0-9_\-]+)+").expect("regex"))
}

/// Every `(table, column)` a meaning text reads, lower-cased.
pub(super) fn columns_of(text: &str) -> BTreeSet<(String, String)> {
    column_regex()
        .find_iter(text)
        .filter_map(|m| {
            let lower = m.as_str().to_ascii_lowercase();
            split_column(&lower).map(|(t, c)| (t.to_string(), c.to_string()))
        })
        .collect()
}

/// The index of a `meaning_tree` stand-in identifier.
fn stand_in(e: &Expr) -> Option<usize> {
    match e {
        Expr::Identifier(id) => id.value.strip_prefix("__kumo_m")?.parse().ok(),
        _ => None,
    }
}

/// A meaning text in the one spelling both sides share: lower-case columns, upper-case function
/// names, `CAST(x AS DATE)` as `DATE(x)` and `DATE(x)` of a `DATE` column as the column.
pub(super) fn canonical(text: &str, types: &Types) -> String {
    if text.starts_with("opaque:") || text.starts_with("const:") {
        return text.to_string();
    }
    let lowered = column_regex()
        .replace_all(text, |c: &regex::Captures<'_>| {
            format!("col:{}", c[0][4..].to_ascii_lowercase())
        })
        .into_owned();
    let Some((mut tree, tokens)) = meaning_tree(&lowered) else {
        return lowered;
    };
    sqlutil::transform_bottom_up(&mut tree, &mut |e| {
        let replacement = match e {
            Expr::Cast {
                expr, safe: false, ..
            } => {
                let inner = expr.clone();
                let printed = expr_to_sql(e);
                printed
                    .ends_with(" AS DATE)")
                    .then(|| Expr::function("DATE", vec![*inner]))
            }
            _ => None,
        };
        if let Some(new) = replacement {
            *e = new;
        }
        if let Expr::Function(f) = e {
            f.no_parens = false;
            for part in &mut f.name.0 {
                part.value = part.value.to_ascii_uppercase();
            }
        }
        let identity = match e {
            Expr::Function(f) if f.upper_name() == "DATE" => match f.args.as_slice() {
                [FunctionArg::Expr(arg)] => stand_in(arg)
                    .and_then(|i| tokens.get(i))
                    .is_some_and(|t| types.of(t) == Some("DATE"))
                    .then(|| arg.clone()),
                _ => None,
            },
            _ => None,
        };
        if let Some(inner) = identity {
            *e = inner;
        }
    });
    meaning_text(&tree, &tokens)
}

/// The conjuncts of conditions, each as the set of its canonical literals.
pub(super) fn clause_sets<'a>(
    predicates: impl IntoIterator<Item = &'a str>,
    types: &Types,
) -> Vec<BTreeSet<String>> {
    let mut out = Vec::new();
    for predicate in predicates {
        for clause in clauses_of(&canonical(predicate, types)) {
            if clause.text == "TRUE" {
                continue;
            }
            let set: BTreeSet<String> = if clause.literals.is_empty() {
                std::iter::once(clause.text.clone()).collect()
            } else {
                clause
                    .literals
                    .iter()
                    .map(|l| meaning_text(l, &clause.tokens))
                    .collect()
            };
            out.push(set);
        }
    }
    out
}

/// Whether some conjunct of `have` implies `want`: every one of its alternatives is one of
/// `want`'s.
pub(super) fn implied(have: &[BTreeSet<String>], want: &BTreeSet<String>) -> bool {
    have.iter().any(|h| h.is_subset(want))
}

pub(super) fn clause_text(clause: &BTreeSet<String>) -> String {
    clause.iter().cloned().collect::<Vec<_>>().join(" OR ")
}

// ------------------------------------------------------------------ Malloy to meaning

fn cast_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b([A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)*)::(date|timestamp|string)\b",
        )
        .expect("regex")
    })
}

/// The meaning of a Malloy scalar expression, `None` when a part of it is not read. `resolve`
/// gives the meaning of a field it names.
pub(super) fn malloy_scalar(
    expression: &str,
    resolve: &mut dyn FnMut(&str) -> Option<String>,
    types: &Types,
) -> Option<String> {
    if expression.contains(['~', '?', '{', '|', '@']) {
        return None;
    }
    let rewritten = cast_regex()
        .replace_all(expression, |c: &regex::Captures<'_>| {
            match c[2].to_ascii_lowercase().as_str() {
                "date" => format!("DATE({})", &c[1]),
                "timestamp" => format!("TIMESTAMP({})", &c[1]),
                _ => format!("CAST({} AS STRING)", &c[1]),
            }
        })
        .into_owned();
    if rewritten.contains("::") {
        return None;
    }
    let parsed = kumosql_sql::parse_expr(&rewritten).ok()?;
    let mut meanings = Vec::new();
    let lowered = lower_scalar(parsed, resolve, &mut meanings, 0)?;
    let mut rendered = expr_to_sql(&lowered);
    for (index, meaning) in meanings.iter().enumerate().rev() {
        rendered = rendered.replace(&format!("kumo_field_{index}"), meaning);
    }
    Some(canonical(&rendered, types))
}

fn lower_scalar(
    expr: Expr,
    resolve: &mut dyn FnMut(&str) -> Option<String>,
    meanings: &mut Vec<String>,
    depth: usize,
) -> Option<Expr> {
    if depth > MAX_DEPTH {
        return None;
    }
    let mut named = |written: &str, meanings: &mut Vec<String>| {
        let meaning = resolve(written)?;
        let wrapped = if meaning.contains(' ') && !meaning.contains('(') {
            format!("({meaning})")
        } else {
            meaning
        };
        meanings.push(wrapped);
        Some(Expr::Identifier(Ident::new(format!(
            "kumo_field_{}",
            meanings.len() - 1
        ))))
    };
    Some(match expr {
        Expr::Identifier(id) => named(&id.value, meanings)?,
        Expr::CompoundIdentifier(parts) => {
            let written = parts
                .iter()
                .map(|p| p.value.as_str())
                .collect::<Vec<_>>()
                .join(".");
            named(&written, meanings)?
        }
        Expr::Literal(l) => Expr::Literal(l),
        Expr::Nested(inner) => Expr::Nested(Box::new(lower_scalar(
            *inner,
            resolve,
            meanings,
            depth + 1,
        )?)),
        Expr::BinaryOp { left, op, right } => {
            if op == BinaryOperator::NotEq {
                return None;
            }
            let left = lower_scalar(*left, resolve, meanings, depth + 1)?;
            let right = lower_scalar(*right, resolve, meanings, depth + 1)?;
            Expr::binary(left, op, right)
        }
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: Box::new(lower_scalar(*expr, resolve, meanings, depth + 1)?),
        },
        Expr::Cast {
            expr,
            data_type,
            safe,
            format,
            time_zone,
        } => Expr::Cast {
            expr: Box::new(lower_scalar(*expr, resolve, meanings, depth + 1)?),
            data_type,
            safe,
            format,
            time_zone,
        },
        Expr::Function(mut f) => {
            const SCALAR: [&str; 14] = [
                "DATE",
                "TIMESTAMP",
                "UPPER",
                "LOWER",
                "COALESCE",
                "IFNULL",
                "CONCAT",
                "SUBSTR",
                "TRIM",
                "LENGTH",
                "ROUND",
                "ABS",
                "FLOOR",
                "CEIL",
            ];
            if !SCALAR.contains(&f.upper_name().as_str()) || f.over.is_some() || f.distinct {
                return None;
            }
            for arg in &mut f.args {
                let FunctionArg::Expr(inner) = arg else {
                    return None;
                };
                let value = std::mem::replace(inner, Expr::Literal(Literal::Null));
                *inner = lower_scalar(value, resolve, meanings, depth + 1)?;
            }
            Expr::Function(f)
        }
        _ => return None,
    })
}

// ------------------------------------------------------------------ meaning to Malloy

/// Words that need backticks as Malloy names.
const RESERVED: &[&str] = &[
    "all",
    "and",
    "as",
    "avg",
    "boolean",
    "by",
    "case",
    "cast",
    "count",
    "date",
    "day",
    "dimension",
    "else",
    "end",
    "exclude",
    "export",
    "extend",
    "false",
    "for",
    "from",
    "having",
    "hour",
    "import",
    "in",
    "index",
    "is",
    "join",
    "like",
    "limit",
    "max",
    "measure",
    "min",
    "minute",
    "month",
    "nest",
    "not",
    "now",
    "null",
    "number",
    "on",
    "or",
    "order_by",
    "pick",
    "primary_key",
    "quarter",
    "query",
    "run",
    "second",
    "select",
    "source",
    "string",
    "sum",
    "table",
    "then",
    "timestamp",
    "timezone",
    "to",
    "top",
    "true",
    "view",
    "week",
    "when",
    "where",
    "with",
    "year",
];

/// `name` as written in Malloy.
pub(super) fn quote(name: &str) -> String {
    let mut chars = name.chars();
    let plain = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain && !RESERVED.contains(&name.to_ascii_lowercase().as_str()) {
        name.to_string()
    } else {
        format!("`{}`", name.replace('`', ""))
    }
}

/// A meaning text (a value or a condition over source columns) as Malloy, `None` when a part of
/// it cannot be written. `field` gives the Malloy path of a column meaning.
pub(super) fn to_malloy(
    text: &str,
    field: &dyn Fn(&str) -> Option<String>,
    types: &Types,
) -> Option<String> {
    if text.starts_with("opaque:") {
        return None;
    }
    let text = text.strip_prefix("const:").unwrap_or(text);
    let (tree, tokens) = meaning_tree(text)?;
    Writer {
        tokens: &tokens,
        field,
        types,
    }
    .write(&tree, 0)
}

struct Writer<'a> {
    tokens: &'a [String],
    field: &'a dyn Fn(&str) -> Option<String>,
    types: &'a Types,
}

impl Writer<'_> {
    fn column_type(&self, e: &Expr) -> Option<&str> {
        let token = self.tokens.get(stand_in(e.unnested())?)?;
        self.types.of(token)
    }

    /// The right side of a comparison with `left`: a date literal against a date column.
    fn compared(&self, left: &Expr, right: &Expr, depth: usize) -> Option<String> {
        static DATE: OnceLock<Regex> = OnceLock::new();
        let date = DATE.get_or_init(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("a date pattern"));
        if let Expr::Literal(Literal::String(s)) = right.unnested() {
            if date.is_match(&s.value)
                && self
                    .column_type(left)
                    .is_some_and(|t| t == "DATE" || t.starts_with("TIMESTAMP"))
            {
                return Some(format!("@{}", s.value));
            }
        }
        self.write(right, depth)
    }

    fn write(&self, e: &Expr, depth: usize) -> Option<String> {
        if depth > MAX_DEPTH {
            return None;
        }
        let d = depth + 1;
        if let Some(i) = stand_in(e) {
            return (self.field)(self.tokens.get(i)?);
        }
        Some(match e {
            Expr::Nested(inner) => format!("({})", self.write(inner, d)?),
            Expr::Literal(Literal::Null) => "null".to_string(),
            Expr::Literal(Literal::Bool(b)) => b.to_string(),
            Expr::Literal(Literal::Int(n)) => n.to_string(),
            Expr::Literal(Literal::Float(n)) => n.to_string(),
            Expr::Literal(Literal::String(s)) => {
                format!("'{}'", s.value.replace('\\', "\\\\").replace('\'', "\\'"))
            }
            Expr::Literal(Literal::Date(s)) => format!("@{s}"),
            Expr::BinaryOp { left, op, right } => {
                let l = self.write(left, d)?;
                let r = self.compared(left, right, d)?;
                match op {
                    BinaryOperator::And => format!("{l} and {r}"),
                    BinaryOperator::Or => format!("({l} or {r})"),
                    BinaryOperator::Eq => format!("{l} = {r}"),
                    BinaryOperator::Gt => format!("{l} > {r}"),
                    BinaryOperator::GtEq => format!("{l} >= {r}"),
                    BinaryOperator::Lt => format!("{l} < {r}"),
                    BinaryOperator::LtEq => format!("{l} <= {r}"),
                    // Malloy's `!=` keeps NULL rows; SQL's drops them.
                    BinaryOperator::NotEq => {
                        let mut out = format!("{l} != {r} and {l} is not null");
                        if !matches!(right.unnested(), Expr::Literal(_)) {
                            out.push_str(&format!(" and {r} is not null"));
                        }
                        out
                    }
                    BinaryOperator::Plus => format!("{l} + {r}"),
                    BinaryOperator::Minus => format!("{l} - {r}"),
                    BinaryOperator::Multiply => format!("{l} * {r}"),
                    _ => return None,
                }
            }
            Expr::IsNull { expr, negated } => format!(
                "{} is {}null",
                self.write(expr, d)?,
                if *negated { "not " } else { "" }
            ),
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let x = self.write(expr, d)?;
                let values = list
                    .iter()
                    .map(|v| self.compared(expr, v, d))
                    .collect::<Option<Vec<_>>>()?
                    .join(" | ");
                if *negated {
                    format!("{x} != {values} and {x} is not null")
                } else {
                    format!("{x} = {values}")
                }
            }
            Expr::Like {
                expr,
                pattern,
                negated,
            } => {
                let x = self.write(expr, d)?;
                let p = self.write(pattern, d)?;
                if *negated {
                    format!("{x} !~ {p} and {x} is not null")
                } else {
                    format!("{x} ~ {p}")
                }
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => format!("-{}", self.write(expr, d)?),
            // only in a `having:`
            Expr::Function(f)
                if f.over.is_none()
                    && f.upper_name() == "COUNT"
                    && matches!(f.args.as_slice(), [FunctionArg::Wildcard]) =>
            {
                "count()".to_string()
            }
            Expr::Function(f) if f.over.is_none() && !f.distinct => {
                let args = f
                    .args
                    .iter()
                    .map(|a| match a {
                        FunctionArg::Expr(e) => Some(e),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                let name = f.upper_name();
                match (name.as_str(), args.as_slice()) {
                    ("SUM" | "AVG" | "MIN" | "MAX", [x]) => {
                        let value = self.write(x, d)?;
                        format!("{}({value})", name.to_ascii_lowercase())
                    }
                    ("DATE", [x]) => format!("{}::date", self.write(x, d)?),
                    ("LOWER" | "UPPER" | "COALESCE" | "CONCAT" | "LENGTH" | "ABS" | "ROUND", _) => {
                        let written = args
                            .iter()
                            .map(|a| self.write(a, d))
                            .collect::<Option<Vec<_>>>()?;
                        format!("{}({})", name.to_ascii_lowercase(), written.join(", "))
                    }
                    _ => return None,
                }
            }
            _ => return None,
        })
    }
}

/// A meaning as SQL over the columns of `table`; columns of other tables keep their table name.
pub(super) fn to_sql(text: &str, table: Option<&str>) -> String {
    column_regex()
        .replace_all(text, |c: &regex::Captures<'_>| {
            let lower = c[0].to_ascii_lowercase();
            match split_column(&lower) {
                Some((t, column)) if Some(t) == table => column.to_string(),
                Some((t, column)) => {
                    format!("{}.{column}", t.rsplit('.').next().unwrap_or(t))
                }
                None => c[0].to_string(),
            }
        })
        .into_owned()
}
