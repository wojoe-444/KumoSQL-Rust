//! Find where a SQL expression, such as a CASE ladder, is computed across a project.
//!
//! An [`ExpressionIndex`] holds, for every model the project could read, a fingerprint of each
//! computation inside its select expressions, join conditions, WHERE, HAVING, QUALIFY and GROUP BY
//! clauses (and every sub-expression of those, such as a CASE inside `COALESCE(...)`). It is built
//! once from the parsed trees the pipeline already holds and then answers any number of questions.
//!
//! Normalization (every step keeps the meaning):
//!
//! * qualifiers that name a source of the query (`o.code`) are dropped; aliases and case do not
//!   matter;
//! * `CASE x WHEN 'A' THEN 1` is `CASE WHEN x = 'A' THEN 1`, a missing `ELSE` is `ELSE NULL`,
//!   redundant parentheses go, comparisons, `AND` / `OR` chains and `IN` lists are ordered;
//! * a ladder whose branches all compare one expression with constants (`x = 'A'`,
//!   `x IN ('A', 'B')`, `x IS NULL`) cannot have two true branches, so its branch order does not
//!   matter: it becomes a mapping from each constant to its result. Any other ladder keeps its
//!   order, because the first true branch wins.
//!
//! Copies are grouped into *variants*: the same ladder (the same set of branch conditions) with
//! different results, default or order, or the same expression with different literals. A
//! ladder with some of the branches of yours, or with more, is reported separately (`partial`,
//! `extends`, `overlap`) and never as equal.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

use kumosql_pipeline::{Model, ModelKind, Pipeline};
use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use regex::Regex;
use serde_json::{json, Value};

use crate::sqlutil::{self, digest16, select_sites, SelectSite, Vars};

/// An expression smaller than this many nodes is not a computation worth searching for.
pub const MIN_NODES: usize = 3;
/// Text kept per indexed computation; larger ones are matched by hash only.
pub const MAX_TEXT: usize = 6000;
/// Version of the saved form of the index.
pub const FORMAT: &str = "expression-index-1";
/// The most ladder branches compared one by one.
pub const MAX_BRANCHES: usize = 400;

/// The text is not an expression this search can use; the message says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ExpressionError(pub String);

// ------------------------------------------------------------------ normalization

fn clause_sql(e: &Expr) -> String {
    expr_to_sql(e)
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"__sqlx_token_(\d+)__").expect("valid regex"))
}

/// The hash [`build_untangle_index`] records for `expr`, a whole expression of a query whose
/// sources are `sources`.
pub(crate) fn computation_hash(
    expr: &Expr,
    sources: &BTreeSet<String>,
    masked: &[String],
) -> String {
    let canon = canonical_root(expr, &|name, _| sources.contains(name));
    let top = match &canon {
        Expr::Nested(inner) => inner,
        other => other,
    };
    digest16(&resolve_tokens(&clause_sql(top), masked))
}

/// The Dataform expressions behind the loader's placeholders.
fn resolve_tokens(text: &str, masked: &[String]) -> String {
    if !text.contains("__sqlx_token_") {
        return text.to_string();
    }
    token_re()
        .replace_all(text, |c: &regex::Captures| {
            let n: usize = c[1].parse().unwrap_or(usize::MAX);
            format!("${{{}}}", masked.get(n).map(String::as_str).unwrap_or("?"))
        })
        .into_owned()
}

/// Drop the leading qualifier of a column when it names a source (`o.code` is `code`).
fn strip_qualifiers(e: &mut Expr, is_source: &dyn Fn(&str, usize) -> bool) {
    sqlutil::transform_bottom_up(e, &mut |x| {
        if let Expr::CompoundIdentifier(parts) = x {
            if parts.len() >= 2 && is_source(&parts[0].value.to_lowercase(), parts.len() - 1) {
                parts.remove(0);
                if parts.len() == 1 {
                    *x = Expr::Identifier(parts[0].clone());
                }
            }
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parent {
    Root,
    Binary,
    Unary,
    Container,
    Other,
}

fn is_operator(e: &Expr) -> bool {
    matches!(
        e,
        Expr::BinaryOp { .. }
            | Expr::UnaryOp { .. }
            | Expr::IsNull { .. }
            | Expr::IsBool { .. }
            | Expr::IsDistinctFrom { .. }
            | Expr::InList { .. }
            | Expr::InSubquery { .. }
            | Expr::InUnnest { .. }
            | Expr::Between { .. }
            | Expr::Like { .. }
            | Expr::LikeQuantified { .. }
            | Expr::Case { .. }
    )
}

fn parent_kind(e: &Expr) -> Parent {
    match e {
        Expr::BinaryOp { .. }
        | Expr::IsDistinctFrom { .. }
        | Expr::Like { .. }
        | Expr::IsNull { .. }
        | Expr::IsBool { .. } => Parent::Binary,
        Expr::UnaryOp { .. } => Parent::Unary,
        Expr::Function(_)
        | Expr::Case { .. }
        | Expr::Cast { .. }
        | Expr::Extract { .. }
        | Expr::Tuple(_)
        | Expr::Struct { .. }
        | Expr::Array { .. }
        | Expr::InList { .. } => Parent::Container,
        _ => Parent::Other,
    }
}

/// Parentheses that cannot change the meaning go, a simple CASE becomes a searched one, and an
/// `ELSE NULL` goes.
fn tidy(e: &mut Expr, parent: Parent) {
    while let Expr::Nested(inner) = e {
        let atomic = !is_operator(inner);
        let container = matches!(parent, Parent::Container | Parent::Root);
        if (atomic || container) && !matches!(parent, Parent::Binary | Parent::Unary) {
            let inner = (**inner).clone();
            *e = inner;
        } else {
            break;
        }
    }
    if let Expr::Case {
        operand,
        branches,
        else_result,
    } = e
    {
        if let Some(subject) = operand.take() {
            for b in branches.iter_mut() {
                let cond = std::mem::replace(&mut b.condition, Expr::null());
                b.condition = Expr::binary((*subject).clone(), BinaryOperator::Eq, cond);
            }
        }
        if matches!(else_result.as_deref(), Some(Expr::Literal(Literal::Null))) {
            *else_result = None;
        }
    }
    let me = parent_kind(e);
    for child in sqlutil::children_mut(e) {
        tidy(child, me);
    }
}

fn normalize_case(e: &mut Expr) {
    sqlutil::transform_bottom_up(e, &mut |x| match x {
        Expr::Identifier(i) if !i.quoted => i.value = i.value.to_lowercase(),
        Expr::CompoundIdentifier(parts) => {
            for p in parts.iter_mut().filter(|p| !p.quoted) {
                p.value = p.value.to_lowercase();
            }
        }
        Expr::FieldAccess { field, .. } if !field.quoted => {
            field.value = field.value.to_lowercase()
        }
        Expr::Function(f) => {
            for part in &mut f.name.0 {
                if !part.quoted {
                    part.value = part.value.to_ascii_uppercase();
                }
            }
        }
        Expr::Literal(Literal::String(s)) => {
            s.quote = kumosql_sql::token::QuoteStyle::Single;
            s.raw = false;
        }
        _ => {}
    });
}

/// A normalized copy of `node`.
pub fn canonical_root(node: &Expr, is_source: &dyn Fn(&str, usize) -> bool) -> Expr {
    let mut copy = node.clone();
    strip_qualifiers(&mut copy, is_source);
    tidy(&mut copy, Parent::Root);
    normalize_case(&mut copy);
    let vars = Vars::new();
    let mut prev = clause_sql(&copy);
    for _ in 0..6 {
        sqlutil::transform_bottom_up(&mut copy, &mut |x| sqlutil::canon_pass(x, &vars));
        let next = clause_sql(&copy);
        if next == prev {
            break;
        }
        prev = next;
    }
    tidy(&mut copy, Parent::Root);
    copy
}

/// sqlglot-like node count: a column is a column node plus its identifiers.
fn nodes_of(e: &Expr) -> usize {
    match e {
        Expr::Identifier(_) => 2,
        Expr::CompoundIdentifier(parts) => 1 + parts.len(),
        other => {
            1 + sqlutil::children(other)
                .into_iter()
                .map(nodes_of)
                .sum::<usize>()
        }
    }
}

fn is_indexed(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Function(_)
            | Expr::BinaryOp { .. }
            | Expr::UnaryOp { .. }
            | Expr::Case { .. }
            | Expr::Cast { .. }
            | Expr::Extract { .. }
            | Expr::IsNull { .. }
            | Expr::IsBool { .. }
            | Expr::IsDistinctFrom { .. }
            | Expr::InList { .. }
            | Expr::InUnnest { .. }
            | Expr::Between { .. }
            | Expr::Like { .. }
            | Expr::LikeQuantified { .. }
            | Expr::Subscript { .. }
            | Expr::FieldAccess { .. }
            | Expr::Struct { .. }
            | Expr::Array { .. }
    )
}

fn is_func_like(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Function(_)
            | Expr::Case { .. }
            | Expr::Cast { .. }
            | Expr::Extract { .. }
            | Expr::Struct { .. }
            | Expr::Array { .. }
    )
}

fn masked_copy(e: &Expr) -> Expr {
    let mut copy = e.clone();
    let root_literal = matches!(copy, Expr::Literal(_));
    if root_literal {
        return copy;
    }
    sqlutil::transform_bottom_up(&mut copy, &mut |x| {
        if matches!(x, Expr::Literal(l) if !matches!(l, Literal::Null)) {
            *x = Expr::Parameter(Parameter::Positional);
        }
    });
    copy
}

/// Every node of an expression in pre-order with its node count and raw AST node count
/// (`sqlutil::node_count`), computed in a single pass.
fn sized_nodes(e: &Expr) -> Vec<(&Expr, usize, usize)> {
    let mut out = Vec::new();
    fn walk<'e>(e: &'e Expr, out: &mut Vec<(&'e Expr, usize, usize)>) -> (usize, usize) {
        let index = out.len();
        out.push((e, 0, 0));
        let mut size = match e {
            Expr::Identifier(_) => 2,
            Expr::CompoundIdentifier(parts) => 1 + parts.len(),
            _ => 1,
        };
        let mut ast_nodes = 1;
        for child in sqlutil::children(e) {
            let (cs, ca) = walk(child, out);
            size += cs;
            ast_nodes += ca;
        }
        out[index].1 = size;
        out[index].2 = ast_nodes;
        (size, ast_nodes)
    }
    walk(e, &mut out);
    out
}

// --------------------------------------------------------------------- ladders

/// One branch of a normalized ladder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Branch {
    /// Normalized condition: what two ladders are matched by.
    pub cond: String,
    pub result: String,
    /// How an answer names the branch: the constant for a mapping, else the condition.
    pub show: String,
}

/// The branches of a normalized CASE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ladder {
    pub branches: Vec<Branch>,
    pub default: String,
    /// The compared expression when every branch compares it with constants.
    pub subject: Option<String>,
    pub signature: String,
}

impl Ladder {
    pub fn conditions(&self) -> BTreeSet<String> {
        self.branches.iter().map(|b| b.cond.clone()).collect()
    }

    fn to_json(&self) -> Value {
        json!({
            "b": self.branches.iter().map(|b| vec![b.cond.clone(), b.result.clone(), b.show.clone()]).collect::<Vec<_>>(),
            "d": self.default,
            "s": self.subject,
            "g": self.signature,
        })
    }

    fn from_json(v: &Value) -> Option<Ladder> {
        let branches = v["b"]
            .as_array()?
            .iter()
            .map(|row| {
                let row = row.as_array()?;
                Some(Branch {
                    cond: row.first()?.as_str()?.to_string(),
                    result: row.get(1)?.as_str()?.to_string(),
                    show: row.get(2)?.as_str()?.to_string(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Ladder {
            branches,
            default: v["d"].as_str()?.to_string(),
            subject: v["s"].as_str().map(str::to_string),
            signature: v["g"].as_str()?.to_string(),
        })
    }
}

fn constant_text(e: &Expr) -> Option<String> {
    match e {
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } if matches!(**expr, Expr::Literal(_)) => Some(clause_sql(e)),
        Expr::Literal(l) if !matches!(l, Literal::Null) => Some(clause_sql(e)),
        _ => None,
    }
}

/// `(subject, constants)` for `x = c`, `x IN (c, ...)`, `x IS NULL` and an `OR` of those.
fn keys(cond: &Expr, text: &dyn Fn(&Expr) -> String) -> Option<(String, Vec<String>)> {
    match cond.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let (mut l, mut r) = (left.as_ref(), right.as_ref());
            if constant_text(l).is_some() && constant_text(r).is_none() {
                std::mem::swap(&mut l, &mut r);
            }
            let value = constant_text(r)?;
            if constant_text(l).is_some() {
                return None;
            }
            Some((text(l), vec![value]))
        }
        Expr::InList {
            expr,
            list,
            negated: false,
        } => {
            let values: Option<Vec<String>> = list.iter().map(constant_text).collect();
            let values = values.filter(|v| !v.is_empty())?;
            Some((text(expr), values))
        }
        Expr::IsNull {
            expr,
            negated: false,
        } => Some((text(expr), vec!["NULL".into()])),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => {
            let (a, b) = (keys(left, text)?, keys(right, text)?);
            if a.0 == b.0 {
                let mut values = a.1;
                values.extend(b.1);
                Some((a.0, values))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// The branches of a normalized CASE, or `None` for one this search cannot compare.
pub fn ladder_of(case: &Expr, masked: &[String]) -> Option<Ladder> {
    let Expr::Case {
        operand: None,
        branches: ifs,
        else_result,
    } = case
    else {
        return None;
    };
    if ifs.is_empty() || ifs.len() > MAX_BRANCHES {
        return None;
    }
    let text = |e: &Expr| resolve_tokens(&clause_sql(e), masked);
    let default = else_result
        .as_deref()
        .map(text)
        .unwrap_or_else(|| "NULL".into());
    let parsed: Vec<Option<(String, Vec<String>)>> =
        ifs.iter().map(|b| keys(&b.condition, &text)).collect();
    let subjects: BTreeSet<String> = parsed.iter().flatten().map(|p| p.0.clone()).collect();
    let mut branches = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    if parsed.iter().all(Option::is_some) && subjects.len() == 1 {
        let subject = subjects.into_iter().next().expect("one subject");
        for (branch, found) in ifs.iter().zip(parsed.iter()) {
            let result = text(&branch.result);
            for key in &found.as_ref().expect("parsed").1 {
                if !seen.insert(key.clone()) {
                    continue;
                }
                let cond = if key == "NULL" {
                    format!("{subject} IS NULL")
                } else {
                    format!("{subject} = {key}")
                };
                branches.push(Branch {
                    cond,
                    result: result.clone(),
                    show: key.clone(),
                });
            }
        }
        branches.sort_by(|a, b| a.cond.cmp(&b.cond));
        let signature = format!(
            "map|{subject}|{}|{default}",
            branches
                .iter()
                .map(|b| format!("{}>{}", b.cond, b.result))
                .collect::<Vec<_>>()
                .join("|")
        );
        return Some(Ladder {
            branches,
            default,
            subject: Some(subject),
            signature: digest16(&signature),
        });
    }
    for branch in ifs {
        let cond = text(&branch.condition);
        if !seen.insert(cond.clone()) {
            continue;
        }
        branches.push(Branch {
            result: text(&branch.result),
            show: cond.clone(),
            cond,
        });
    }
    let signature = format!(
        "seq|{}|{default}",
        branches
            .iter()
            .map(|b| format!("{}>{}", b.cond, b.result))
            .collect::<Vec<_>>()
            .join("|")
    );
    Some(Ladder {
        branches,
        default,
        subject: None,
        signature: digest16(&signature),
    })
}

fn show(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= 40 {
        joined
    } else {
        format!("{}...", joined.chars().take(37).collect::<String>())
    }
}

/// What `mine` does differently from `other`, as short phrases.
pub fn ladder_difference(mine: &Ladder, other: &Ladder, other_name: &str) -> Vec<String> {
    let verb = if mine.subject.is_some() {
        "maps to"
    } else {
        "gives"
    };
    let theirs: HashMap<&str, &Branch> = other
        .branches
        .iter()
        .map(|b| (b.cond.as_str(), b))
        .collect();
    let ours: HashMap<&str, &Branch> = mine.branches.iter().map(|b| (b.cond.as_str(), b)).collect();
    let mut found = Vec::new();
    for branch in &mine.branches {
        if let Some(m) = theirs.get(branch.cond.as_str()) {
            if m.result != branch.result {
                found.push(format!(
                    "{} {verb} {} ({} in {other_name})",
                    show(&branch.show),
                    show(&branch.result),
                    show(&m.result)
                ));
            }
        }
    }
    let only_mine: Vec<&Branch> = mine
        .branches
        .iter()
        .filter(|b| !theirs.contains_key(b.cond.as_str()))
        .collect();
    let only_theirs: Vec<&Branch> = other
        .branches
        .iter()
        .filter(|b| !ours.contains_key(b.cond.as_str()))
        .collect();
    found.extend(
        only_mine
            .iter()
            .map(|b| format!("has {} -> {}", show(&b.show), show(&b.result))),
    );
    found.extend(
        only_theirs
            .iter()
            .map(|b| format!("lacks {}", show(&b.show))),
    );
    if mine.default != other.default {
        found.push(format!(
            "else {} ({} in {other_name})",
            show(&mine.default),
            show(&other.default)
        ));
    }
    let order_mine: Vec<&str> = mine.branches.iter().map(|b| b.cond.as_str()).collect();
    let order_theirs: Vec<&str> = other.branches.iter().map(|b| b.cond.as_str()).collect();
    if mine.subject.is_none()
        && only_mine.is_empty()
        && only_theirs.is_empty()
        && order_mine != order_theirs
    {
        found.push("branch order differs and it matters here: the conditions overlap, the first true one wins".into());
    }
    found
}

/// `same`, `partial` (a strict sub-ladder of `query`), `extends`, `overlap` or `None`.
pub fn relation(query: &Ladder, other: &Ladder) -> Option<&'static str> {
    let mine = query.conditions();
    let theirs = other.conditions();
    if mine == theirs {
        return Some("same");
    }
    let shared = mine.intersection(&theirs).count();
    if shared < 2 {
        return None;
    }
    if theirs.is_subset(&mine) {
        return Some("partial");
    }
    if mine.is_subset(&theirs) {
        return Some("extends");
    }
    let union = mine.union(&theirs).count();
    (shared * 2 >= union).then_some("overlap")
}

// ---------------------------------------------------------------------- the index

/// One indexed computation.
#[derive(Debug, Clone, PartialEq)]
pub struct Occurrence {
    pub model: String,
    /// `column n`, `WHERE`, `JOIN ON`, `HAVING`, `QUALIFY` or `GROUP BY`, with ` in cte x` for a
    /// nested select.
    pub place: String,
    pub exact: String,
    pub shape: String,
    pub text: Option<String>,
    pub ladder: Option<Ladder>,
    /// AST node count of the computation, recorded when it was indexed. `None` for a part saved
    /// before counts were kept, and for text that is not plain SQL (it holds a Dataform
    /// expression), where a caller falls back to counting the text.
    pub nodes: Option<usize>,
}

/// Fingerprints of every computation of a project.
#[derive(Debug, Clone, Default)]
pub struct ExpressionIndex {
    pub exact: BTreeMap<String, Vec<Occurrence>>,
    pub shape: BTreeMap<String, Vec<Occurrence>>,
    pub ladders: Vec<Occurrence>,
    /// Models whose SQL could not be read, with the reason code.
    pub unread: BTreeMap<String, String>,
    /// Models with other statements (pre/post operations, an incremental branch) not searched.
    pub scripts: Vec<String>,
    pub models_searched: usize,
    /// Clause roots the normalization could not follow.
    pub not_normalized: usize,
    pub aliases: BTreeSet<String>,
    pub columns: BTreeSet<String>,
    /// Each readable model's part, as plain data (what [`ExpressionIndex::to_json`] saves).
    pub parts: BTreeMap<String, Value>,
}

impl ExpressionIndex {
    /// The index as JSON keyed by model, each part tagged with the content hash of its model.
    pub fn to_json(&self) -> Value {
        json!({"format": FORMAT, "models": self.parts})
    }

    /// Whether a qualifier in the asked-for expression names a source rather than a struct column.
    pub fn is_query_source(&self, qualifier: &str, parts: usize) -> bool {
        self.aliases.contains(qualifier) || (parts == 1 && !self.columns.contains(qualifier))
    }
}

pub(crate) fn sources_of(select: &Select) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let factors = select
        .from
        .iter()
        .flat_map(|t| std::iter::once(&t.relation).chain(t.joins.iter().map(|j| &j.relation)));
    for f in factors {
        if let Some(a) = f.alias() {
            names.insert(a.value.to_lowercase());
        }
        if let TableFactor::Table { name, .. } = f {
            if let Some(last) = name.parts().last() {
                names.insert(last.to_lowercase());
            }
        }
    }
    names
}

pub(crate) fn roots(select: &Select) -> Vec<(String, &Expr)> {
    let mut out = Vec::new();
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            let name = item.output_name().filter(|n| !n.is_empty());
            out.push((
                name.map(|n| format!("column {n}"))
                    .unwrap_or_else(|| "select expression".into()),
                expr,
            ));
        }
    }
    for t in &select.from {
        for j in &t.joins {
            if let JoinConstraint::On(e) = &j.constraint {
                out.push(("JOIN ON".into(), e));
            }
        }
    }
    for (label, e) in [
        ("WHERE", &select.where_clause),
        ("HAVING", &select.having),
        ("QUALIFY", &select.qualify),
    ] {
        if let Some(e) = e {
            out.push((label.into(), e));
        }
    }
    if let Some(GroupBy::Items(items)) = &select.group_by {
        for item in items {
            if let GroupByItem::Expr(e) = item {
                out.push(("GROUP BY".into(), e));
            }
        }
    }
    out
}

pub(crate) fn scope_note(site: &SelectSite<'_>) -> String {
    let location = &site.location;
    if location == "query" {
        return String::new();
    }
    let (kind, name) = location.split_once(':').unwrap_or((location.as_str(), ""));
    match kind {
        "cte" => format!(" in cte {name}"),
        "subquery" => format!(" in subquery {name}"),
        _ => " in a nested query".into(),
    }
}

/// What a model's part of the index depends on: its SQL and its masked Dataform expressions.
pub fn content_hash(model: &Model) -> String {
    let mut parts = vec![FORMAT.to_string(), model.sql.clone()];
    parts.extend(model.masked_expressions.iter().cloned());
    digest16(&parts.join("\0"))
}

type Memo = HashMap<(String, Vec<String>, Vec<String>), (Vec<Value>, usize)>;

/// One model's share of the index as plain JSON: `hash`, `aliases`, `not_normalized`, `rows`.
///
/// A row is `[place, exact hash, shape hash, canonical text or null, ladder or null, node count
/// or null]`. A saved row without the last column is read as having no recorded count.
pub fn model_part(model: &Model, tree: &Query, memo: Option<&mut Memo>) -> Value {
    let sites = select_sites(tree);
    let mut sources: BTreeSet<String> = BTreeSet::new();
    for site in &sites {
        sources.extend(sources_of(site.select));
    }
    let sources_vec: Vec<String> = sources.iter().cloned().collect();
    let mut rows: Vec<Value> = Vec::new();
    let mut not_normalized = 0usize;
    let mut local: Memo = HashMap::new();
    let memo = memo.unwrap_or(&mut local);
    for site in &sites {
        let note = scope_note(site);
        for (place, root) in roots(site.select) {
            index_root(
                &mut rows,
                &mut not_normalized,
                &format!("{place}{note}"),
                root,
                &sources,
                &sources_vec,
                &model.masked_expressions,
                memo,
            );
        }
    }
    json!({
        "hash": content_hash(model),
        "aliases": sources_vec,
        "not_normalized": not_normalized,
        "rows": rows,
    })
}

#[allow(clippy::too_many_arguments)]
fn index_root(
    rows: &mut Vec<Value>,
    not_normalized: &mut usize,
    place: &str,
    root: &Expr,
    sources: &BTreeSet<String>,
    sources_vec: &[String],
    masked: &[String],
    memo: &mut Memo,
) {
    if nodes_of(root) < MIN_NODES && !is_func_like(root) {
        return;
    }
    let key = (clause_sql(root), sources_vec.to_vec(), masked.to_vec());
    if let Some((cached, failed)) = memo.get(&key) {
        *not_normalized += failed;
        for row in cached {
            let mut r = vec![json!(place)];
            r.extend(row.as_array().cloned().unwrap_or_default());
            rows.push(Value::Array(r));
        }
        return;
    }
    let canon = canonical_root(root, &|name, _| sources.contains(name));
    let found = root_rows(&canon, masked);
    memo.insert(key, (found.clone(), 0));
    for row in found {
        let mut r = vec![json!(place)];
        r.extend(row.as_array().cloned().unwrap_or_default());
        rows.push(Value::Array(r));
    }
}

/// `[exact, shape, text, ladder, nodes]` for every computation inside a normalized clause
/// expression.
fn root_rows(canon: &Expr, masked: &[String]) -> Vec<Value> {
    let nodes = sized_nodes(canon);
    if nodes.len() < 2 && nodes_of(canon) < MIN_NODES {
        return Vec::new();
    }
    let shaped = masked_copy(canon);
    let shapes = sized_nodes(&shaped);
    let mut rows = Vec::new();
    for ((node, size, ast_nodes), (shape_node, _, _)) in nodes.iter().zip(shapes.iter()) {
        if *size < MIN_NODES || !is_indexed(node) || matches!(node, Expr::Nested(_)) {
            continue;
        }
        let raw = clause_sql(node);
        // The count is that of the printed text parsed again; text with a Dataform expression
        // in it does not parse, so no count is kept for it.
        let count = (!raw.contains("__sqlx_token_")).then_some(*ast_nodes);
        let text = resolve_tokens(&raw, masked);
        let shape = resolve_tokens(&clause_sql(shape_node), masked);
        let ladder = if matches!(node, Expr::Case { .. }) {
            ladder_of(node, masked)
        } else {
            None
        };
        rows.push(json!([
            digest16(&text),
            digest16(&shape),
            if text.chars().count() <= MAX_TEXT {
                Value::String(text)
            } else {
                Value::Null
            },
            ladder.map(|l| l.to_json()).unwrap_or(Value::Null),
            count.map_or(Value::Null, |n| json!(n)),
        ]));
    }
    rows
}

/// Fast typed index builder for [`crate::untangle`]: builds only `exact` and `ladders`
/// without round-tripping every expression and ladder through `serde_json::Value`.
#[allow(clippy::type_complexity)]
pub(crate) fn build_untangle_index(
    pipeline: &Pipeline,
) -> (BTreeMap<String, Vec<Occurrence>>, Vec<Occurrence>) {
    let mut exact: BTreeMap<String, Vec<Occurrence>> = BTreeMap::new();
    let mut ladders: Vec<Occurrence> = Vec::new();
    let parsed = pipeline.parsed_queries();
    let mut memo: HashMap<(Vec<String>, Vec<String>), HashMap<String, Vec<TypedRow>>> =
        HashMap::new();
    for (key, model) in &pipeline.models {
        let Some(tree) = parsed.get(key) else {
            continue;
        };
        let sites = select_sites(tree);
        let mut sources: BTreeSet<String> = BTreeSet::new();
        for site in &sites {
            sources.extend(sources_of(site.select));
        }
        let sources_vec: Vec<String> = sources.iter().cloned().collect();
        let model_memo = memo
            .entry((sources_vec, model.masked_expressions.clone()))
            .or_default();
        for site in &sites {
            let note = scope_note(site);
            for (place, root) in roots(site.select) {
                if nodes_of(root) < MIN_NODES && !is_func_like(root) {
                    continue;
                }
                let root_sql = clause_sql(root);
                let found = if let Some(cached) = model_memo.get(&root_sql) {
                    cached
                } else {
                    let canon = canonical_root(root, &|name, _| sources.contains(name));
                    let rows = root_rows_typed(&canon, &model.masked_expressions);
                    model_memo.entry(root_sql).or_insert(rows)
                };
                if found.is_empty() {
                    continue;
                }
                let full_place = format!("{place}{note}");
                for row in found {
                    let occurrence = Occurrence {
                        model: key.clone(),
                        place: full_place.clone(),
                        exact: row.exact.clone(),
                        shape: String::new(),
                        text: row.text.clone(),
                        ladder: row.ladder.clone(),
                        nodes: row.nodes,
                    };
                    if occurrence.ladder.is_some() {
                        ladders.push(occurrence.clone());
                    }
                    exact
                        .entry(occurrence.exact.clone())
                        .or_default()
                        .push(occurrence);
                }
            }
        }
    }
    (exact, ladders)
}

#[derive(Clone)]
struct TypedRow {
    exact: String,
    text: Option<String>,
    ladder: Option<Ladder>,
    nodes: Option<usize>,
}

fn root_rows_typed(canon: &Expr, masked: &[String]) -> Vec<TypedRow> {
    let nodes = sized_nodes(canon);
    if nodes.len() < 2 && nodes_of(canon) < MIN_NODES {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for (node, size, ast_nodes) in &nodes {
        if *size < MIN_NODES || !is_indexed(node) || matches!(node, Expr::Nested(_)) {
            continue;
        }
        let raw = clause_sql(node);
        let has_token = raw.contains("__sqlx_token_");
        let count = (!has_token).then_some(*ast_nodes);
        let text = if has_token {
            resolve_tokens(&raw, masked)
        } else {
            raw
        };
        let exact = digest16(&text);
        let kept_text = (text.chars().count() <= MAX_TEXT).then_some(text);
        let ladder = if matches!(node, Expr::Case { .. }) {
            ladder_of(node, masked)
        } else {
            None
        };
        rows.push(TypedRow {
            exact,
            text: kept_text,
            ladder,
            nodes: count,
        });
    }
    rows
}

/// Fingerprint every computation of every readable model (once; parsed trees are reused).
///
/// `saved` is an earlier [`ExpressionIndex::to_json`]: a model whose content hash is unchanged
/// takes its part from there instead of being normalized again.
pub fn build_index(pipeline: &Pipeline, saved: Option<&Value>) -> ExpressionIndex {
    build_index_with(pipeline, saved, &mut |model, tree, memo| {
        model_part(model, tree, Some(memo))
    })
}

/// Build an expression index from `(name, sql)` pairs and optional source schema.
pub fn build_index_sql(
    models: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    source_schema: Option<kumosql_pipeline::SourceSchema>,
) -> ExpressionIndex {
    let pipeline = Pipeline::from_queries(models, source_schema);
    build_index(&pipeline, None)
}

/// [`build_index`] with the part builder given (to observe which models are normalized again).
pub fn build_index_with(
    pipeline: &Pipeline,
    saved: Option<&Value>,
    part_of: &mut dyn FnMut(&Model, &Query, &mut Memo) -> Value,
) -> ExpressionIndex {
    let mut index = ExpressionIndex::default();
    let parsed = pipeline.parsed_queries();
    let mut memo: Memo = HashMap::new();
    let old = saved
        .filter(|s| s["format"] == FORMAT)
        .and_then(|s| s["models"].as_object().cloned())
        .unwrap_or_default();
    for (key, model) in &pipeline.models {
        if model.scripts().next().is_some() && model.kind != ModelKind::Assertion {
            index.scripts.push(key.clone());
        }
        let Some(tree) = parsed.get(key) else {
            if !model.sql.trim().is_empty() {
                index.unread.insert(key.clone(), "unparsed_model".into());
            }
            continue;
        };
        let hash = content_hash(model);
        let part = match old.get(key) {
            Some(p) if p["hash"] == Value::String(hash.clone()) => p.clone(),
            _ => part_of(model, tree, &mut memo),
        };
        index.models_searched += 1;
        index.columns.extend(
            pipeline
                .output_columns(key)
                .iter()
                .map(|c| c.to_lowercase()),
        );
        for alias in part["aliases"].as_array().into_iter().flatten() {
            if let Some(a) = alias.as_str() {
                index.aliases.insert(a.to_string());
            }
        }
        index.not_normalized += part["not_normalized"].as_u64().unwrap_or(0) as usize;
        for row in part["rows"].as_array().into_iter().flatten() {
            let Some(row) = row.as_array() else { continue };
            if row.len() < 5 {
                continue;
            }
            let occurrence = Occurrence {
                model: key.clone(),
                place: row[0].as_str().unwrap_or("").to_string(),
                exact: row[1].as_str().unwrap_or("").to_string(),
                shape: row[2].as_str().unwrap_or("").to_string(),
                text: row[3].as_str().map(str::to_string),
                ladder: Ladder::from_json(&row[4]),
                nodes: row
                    .get(5)
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok()),
            };
            index
                .exact
                .entry(occurrence.exact.clone())
                .or_default()
                .push(occurrence.clone());
            index
                .shape
                .entry(occurrence.shape.clone())
                .or_default()
                .push(occurrence.clone());
            if occurrence.ladder.is_some() {
                index.ladders.push(occurrence);
            }
        }
        index.parts.insert(key.clone(), part);
    }
    for schema in pipeline.source_schema.values() {
        index
            .columns
            .extend(schema.keys().map(|c| c.to_lowercase()));
    }
    index
}

// ---------------------------------------------------------------------- asking

/// An expression a person asked about, normalized.
#[derive(Debug, Clone)]
pub struct PreparedExpression {
    pub text: String,
    pub exact: String,
    pub shape: String,
    pub ladder: Option<Ladder>,
    pub canonical: String,
    pub nested_case: bool,
}

/// Parse and normalize an expression; an error says why it cannot be searched.
pub fn prepare(index: &ExpressionIndex, text: &str) -> Result<PreparedExpression, ExpressionError> {
    if text.trim().is_empty() {
        return Err(ExpressionError("the expression is empty".into()));
    }
    if kumosql_sql::parse_query(text).is_ok() {
        return Err(ExpressionError(
            "this is a statement, not an expression; use sql= to look for a table that a query would build".into(),
        ));
    }
    let tree = kumosql_sql::parse_expr(text).map_err(|_| {
        ExpressionError("the expression could not be parsed as BigQuery SQL".into())
    })?;
    let tree = tree.unnested().clone();
    if nodes_of(&tree) < MIN_NODES || !is_indexed(&tree) {
        return Err(ExpressionError(
            "this is a bare column or constant, too small to search for; describe it with find_tables instead".into(),
        ));
    }
    let canon = canonical_root(&tree, &|q, parts| index.is_query_source(q, parts));
    let shape = masked_copy(&canon);
    let ladder = if matches!(canon, Expr::Case { .. }) {
        ladder_of(&canon, &[])
    } else {
        None
    };
    let mut nested_case = false;
    if !matches!(canon, Expr::Case { .. }) {
        sqlutil::walk(&canon, &mut |n| {
            if matches!(n, Expr::Case { .. }) {
                nested_case = true;
            }
        });
    }
    let canonical = clause_sql(&canon);
    Ok(PreparedExpression {
        text: text.to_string(),
        exact: digest16(&canonical),
        shape: digest16(&clause_sql(&shape)),
        ladder,
        canonical,
        nested_case,
    })
}

/// Copies that are the same after normalization.
#[derive(Debug, Clone)]
pub struct Group {
    pub key: String,
    pub copies: Vec<Occurrence>,
    pub ladder: Option<Ladder>,
    pub text: Option<String>,
    pub same_as_yours: bool,
    /// `same`, `partial`, `extends` or `overlap`.
    pub relation: String,
    pub differs: Vec<String>,
}

impl Group {
    pub fn models(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for c in &self.copies {
            if !out.contains(&c.model) {
                out.push(c.model.clone());
            }
        }
        out
    }
}

/// The answer of [`search`].
#[derive(Debug, Clone)]
pub struct SearchResult {
    pub variants: Vec<Group>,
    /// Ladders that are a sub-ladder of yours, extend it or overlap it.
    pub others: Vec<Group>,
    pub query: PreparedExpression,
}

/// Every copy of the expression, grouped into variants, with what differs, and related ladders.
pub fn search(index: &ExpressionIndex, query: &PreparedExpression) -> SearchResult {
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    let mut others: BTreeMap<(String, String), Group> = BTreeMap::new();
    if let Some(mine) = &query.ladder {
        for occurrence in &index.ladders {
            let Some(ladder) = &occurrence.ladder else {
                continue;
            };
            let Some(kind) = relation(mine, ladder) else {
                continue;
            };
            let group = if kind == "same" {
                groups
                    .entry(ladder.signature.clone())
                    .or_insert_with(|| Group {
                        key: ladder.signature.clone(),
                        copies: Vec::new(),
                        ladder: Some(ladder.clone()),
                        text: occurrence.text.clone(),
                        same_as_yours: ladder.signature == mine.signature,
                        relation: "same".into(),
                        differs: Vec::new(),
                    })
            } else {
                others
                    .entry((kind.to_string(), ladder.signature.clone()))
                    .or_insert_with(|| Group {
                        key: ladder.signature.clone(),
                        copies: Vec::new(),
                        ladder: Some(ladder.clone()),
                        text: occurrence.text.clone(),
                        same_as_yours: false,
                        relation: kind.into(),
                        differs: Vec::new(),
                    })
            };
            group.copies.push(occurrence.clone());
        }
    } else {
        for occurrence in index.shape.get(&query.shape).into_iter().flatten() {
            let group = groups
                .entry(occurrence.exact.clone())
                .or_insert_with(|| Group {
                    key: occurrence.exact.clone(),
                    copies: Vec::new(),
                    ladder: None,
                    text: occurrence.text.clone(),
                    same_as_yours: occurrence.exact == query.exact,
                    relation: "same".into(),
                    differs: Vec::new(),
                });
            group.copies.push(occurrence.clone());
        }
    }
    let mut variants: Vec<Group> = groups.into_values().collect();
    variants.sort_by(|a, b| {
        b.copies
            .len()
            .cmp(&a.copies.len())
            .then((!a.same_as_yours).cmp(&!b.same_as_yours))
            .then(a.key.cmp(&b.key))
    });
    describe(&mut variants);
    let rank = |r: &str| match r {
        "partial" => 0,
        "extends" => 1,
        _ => 2,
    };
    let mut rest: Vec<Group> = others.into_values().collect();
    rest.sort_by(|a, b| {
        rank(&a.relation)
            .cmp(&rank(&b.relation))
            .then(b.copies.len().cmp(&a.copies.len()))
            .then(a.key.cmp(&b.key))
    });
    if let Some(mine) = &query.ladder {
        for group in &mut rest {
            if let Some(l) = &group.ladder {
                group.differs = ladder_difference(l, mine, "yours");
            }
        }
    }
    SearchResult {
        variants,
        others: rest,
        query: query.clone(),
    }
}

fn distance(a: &Group, b: &Group) -> usize {
    match (&a.ladder, &b.ladder) {
        (Some(x), Some(y)) => ladder_difference(x, y, "the other").len(),
        _ => literal_difference(a.text.as_deref(), b.text.as_deref(), "the other").len(),
    }
}

/// Each variant's difference against its closest other variant.
fn describe(variants: &mut [Group]) {
    if variants.len() < 2 {
        return;
    }
    let snapshot: Vec<Group> = variants.to_vec();
    for (number, group) in variants.iter_mut().enumerate() {
        let mut best: Option<(usize, usize)> = None;
        for (other_number, other) in snapshot.iter().enumerate() {
            if other_number == number {
                continue;
            }
            let rank = (distance(&snapshot[number], other), other_number);
            if best.is_none_or(|b| rank < b) {
                best = Some(rank);
            }
        }
        let Some((_, pick)) = best else { continue };
        let other = &snapshot[pick];
        let name = format!("variant {}", pick + 1);
        group.differs = match (&group.ladder, &other.ladder) {
            (Some(x), Some(y)) => ladder_difference(x, y, &name),
            _ => literal_difference(group.text.as_deref(), other.text.as_deref(), &name),
        };
        group.differs.insert(0, format!("vs {name}"));
    }
}

fn literals(text: Option<&str>) -> Option<Vec<String>> {
    let tree = kumosql_sql::parse_expr(text?).ok()?;
    let mut out = Vec::new();
    sqlutil::walk(&tree, &mut |n| {
        if matches!(n, Expr::Literal(_)) {
            out.push(clause_sql(n));
        }
    });
    Some(out)
}

fn literal_difference(mine: Option<&str>, other: Option<&str>, other_name: &str) -> Vec<String> {
    match (literals(mine), literals(other)) {
        (Some(a), Some(b)) if a.len() == b.len() => a
            .iter()
            .zip(b.iter())
            .filter(|(x, y)| x != y)
            .map(|(x, y)| format!("literal {} ({} in {other_name})", show(x), show(y)))
            .collect(),
        _ => vec!["could not show what differs (a templated or very large expression)".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AST node count of an expression given as text, parsed again (what a caller had to do
    /// before counts were recorded).
    fn reparsed_nodes(text: &str) -> Option<usize> {
        let query = kumosql_sql::parse_query(&format!("SELECT 1 WHERE {text}")).ok()?;
        let SetExpr::Select(select) = &query.body else {
            return None;
        };
        select.where_clause.as_ref().map(sqlutil::node_count)
    }

    const MODELS: [(&str, &str); 3] = [
        (
            "a",
            "SELECT COALESCE(NULLIF(TRIM(region), ''), 'unknown') AS r, \
             CASE WHEN status = 'paid' THEN amount * 2 WHEN status = 'open' THEN amount ELSE 0 END AS v, \
             ROUND(SAFE_DIVIDE(amount, qty) * 100, 2) AS pct, \
             CAST(created_at AS DATE) AS d, (x + y) * -3 AS neg \
             FROM t WHERE amount BETWEEN 1 AND 10 AND name LIKE 'a%' AND id IN (1, 2, 3)",
        ),
        (
            "b",
            "SELECT IF(a > 0 AND b IS NOT NULL, ARRAY_LENGTH(c), 0) AS n, \
             STRUCT(a AS x, b AS y).x AS sx, JSON_VALUE(j, '$.k') AS k, \
             EXTRACT(YEAR FROM ts) + 1 AS yr FROM t QUALIFY ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) = 1",
        ),
        ("c", "SELECT x FROM t GROUP BY x HAVING SUM(y) > 10 OR MAX(z) IS NULL"),
    ];

    #[test]
    fn recorded_counts_match_counting_the_printed_text() {
        let index = build_index_sql(MODELS, None);
        let mut checked = 0;
        for occurrence in index.exact.values().flatten() {
            let text = occurrence.text.as_deref().expect("short text kept");
            let recorded = occurrence.nodes.expect("plain SQL has a count");
            assert_eq!(Some(recorded), reparsed_nodes(text), "{text}");
            checked += 1;
        }
        assert!(checked >= 15, "{checked}");
    }

    #[test]
    fn ladders_carry_their_count_too() {
        let index = build_index_sql(MODELS, None);
        assert!(!index.ladders.is_empty());
        for occurrence in &index.ladders {
            let text = occurrence.text.as_deref().expect("text");
            assert_eq!(occurrence.nodes, reparsed_nodes(text), "{text}");
        }
    }

    #[test]
    fn a_count_survives_the_saved_form() {
        let first = build_index_sql(MODELS, None);
        let saved = first.to_json();
        let pipeline = Pipeline::from_queries(MODELS, None);
        let again = build_index(&pipeline, Some(&saved));
        let counts = |index: &ExpressionIndex| -> BTreeMap<String, Vec<Option<usize>>> {
            index
                .exact
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().map(|o| o.nodes).collect()))
                .collect()
        };
        assert_eq!(counts(&first), counts(&again));
        assert!(counts(&again).values().flatten().all(Option::is_some));
    }

    #[test]
    fn a_part_saved_without_counts_reads_as_no_count() {
        let first = build_index_sql(MODELS, None);
        let mut saved = first.to_json();
        for part in saved["models"]
            .as_object_mut()
            .expect("models")
            .values_mut()
        {
            for row in part["rows"].as_array_mut().expect("rows") {
                row.as_array_mut().expect("row").truncate(5);
            }
        }
        let pipeline = Pipeline::from_queries(MODELS, None);
        let old = build_index(&pipeline, Some(&saved));
        assert_eq!(old.exact.len(), first.exact.len());
        assert!(old.exact.values().flatten().all(|o| o.nodes.is_none()));
        assert!(first.exact.values().flatten().all(|o| o.nodes.is_some()));
    }

    #[test]
    fn text_with_a_dataform_expression_has_no_count() {
        let sql = "SELECT COALESCE(NULLIF(TRIM(region), ''), __sqlx_token_0__) AS r FROM t";
        let mut pipeline = Pipeline::from_queries([("m", sql)], None);
        pipeline
            .models
            .get_mut("m")
            .expect("model")
            .masked_expressions = vec!["when(x)".to_string()];
        let index = build_index(&pipeline, None);
        let templated: Vec<&Occurrence> = index
            .exact
            .values()
            .flatten()
            .filter(|o| o.text.as_deref().is_some_and(|t| t.contains("${")))
            .collect();
        assert!(!templated.is_empty());
        assert!(templated.iter().all(|o| o.nodes.is_none()));
    }
}
