//! Re-aggregated ratios: an `AVG` or `SUM` of a column that is itself a division.
//!
//! Mirrors `kumosql.ratio_check`. A ratio such as `budget_utilization_ratio = SAFE_DIVIDE(actual,
//! budget)` is right at the grain it was computed at. Rolled up to a coarser grain, the right
//! number is the ratio of the sums, `SAFE_DIVIDE(SUM(actual), SUM(budget))`; an average (or a sum)
//! of the per-row ratios is a different number, and nothing fails.
//!
//! * **What counts as a ratio.** A division, `/`, `SAFE_DIVIDE` or `IEEE_DIVIDE`, by something
//!   that is not a constant, possibly scaled by a constant (`* 100`, `/ 100`) or wrapped in
//!   `ROUND`, `TRUNC`, `CAST`, `SAFE_CAST`, `COALESCE(..., constant)` or `IF(condition, ..., NULL)`.
//!   An `AVG` is a ratio too (`SUM / COUNT`). The division may be written in the aggregate itself,
//!   in a CTE or subquery, or in any model upstream: the argument is followed through CTEs,
//!   subqueries and models (passthrough steps by the project's column lineage, the step that
//!   computes the value in its parsed query).
//! * **What is not a finding.** `MIN`, `MAX`, `ANY_VALUE`, `COUNT` and every other aggregate; a
//!   weighted average written right, `SUM(ratio * weight) / SUM(weight)`; a division by a
//!   constant, a scalar subquery or a window value; a constant numerator (`1 / x`); window
//!   aggregates. Nothing is read from column names.
//! * **Same grain.** When the aggregating `SELECT` reads one table whose grain is known and groups
//!   by every grain column, each group holds one row and the `AVG` *is* the ratio: only a note.
//! * **Evidence.** A finding is a caution. It names the ratio column, where it is computed and the
//!   rewrite `SUM(numerator) / SUM(denominator)`; the parts are found by matching the canonical
//!   meanings of the ratio column's numerator and denominator with the meanings of the table the
//!   aggregate reads ([`RatioContext::profile`]). A part no column carries is `unknown`.
//!
//! The project is reached through [`RatioContext`], so the pipeline, the agent server and the
//! Malloy check all ask the same question. Everything is offline.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use indexmap::IndexMap;
use kumosql_sql::ast::{
    BinaryOperator, Expr, Function, FunctionArg, GroupBy, GroupByItem, Literal, ObjectName, Query,
    Select, SelectItem, SetExpr, TableFactor, TableName,
};
use kumosql_sql::{expr_to_sql, parse_expr};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The `check_query` check name.
pub const CHECK: &str = "ratio";
/// The `project_checks` check name.
pub const PROJECT_CHECK: &str = "ratio_reaggregated";
/// Examples named per gap.
pub const EXAMPLES: usize = 3;
/// How many steps an argument is followed back.
pub const MAX_DEPTH: usize = 24;
const OUTSIDE: &str = "a table outside the project";
const SOURCE_COLUMN: &str = r"col:(?:\[[A-Z_][A-Z0-9_]*\]|[^\s()|,\[\]])+";

/// The last two parts of a key.
pub fn short(key: &str) -> String {
    let parts: Vec<&str> = key.split('.').collect();
    parts[parts.len().saturating_sub(2)..].join(".")
}

/// `text` on one line, cut to `limit` characters with `...`.
pub fn clip(text: &str, limit: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= limit {
        joined
    } else {
        let keep = limit.saturating_sub(3).max(1);
        format!("{}...", joined.chars().take(keep).collect::<String>())
    }
}

// ------------------------------------------------------------------ the project

/// How one model column is built one hop back, as the project's lineage says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HopTransform {
    /// The same column under the same name.
    Passthrough,
    /// The same column under another name.
    Renamed,
    /// A literal (reads no column).
    Constant,
    /// Anything else: computed, aggregated, windowed, a set operation, unknown.
    Other,
}

/// One source of a lineage hop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HopSource {
    pub table: String,
    pub column: String,
    /// It reads a field inside a STRUCT column.
    pub has_path: bool,
}

/// A model column's lineage record, one hop back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageHop {
    pub transform: HopTransform,
    pub sources: Vec<HopSource>,
}

/// The columns' meanings and the grain of a table, CTE or subquery an aggregate reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableRead {
    /// How to name it in a message (`ds.daily`, `CTE totals`).
    pub label: String,
    /// Column -> canonical meaning (`col:...`, `agg:SUM(...)`, `expr:...`), `None` when unknown.
    pub meanings: IndexMap<String, Option<String>>,
    /// The grain columns, when known.
    pub grain: Option<Vec<String>>,
}

/// What the ratio check needs to know about the project. Only the first five are required; the
/// rest default to "not known", which leaves the parts of a ratio `unknown` and the same-grain
/// note unsaid, never a wrong finding.
pub trait RatioContext {
    /// The project key of a table reference, or `None` when it is not a project table.
    fn resolve(&self, table: &TableName) -> Option<String>;
    /// Whether `key` is a model the project builds (a source is not).
    fn is_model(&self, key: &str) -> bool;
    /// The parsed query of a model.
    fn parsed(&self, key: &str) -> Option<&Query>;
    /// The output columns of a model, or the known columns of a source.
    fn columns(&self, key: &str) -> Option<Vec<String>>;
    /// The lineage record of a model column (`None`: none recorded).
    fn hop(&self, key: &str, column: &str) -> Option<LineageHop>;
    /// The column meanings and grain of a model (its table profile).
    fn profile(&self, _key: &str) -> Option<TableRead> {
        None
    }
    /// The stated grain of a source table.
    fn source_grain(&self, _key: &str) -> Option<Vec<String>> {
        None
    }
    /// The column meanings and grain of a query (a CTE or subquery as a query of its own).
    fn profile_query(&self, _query: &Query) -> Option<TableRead> {
        None
    }
}

// ------------------------------------------------------------------ what a ratio is

fn function_name(f: &Function) -> String {
    f.upper_name()
}

fn expr_args(f: &Function) -> Vec<&Expr> {
    f.args
        .iter()
        .filter_map(|a| match a {
            FunctionArg::Expr(e) => Some(e),
            _ => None,
        })
        .collect()
}

fn is_aggregate_call(f: &Function) -> bool {
    f.over.is_none() && crate::signatures::is_aggregate(&function_name(f))
}

/// The same value on every row: no column, aggregate, star, query, window or `RAND()`.
fn constant(node: &Expr) -> bool {
    let mut found = true;
    node.walk_shallow(&mut |e| {
        if !found {
            return false;
        }
        match e {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => found = false,
            Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::ArraySubquery(_)
            | Expr::InSubquery { .. } => found = false,
            Expr::Function(f) => {
                let name = function_name(f);
                if f.over.is_some()
                    || crate::signatures::is_aggregate(&name)
                    || name == "RAND"
                    || f.args.iter().any(|a| matches!(a, FunctionArg::Wildcard))
                {
                    found = false;
                }
            }
            Expr::LikeQuantified {
                patterns: kumosql_sql::ast::LikePatterns::Subquery(_),
                ..
            } => found = false,
            _ => {}
        }
        found
    });
    found
}

fn is_window(node: &Expr) -> bool {
    matches!(node, Expr::Function(f) if f.over.is_some())
}

fn first_arg(f: &Function) -> Option<&Expr> {
    match f.args.first() {
        Some(FunctionArg::Expr(e)) => Some(e),
        _ => None,
    }
}

/// One value for many rows: a constant, a scalar subquery or a window value.
fn shared(node: &Expr) -> bool {
    let mut node = node;
    loop {
        match node {
            Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => node = inner,
            Expr::Function(f) if function_name(f) == "NULLIF" && first_arg(f).is_some() => {
                node = first_arg(f).expect("checked");
            }
            _ => break,
        }
    }
    constant(node) || matches!(node, Expr::Subquery(_)) || is_window(node)
}

/// `node` without the wrappers that keep a ratio a ratio, and the constant factors taken off.
fn peel(node: &Expr) -> (&Expr, Vec<String>) {
    let mut node = node;
    let mut scale: Vec<String> = Vec::new();
    for _ in 0..64 {
        match node {
            Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => node = inner,
            Expr::Function(f) if f.over.is_none() => {
                let name = function_name(f);
                let args = expr_args(f);
                let rounds = matches!(name.as_str(), "ROUND" | "TRUNC") && !args.is_empty();
                let defaults =
                    name == "COALESCE" && !args.is_empty() && args[1..].iter().all(|e| constant(e));
                if rounds || defaults {
                    node = args[0];
                } else if name == "IF"
                    && args.len() >= 2
                    && args
                        .get(2)
                        .is_none_or(|e| matches!(e.unnested(), Expr::Literal(Literal::Null)))
                {
                    node = args[1];
                } else {
                    break;
                }
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Multiply,
                right,
            } if constant(right) && !constant(left) => {
                scale.insert(0, format!("* {}", expr_to_sql(right)));
                node = left;
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Multiply,
                right,
            } if constant(left) && !constant(right) => {
                scale.insert(0, format!("* {}", expr_to_sql(left)));
                node = right;
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Divide,
                right,
            } if constant(right) && !constant(left) => {
                scale.insert(0, format!("/ {}", expr_to_sql(right)));
                node = left;
            }
            _ => break,
        }
    }
    (node, scale)
}

fn unparen(node: &Expr) -> &Expr {
    node.unnested()
}

/// `(operator, numerator, denominator)` when `node` divides one value by another that varies.
fn division(node: &Expr) -> Option<(String, &Expr, &Expr)> {
    let (mut op, numerator, denominator) = match node {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Divide,
            right,
        } => ("/".to_string(), &**left, &**right),
        Expr::Function(f) if f.over.is_none() => {
            let name = function_name(f);
            let args = expr_args(f);
            if !matches!(name.as_str(), "SAFE_DIVIDE" | "IEEE_DIVIDE") || args.len() != 2 {
                return None;
            }
            (name, args[0], args[1])
        }
        _ => return None,
    };
    if shared(denominator) || constant(peel(numerator).0) {
        return None;
    }
    if op == "/" {
        if let Expr::Function(f) = unparen(denominator) {
            if function_name(f) == "NULLIF" {
                op = "SAFE_DIVIDE".into(); // x / NULLIF(y, 0) is the same guard
            }
        }
    }
    Some((op, numerator, denominator))
}

/// A numerator or denominator as it should be summed: no parentheses, casts or `NULLIF(x, 0)`.
fn part(node: &Expr) -> &Expr {
    let mut node = node;
    loop {
        match node {
            Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => node = inner,
            Expr::Function(f) if function_name(f) == "NULLIF" => {
                let args = expr_args(f);
                if args.len() == 2 && constant(args[1]) {
                    node = args[0];
                } else {
                    return node;
                }
            }
            _ => return node,
        }
    }
}

/// An aggregate of this level: not one inside a window or a nested query.
fn has_aggregate(node: &Expr) -> bool {
    let mut found = false;
    node.walk_shallow(&mut |e| {
        if found {
            return false;
        }
        if let Expr::Function(f) = e {
            if f.over.is_some() {
                return false;
            }
            if is_aggregate_call(f) {
                found = true;
                return false;
            }
        }
        true
    });
    found
}

fn is_avg(node: &Expr) -> Option<&Expr> {
    match node {
        Expr::Function(f) if f.over.is_none() && !f.distinct && function_name(f) == "AVG" => {
            first_arg(f)
        }
        _ => None,
    }
}

// ------------------------------------------------------------------ where it is computed

/// A ratio found where it is computed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ratio {
    /// `ratio` (a division) or `average` (an `AVG`: a sum over a count).
    pub kind: String,
    /// Project key of the model that computes it, or `""` for the draft.
    pub model: String,
    /// `""` (the main query), `CTE name` or `a subquery`.
    pub scope: String,
    /// The column it is output as there (`""` inside the aggregate itself).
    pub column: String,
    /// The expression as written there.
    pub written: String,
    /// `/`, `SAFE_DIVIDE` or `IEEE_DIVIDE`.
    pub op: String,
    pub numerator: String,
    pub denominator: String,
    /// The denominator is a value of each row, not an aggregate: the division may convert a unit.
    pub per_row: bool,
    /// The numerator or denominator is itself an aggregate there.
    pub aggregated: bool,
    #[serde(skip)]
    select: usize,
    #[serde(skip)]
    denominator_column: Option<Expr>,
}

/// Where an argument led: a ratio, a reason it could not be followed, or neither.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trace {
    pub ratio: Option<Ratio>,
    /// Why the argument could not be followed (`""` when it was).
    pub unknown: String,
    /// Constant factors applied to the ratio on the way (`* 100`).
    pub scale: Vec<String>,
}

impl Trace {
    fn unknown(reason: impl Into<String>) -> Self {
        Trace {
            unknown: reason.into(),
            ..Trace::default()
        }
    }
}

/// A source of a `SELECT`: a table (or CTE) name, a subquery, or something else.
#[derive(Debug, Clone, Copy)]
enum Source<'q> {
    Table {
        name: &'q ObjectName,
        alias: Option<&'q str>,
    },
    Subquery(&'q Query),
}

impl Source<'_> {
    fn alias_or_name(&self) -> String {
        match self {
            Source::Table { name, alias } => alias
                .map(str::to_string)
                .unwrap_or_else(|| name.table_name().name),
            Source::Subquery(_) => String::new(),
        }
    }
}

fn sources(select: &Select) -> IndexMap<String, Source<'_>> {
    let mut found = IndexMap::new();
    let mut factors: Vec<&TableFactor> = Vec::new();
    for item in &select.from {
        factors.push(&item.relation);
        factors.extend(item.joins.iter().map(|j| &j.relation));
    }
    for (index, factor) in factors.into_iter().enumerate() {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let source = Source::Table {
                    name,
                    alias: alias.as_ref().map(|a| a.value.as_str()),
                };
                found.insert(source.alias_or_name().to_lowercase(), source);
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => match alias {
                Some(a) => {
                    found.insert(a.value.to_lowercase(), Source::Subquery(subquery));
                }
                None => {
                    found.insert(format!("#{index}"), Source::Subquery(subquery));
                }
            },
            _ => {}
        }
    }
    found
}

type Ctes<'q> = HashMap<String, Vec<&'q Query>>;

/// A query or a `SELECT` met by [`walk_tree`].
#[derive(Clone, Copy)]
pub(crate) enum Node<'q> {
    Query(&'q Query),
    Select(&'q Select),
}

/// Visit every query (CTEs, derived tables, expression subqueries, set operation branches) and
/// every `SELECT` of a tree, outermost first.
pub(crate) fn walk_tree<'q>(q: &'q Query, f: &mut dyn FnMut(Node<'q>)) {
    fn query<'q>(q: &'q Query, f: &mut dyn FnMut(Node<'q>)) {
        f(Node::Query(q));
        if let Some(with) = &q.with {
            for cte in &with.ctes {
                query(&cte.query, f);
            }
        }
        set(&q.body, f);
        for e in q.order_by.iter().map(|o| &o.expr) {
            expr(e, f);
        }
    }
    fn set<'q>(s: &'q SetExpr, f: &mut dyn FnMut(Node<'q>)) {
        match s {
            SetExpr::Select(select) => {
                f(Node::Select(select));
                for item in &select.from {
                    factor(&item.relation, f);
                    for j in &item.joins {
                        factor(&j.relation, f);
                    }
                }
                for e in select_exprs(select) {
                    expr(e, f);
                }
            }
            SetExpr::Query(q) => query(q, f),
            SetExpr::SetOperation { left, right, .. } => {
                set(left, f);
                set(right, f);
            }
            SetExpr::From(items) => {
                for item in items {
                    factor(&item.relation, f);
                    for j in &item.joins {
                        factor(&j.relation, f);
                    }
                }
            }
        }
    }
    fn factor<'q>(t: &'q TableFactor, f: &mut dyn FnMut(Node<'q>)) {
        match t {
            TableFactor::Derived { subquery, .. } => query(subquery, f),
            TableFactor::NestedJoin { table, .. } => {
                factor(&table.relation, f);
                for j in &table.joins {
                    factor(&j.relation, f);
                }
            }
            TableFactor::Unnest { array, .. } => expr(array, f),
            _ => {}
        }
    }
    fn expr<'q>(e: &'q Expr, f: &mut dyn FnMut(Node<'q>)) {
        e.walk_shallow(&mut |node| {
            match node {
                Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => query(q, f),
                Expr::InSubquery { subquery, .. } => query(subquery, f),
                _ => {}
            }
            true
        });
    }
    query(q, f);
}

fn ctes(tree: &Query) -> Ctes<'_> {
    let mut found: Ctes<'_> = HashMap::new();
    walk_tree(tree, &mut |node| {
        if let Node::Query(q) = node {
            if let Some(with) = &q.with {
                for cte in &with.ctes {
                    found
                        .entry(cte.name.value.to_lowercase())
                        .or_default()
                        .push(&cte.query);
                }
            }
        }
    });
    found
}

/// Every expression a `SELECT` owns at its own level (projection, filters, grouping).
fn select_exprs(select: &Select) -> Vec<&Expr> {
    let mut out: Vec<&Expr> = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::Expr { expr, .. } => out.push(expr),
            SelectItem::Wildcard(opts) | SelectItem::QualifiedWildcard { options: opts, .. } => {
                out.extend(opts.replace.iter().map(|r| &r.expr));
            }
        }
    }
    out.extend(select.where_clause.iter());
    if let Some(GroupBy::Items(items)) = &select.group_by {
        fn group<'s>(item: &'s GroupByItem, out: &mut Vec<&'s Expr>) {
            match item {
                GroupByItem::Expr(e) => out.push(e),
                GroupByItem::Rollup(list) | GroupByItem::Cube(list) => out.extend(list.iter()),
                GroupByItem::GroupingSets(items) => {
                    for i in items {
                        group(i, out);
                    }
                }
                GroupByItem::Empty => {}
            }
        }
        for item in items {
            group(item, &mut out);
        }
    }
    out.extend(select.having.iter());
    out.extend(select.qualify.iter());
    for item in &select.from {
        for j in &item.joins {
            if let kumosql_sql::ast::JoinConstraint::On(e) = &j.constraint {
                out.push(e);
            }
        }
    }
    out
}

fn is_star(item: &SelectItem) -> bool {
    item.is_star()
}

fn select_of(query: &Query) -> Result<&Select, &'static str> {
    if !query.pipes.is_empty() {
        return Err("it comes from something that is not a SELECT (a template expression, a table function)");
    }
    match &query.body {
        SetExpr::Select(s) => Ok(s),
        SetExpr::Query(q) => select_of(q),
        SetExpr::SetOperation { .. } => Err("it comes from a UNION, whose branches are not followed"),
        SetExpr::From(_) => Err("it comes from something that is not a SELECT (a template expression, a table function)"),
    }
}

fn address<T>(value: &T) -> usize {
    value as *const T as usize
}

/// The scope label of every `SELECT` of a tree: `""` (main), `CTE name` or `a subquery`.
fn scope_labels(tree: &Query, out: &mut HashMap<usize, String>) {
    fn query(q: &Query, label: &str, out: &mut HashMap<usize, String>) {
        if let Some(with) = &q.with {
            for cte in &with.ctes {
                query(&cte.query, &format!("CTE {}", cte.name.value), out);
            }
        }
        set(&q.body, label, out);
    }
    fn set(s: &SetExpr, label: &str, out: &mut HashMap<usize, String>) {
        match s {
            SetExpr::Select(select) => {
                out.entry(address(&**select))
                    .or_insert_with(|| label.to_string());
                for item in &select.from {
                    factor(&item.relation, out);
                    for j in &item.joins {
                        factor(&j.relation, out);
                    }
                }
                for e in select_exprs(select) {
                    expr(e, out);
                }
            }
            SetExpr::Query(q) => query(q, label, out),
            SetExpr::SetOperation { left, right, .. } => {
                set(left, label, out);
                set(right, label, out);
            }
            SetExpr::From(_) => {}
        }
    }
    fn factor(f: &TableFactor, out: &mut HashMap<usize, String>) {
        match f {
            TableFactor::Derived { subquery, .. } => query(subquery, "a subquery", out),
            TableFactor::NestedJoin { table, .. } => {
                factor(&table.relation, out);
                for j in &table.joins {
                    factor(&j.relation, out);
                }
            }
            _ => {}
        }
    }
    fn expr(e: &Expr, out: &mut HashMap<usize, String>) {
        e.walk_shallow(&mut |node| {
            match node {
                Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => {
                    query(q, "a subquery", out)
                }
                Expr::InSubquery { subquery, .. } => query(subquery, "a subquery", out),
                _ => {}
            }
            true
        });
    }
    query(tree, "", out);
}

/// A column reference: `(qualifier, name)`; `None` for anything else (a 3-part path is a field).
fn column_of(expr: &Expr) -> Option<(Option<&str>, &str)> {
    match expr {
        Expr::Identifier(i) => Some((None, i.value.as_str())),
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            Some((Some(parts[0].value.as_str()), parts[1].value.as_str()))
        }
        _ => None,
    }
}

/// Follows an aggregate's argument back to where its value is computed.
pub struct Walker<'c> {
    ctx: &'c dyn RatioContext,
    labels: RefCell<HashMap<usize, String>>,
    registered: RefCell<HashSet<usize>>,
    reads: RefCell<HashMap<String, TableRead>>,
}

impl<'c> Walker<'c> {
    pub fn new(ctx: &'c dyn RatioContext) -> Self {
        Walker {
            ctx,
            labels: RefCell::new(HashMap::new()),
            registered: RefCell::new(HashSet::new()),
            reads: RefCell::new(HashMap::new()),
        }
    }

    fn register(&self, tree: &Query) {
        if self.registered.borrow_mut().insert(address(tree)) {
            scope_labels(tree, &mut self.labels.borrow_mut());
        }
    }

    fn scope(&self, select: &Select) -> String {
        self.labels
            .borrow()
            .get(&address(select))
            .cloned()
            .unwrap_or_default()
    }

    fn resolve(&self, name: &ObjectName) -> Option<String> {
        if name.0.iter().any(|id| crate::sqlx::dynamic(&id.value)) {
            return None;
        }
        self.ctx.resolve(&name.table_name())
    }

    fn is_cte(name: &ObjectName, ctes: &Ctes<'_>) -> bool {
        let table = name.table_name();
        table.dataset.is_none() && ctes.contains_key(&table.name.to_lowercase())
    }

    fn columns_of(&self, source: &Source<'_>, ctes: &Ctes<'_>) -> Option<Vec<String>> {
        let query = match source {
            Source::Table { name, .. } if !Self::is_cte(name, ctes) => {
                let key = self.resolve(name)?;
                let listed = self.ctx.columns(&key)?;
                return (!listed.is_empty() && !listed.iter().any(|c| c == "*")).then_some(listed);
            }
            Source::Table { name, .. } => {
                let found = ctes.get(&name.table_name().name.to_lowercase())?;
                if found.len() != 1 {
                    return None;
                }
                found[0]
            }
            Source::Subquery(q) => q,
        };
        let select = select_of(query).ok()?;
        if select.projection.iter().any(is_star) {
            return None;
        }
        Some(
            select
                .projection
                .iter()
                .map(|p| p.output_name().unwrap_or_default())
                .collect(),
        )
    }

    fn source_of<'q>(
        &self,
        qualifier: Option<&str>,
        name: &str,
        select: &'q Select,
        ctes: &Ctes<'_>,
    ) -> (Option<Source<'q>>, String) {
        let found = sources(select);
        if let Some(q) = qualifier {
            return (found.get(&q.to_lowercase()).copied(), String::new());
        }
        if found.len() == 1 {
            return (found.values().next().copied(), String::new());
        }
        if found.is_empty() {
            return (None, String::new());
        }
        let having: Vec<(&String, Option<Vec<String>>)> = found
            .iter()
            .map(|(alias, source)| (alias, self.columns_of(source, ctes)))
            .collect();
        let folded = name.to_lowercase();
        let owners: Vec<&String> = having
            .iter()
            .filter(|(_, names)| {
                names
                    .as_ref()
                    .is_some_and(|n| n.iter().any(|c| c.to_lowercase() == folded))
            })
            .map(|(alias, _)| *alias)
            .collect();
        if owners.len() == 1 && having.iter().all(|(_, n)| n.is_some()) {
            return (found.get(owners[0]).copied(), String::new());
        }
        let unsure: Vec<&String> = having
            .iter()
            .filter(|(_, n)| n.is_none())
            .map(|(a, _)| *a)
            .collect();
        if owners.is_empty() && unsure.len() == 1 {
            return (found.get(unsure[0]).copied(), String::new());
        }
        (None, format!("which table {name} comes from is not known"))
    }

    fn argument(&self, node: &Expr, select: &Select, ctes: &Ctes<'_>, model: &str) -> Trace {
        self.expression(node, select, ctes, model, "", 0)
    }

    fn expression(
        &self,
        node: &Expr,
        select: &Select,
        ctes: &Ctes<'_>,
        model: &str,
        column: &str,
        depth: usize,
    ) -> Trace {
        if depth > MAX_DEPTH {
            return Trace::unknown("too many steps to follow");
        }
        let (peeled, scale) = peel(node);
        if let Some((op, numerator, denominator)) = division(peeled) {
            let bottom = part(denominator);
            let ratio = Ratio {
                kind: "ratio".into(),
                model: model.into(),
                scope: self.scope(select),
                column: column.into(),
                written: clip(&expr_to_sql(node), 140),
                op,
                numerator: expr_to_sql(part(numerator)),
                denominator: expr_to_sql(bottom),
                per_row: !has_aggregate(denominator),
                aggregated: has_aggregate(numerator) || has_aggregate(denominator),
                select: address(select),
                denominator_column: column_of(bottom).map(|_| bottom.clone()),
            };
            return Trace {
                ratio: Some(ratio),
                unknown: String::new(),
                scale,
            };
        }
        if let Some(inner) = is_avg(peeled) {
            let inner = expr_to_sql(inner);
            let ratio = Ratio {
                kind: "average".into(),
                model: model.into(),
                scope: self.scope(select),
                column: column.into(),
                written: clip(&expr_to_sql(node), 140),
                op: "/".into(),
                numerator: format!("SUM({inner})"),
                denominator: format!("COUNT({inner})"),
                per_row: false,
                aggregated: true,
                select: address(select),
                denominator_column: None,
            };
            return Trace {
                ratio: Some(ratio),
                unknown: String::new(),
                scale,
            };
        }
        if let Some((qualifier, name)) = column_of(peeled) {
            let (source, reason) = self.source_of(qualifier, name, select, ctes);
            let Some(source) = source else {
                return Trace::unknown(reason);
            };
            let traced = self.source(&source, name, ctes, model, depth + 1);
            let mut all = traced.scale;
            all.extend(scale);
            return Trace {
                ratio: traced.ratio,
                unknown: traced.unknown,
                scale: all,
            };
        }
        Trace::default()
    }

    fn source(
        &self,
        source: &Source<'_>,
        name: &str,
        ctes: &Ctes<'_>,
        model: &str,
        depth: usize,
    ) -> Trace {
        match source {
            Source::Table { name: table, .. } => {
                if Self::is_cte(table, ctes) {
                    let found = &ctes[&table.table_name().name.to_lowercase()];
                    if found.len() != 1 {
                        return Trace::unknown("two CTEs share a name");
                    }
                    return self.query(found[0], name, ctes, model, depth + 1);
                }
                let Some(key) = self.resolve(table) else {
                    return Trace::unknown(OUTSIDE);
                };
                if self.ctx.is_model(&key) {
                    return self.model(&key, name, depth + 1);
                }
                Trace::default()
            }
            Source::Subquery(q) => self.query(q, name, ctes, model, depth + 1),
        }
    }

    fn query(
        &self,
        query: &Query,
        name: &str,
        ctes: &Ctes<'_>,
        model: &str,
        depth: usize,
    ) -> Trace {
        let select = match select_of(query) {
            Ok(s) => s,
            Err(reason) => return Trace::unknown(reason),
        };
        let folded = name.to_lowercase();
        let mut stars: Vec<Option<String>> = Vec::new();
        for item in &select.projection {
            match item {
                SelectItem::Wildcard(_) => stars.push(None),
                SelectItem::QualifiedWildcard { qualifier, .. } => {
                    stars.push(column_of(qualifier).and_then(|(q, n)| match q {
                        None => Some(n.to_lowercase()),
                        Some(_) => None,
                    }))
                }
                SelectItem::Expr { expr, .. } => {
                    if let Some(output) = item.output_name() {
                        if output.to_lowercase() == folded {
                            return self.expression(expr, select, ctes, model, &output, depth + 1);
                        }
                    }
                }
            }
        }
        if !stars.is_empty() {
            let all = sources(select);
            let qualified: HashSet<String> = stars.iter().flatten().cloned().collect();
            let pool: Vec<Source<'_>> = all
                .iter()
                .filter(|(alias, _)| qualified.is_empty() || qualified.contains(*alias))
                .map(|(_, s)| *s)
                .collect();
            if pool.len() == 1 {
                return self.source(&pool[0], name, ctes, model, depth + 1);
            }
            let having: Vec<&Source<'_>> = pool
                .iter()
                .filter(|s| {
                    self.columns_of(s, ctes)
                        .unwrap_or_default()
                        .iter()
                        .any(|c| c.to_lowercase() == folded)
                })
                .collect();
            if having.len() == 1 {
                return self.source(having[0], name, ctes, model, depth + 1);
            }
            return Trace::unknown("SELECT * over several tables");
        }
        Trace::unknown("the column is not among the query's outputs")
    }

    fn model(&self, key: &str, column: &str, depth: usize) -> Trace {
        if depth > MAX_DEPTH {
            return Trace::unknown("too many steps to follow");
        }
        let record = self.ctx.hop(key, column);
        if let Some(record) = &record {
            if matches!(
                record.transform,
                HopTransform::Passthrough | HopTransform::Renamed
            ) && record.sources.len() == 1
            {
                let source = &record.sources[0];
                if source.has_path {
                    return Trace::default();
                }
                if self.ctx.is_model(&source.table) {
                    return self.model(&source.table, &source.column, depth + 1);
                }
                return Trace::default();
            }
            if record.transform == HopTransform::Constant {
                return Trace::default();
            }
        }
        let Some(tree) = self.ctx.parsed(key) else {
            return Trace::unknown(format!("{} could not be parsed", short(key)));
        };
        self.register(tree);
        let found = ctes(tree);
        self.query(tree, column, &found, key, depth + 1)
    }

    // ------------------------------------------------------------- what the aggregate reads

    fn read(&self, source: &Source<'_>, tree: &Query, ctes: &Ctes<'_>) -> TableRead {
        match source {
            Source::Table { name, alias } if !Self::is_cte(name, ctes) => {
                match self.resolve(name) {
                    None => TableRead {
                        label: alias
                            .map(str::to_string)
                            .unwrap_or_else(|| name.table_name().name),
                        ..TableRead::default()
                    },
                    Some(key) => self.table_read(&key),
                }
            }
            Source::Table { name, .. } => {
                let cte = name.table_name().name;
                let columns = self.columns_of(source, ctes);
                let query = cte_query(tree, &cte, columns.as_deref());
                self.query_read(format!("CTE {cte}"), query)
            }
            Source::Subquery(q) => {
                let mut query = (*q).clone();
                if query.with.is_none() {
                    query.with = tree.with.clone();
                }
                self.query_read("the subquery".into(), query)
            }
        }
    }

    fn query_read(&self, label: String, query: Query) -> TableRead {
        let sql = kumosql_sql::printer::query_to_sql_compact(&query);
        if let Some(found) = self.reads.borrow().get(&sql) {
            return found.clone();
        }
        let read = match self.ctx.profile_query(&query) {
            Some(mut found) => {
                found.label = label;
                found
            }
            None => TableRead {
                label,
                ..TableRead::default()
            },
        };
        self.reads.borrow_mut().insert(sql, read.clone());
        read
    }

    /// Column meanings and grain of the project table `key` (a model or a declared source).
    pub fn table_read(&self, key: &str) -> TableRead {
        if self.ctx.is_model(key) {
            return match self.ctx.profile(key) {
                Some(mut found) => {
                    found.label = short(key);
                    found
                }
                None => TableRead {
                    label: short(key),
                    ..TableRead::default()
                },
            };
        }
        let meanings = self
            .ctx
            .columns(key)
            .unwrap_or_default()
            .into_iter()
            .map(|name| {
                let meaning = format!("col:{key}.{}", name.to_lowercase());
                (name, Some(meaning))
            })
            .collect();
        TableRead {
            label: short(key),
            meanings,
            grain: self.ctx.source_grain(key),
        }
    }
}

/// `WITH <the CTEs of tree> SELECT <its columns> FROM name`: the CTE as a query of its own.
fn cte_query(tree: &Query, name: &str, columns: Option<&[String]>) -> Query {
    let projection = match columns {
        Some(names) if !names.is_empty() => names
            .iter()
            .map(|c| SelectItem::Expr {
                expr: Expr::ident(c),
                alias: None,
            })
            .collect(),
        _ => vec![SelectItem::Wildcard(Default::default())],
    };
    let shown = projection
        .iter()
        .map(|p| match p {
            SelectItem::Expr { expr, .. } => expr_to_sql(expr),
            _ => "*".to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT {shown} FROM `{}`", name.replace('`', ""));
    let mut query = kumosql_sql::parse_query(&sql).unwrap_or_else(|_| tree.clone());
    query.with = tree.with.clone();
    query
}

// ------------------------------------------------------------------ meanings

fn start_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:col:|field\(|agg:|window:|union\()").expect("valid"))
}

fn col_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(&format!("^{SOURCE_COLUMN}")).expect("valid"))
}

fn call_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z_][A-Za-z_0-9.]*\(").expect("valid"))
}

fn over_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*(?:(?:IGNORE|RESPECT) NULLS\s*)?OVER\s*\(").expect("valid"))
}

fn placeholder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b__kumo_m(\d+)\b").expect("valid"))
}

fn skip_quoted(text: &[u8], start: usize) -> usize {
    let quote = text[start];
    let mut index = start + 1;
    while index < text.len() {
        if text[index] == b'\\' {
            // skip the backslash and the whole escaped character (UTF-8 continuation bytes too),
            // so the index stays on a character boundary
            index += 2;
            while index < text.len() && (text[index] & 0b1100_0000) == 0b1000_0000 {
                index += 1;
            }
            continue;
        }
        if text[index] == quote {
            return index + 1;
        }
        index += 1;
    }
    text.len()
}

/// The index after the parenthesis that closes the one at `start`.
fn close(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut index = start;
    while index < bytes.len() {
        let c = bytes[index];
        if matches!(c, b'\'' | b'"' | b'`') {
            index = skip_quoted(bytes, index);
            continue;
        }
        if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(index + 1);
            }
        }
        index += 1;
    }
    None
}

fn token_end(text: &str, index: usize, kind: &str) -> Option<usize> {
    match kind {
        "col:" => col_re().find(&text[index..]).map(|m| index + m.end()),
        "field(" | "union(" => close(text, index + kind.len() - 1),
        _ => {
            let after = index + kind.len();
            let call = call_re().find(&text[after..])?;
            let end = close(text, after + call.end() - 1)?;
            if kind == "agg:" {
                return Some(end);
            }
            let over = over_re().find(&text[end..])?;
            close(text, end + over.end() - 1)
        }
    }
}

/// A meaning (`col:...`, `agg:...`, an expression of those) parsed as SQL, each meaning token a
/// placeholder column (`__kumo_m0`).
pub fn meaning_tree(text: &str) -> Option<(Expr, Vec<String>)> {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut index = 0;
    while index < text.len() {
        let c = bytes[index];
        if matches!(c, b'\'' | b'"' | b'`') {
            let end = skip_quoted(bytes, index);
            out.push_str(&text[index..end]);
            index = end;
            continue;
        }
        if text.is_char_boundary(index) {
            if let Some(start) = start_re().find(&text[index..]) {
                let before_ok = index == 0 || {
                    let prev = bytes[index - 1];
                    !(prev.is_ascii_alphanumeric() || prev == b'_')
                };
                if before_ok {
                    let end = token_end(text, index, start.as_str())?;
                    tokens.push(text[index..end].to_string());
                    out.push_str(&format!("__kumo_m{}", tokens.len() - 1));
                    index = end;
                    continue;
                }
            }
        }
        let ch = text[index..].chars().next()?;
        out.push(ch);
        index += ch.len_utf8();
    }
    let tree = parse_expr(&out).ok()?;
    Some((tree, tokens))
}

fn upper_functions(expr: &mut Expr) {
    kumosql_sql::ast::walk_expr_mut(expr, false, &mut |e| {
        if let Expr::Function(f) = e {
            for part in f.name.0.iter_mut() {
                if !part.quoted {
                    part.value = part.value.to_ascii_uppercase();
                }
            }
        }
    });
    if let Expr::Function(f) = expr {
        for part in f.name.0.iter_mut() {
            if !part.quoted {
                part.value = part.value.to_ascii_uppercase();
            }
        }
    }
}

/// A meaning tree back as text, with the placeholders put back.
pub fn meaning_text(node: &Expr, tokens: &[String]) -> String {
    let mut node = unparen(node).clone();
    upper_functions(&mut node);
    let text = expr_to_sql(&node);
    placeholder_re()
        .replace_all(&text, |caps: &regex::Captures<'_>| {
            let i: usize = caps[1].parse().unwrap_or(usize::MAX);
            tokens
                .get(i)
                .cloned()
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned()
}

/// One spelling of a meaning, so a part of a ratio compares with a column's meaning.
pub fn normal_meaning(meaning: Option<&str>) -> Option<String> {
    let meaning = meaning.filter(|m| !m.is_empty())?;
    let text = meaning.strip_prefix("expr:").unwrap_or(meaning);
    match meaning_tree(text) {
        None => Some(text.split_whitespace().collect::<Vec<_>>().join(" ")),
        Some((tree, tokens)) => Some(meaning_text(&tree, &tokens)),
    }
}

/// The numerator and denominator meanings of a ratio column's meaning, or `None`.
pub fn ratio_parts(meaning: Option<&str>) -> Option<(String, String)> {
    let meaning = meaning.filter(|m| !m.is_empty())?;
    if meaning.starts_with("agg:AVG(")
        && !meaning.starts_with("agg:AVG(DISTINCT ")
        && close(meaning, "agg:AVG".len()) == Some(meaning.len())
    {
        let inner = &meaning["agg:AVG(".len()..meaning.len() - 1];
        return Some((format!("agg:SUM({inner})"), format!("agg:COUNT({inner})")));
    }
    let text = meaning.strip_prefix("expr:").unwrap_or(meaning);
    let (tree, tokens) = meaning_tree(text)?;
    let (_, numerator, denominator) = division(peel(&tree).0)?;
    Some((
        meaning_text(part(numerator), &tokens),
        meaning_text(part(denominator), &tokens),
    ))
}

fn carrier(meaning: &str, read: &TableRead) -> Option<String> {
    let target = normal_meaning(Some(meaning));
    read.meanings
        .iter()
        .find(|(_, other)| {
            other.as_deref().is_some_and(|o| !o.is_empty())
                && normal_meaning(other.as_deref()) == target
        })
        .map(|(name, _)| name.clone())
}

fn meaning_of(read: Option<&TableRead>, name: &str) -> Option<String> {
    let read = read?;
    if let Some(found) = read.meanings.get(name) {
        return found.clone();
    }
    read.meanings
        .iter()
        .find(|(n, _)| n.to_lowercase() == name.to_lowercase())
        .and_then(|(_, m)| m.clone())
}

// ------------------------------------------------------------------ outside SQL

/// A column of a project table that is a ratio, and which columns of that table hold its parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRatio {
    pub ratio: Ratio,
    /// Constant factors applied on the way from where it is computed.
    pub scale: Vec<String>,
    /// The columns of the table that hold the numerator and the denominator.
    pub numerator: Option<String>,
    pub denominator: Option<String>,
    /// The denominator is a value of each row: the division may convert a unit.
    pub per_row: bool,
}

impl ColumnRatio {
    /// Where the ratio is computed, in words: `ds.daily` or `ds.daily (CTE totals)`.
    pub fn place(&self) -> String {
        place(&self.ratio)
    }
}

/// What [`column_ratio`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnRatioResult {
    Ratio(Box<ColumnRatio>),
    /// The lineage could not be followed; the reason says why.
    Unknown(String),
    /// Not a ratio, or not a model.
    NotARatio,
}

/// Whether `column` of the project model `key` is a ratio, by the rule an aggregate's argument is
/// judged by (for Malloy measures and other aggregates that name a table's column).
pub fn column_ratio(walker: &Walker<'_>, key: &str, column: &str) -> ColumnRatioResult {
    if !walker.ctx.is_model(key) {
        return ColumnRatioResult::NotARatio;
    }
    let trace = walker.model(key, column, 0);
    let Some(ratio) = trace.ratio else {
        return if trace.unknown.is_empty() {
            ColumnRatioResult::NotARatio
        } else {
            ColumnRatioResult::Unknown(trace.unknown)
        };
    };
    let read = walker.table_read(key);
    let parts = ratio_parts(meaning_of(Some(&read), column).as_deref());
    let (numerator, denominator) = match &parts {
        Some((n, d)) => (carrier(n, &read), carrier(d, &read)),
        None => (None, None),
    };
    let per_row = match &parts {
        None => ratio.per_row,
        Some((_, d)) => !d.starts_with("agg:"),
    };
    ColumnRatioResult::Ratio(Box::new(ColumnRatio {
        ratio,
        scale: trace.scale,
        numerator,
        denominator,
        per_row,
    }))
}

/// `(operator, numerator, denominator, scale)` when `node` is a ratio as written.
pub fn expression_ratio(node: &Expr) -> Option<(String, String, String, Vec<String>)> {
    let (peeled, scale) = peel(node);
    let (op, numerator, denominator) = division(peeled)?;
    Some((
        op,
        expr_to_sql(part(numerator)),
        expr_to_sql(part(denominator)),
        scale,
    ))
}

// ------------------------------------------------------------------ one aggregate

/// One `AVG` or `SUM` of a ratio, judged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub aggregate: String,
    /// `caution` (a finding) or `note` (the grain does not change).
    pub level: String,
    pub ratio: Ratio,
    pub what: String,
    pub fix: String,
    pub numerator: String,
    pub denominator: String,
    /// The rewrite, or `""` when a part is unknown.
    pub rewrite: String,
    pub same_hop: bool,
    pub subject: String,
    pub claim: String,
}

/// What [`judge`] says about one aggregate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judged {
    Site(Box<Site>),
    /// The argument could not be followed.
    Unknown(Box<Trace>),
    /// Not a ratio.
    None,
}

fn why(kind: &str, names: &[&str]) -> &'static str {
    let avg = names.contains(&"AVG");
    match (kind, avg) {
        ("average", true) => "an average of averages weights every group alike, whatever its rows",
        ("average", false) => "a sum of averages is not a total",
        (_, true) => "an average of per-row ratios is not the ratio of the totals",
        (_, false) => "a sum of ratios is not a ratio of the totals",
    }
}

fn rewrite(op: &str, numerator: &str, denominator: &str, scale: &[String], summed: bool) -> String {
    let (top, bottom) = if summed {
        (format!("SUM({numerator})"), format!("SUM({denominator})"))
    } else {
        (numerator.to_string(), denominator.to_string())
    };
    let mut text = if op == "/" {
        format!("{top} / {bottom}")
    } else {
        format!("{op}({top}, {bottom})")
    };
    for factor in scale {
        text.push(' ');
        text.push_str(factor);
    }
    text
}

fn place(ratio: &Ratio) -> String {
    if ratio.model.is_empty() {
        return if ratio.scope.is_empty() {
            "the draft".into()
        } else {
            format!("the draft's {}", ratio.scope)
        };
    }
    let mut text = short(&ratio.model);
    if !ratio.scope.is_empty() {
        text.push_str(&format!(" ({})", ratio.scope));
    }
    text
}

/// The source columns `select` groups by (lower case), or `None` when an item is not a column.
fn group_names(select: &Select, alias: &str) -> Option<HashSet<String>> {
    let Some(group) = &select.group_by else {
        return Some(HashSet::new());
    };
    let projections: Vec<Option<&Expr>> = select
        .projection
        .iter()
        .map(|p| match p {
            SelectItem::Expr { expr, .. } => Some(expr),
            _ => None,
        })
        .collect();
    let aliased: HashMap<String, &Expr> = select
        .projection
        .iter()
        .filter_map(|p| match p {
            SelectItem::Expr { expr, .. } => p.output_name().map(|n| (n.to_lowercase(), expr)),
            _ => None,
        })
        .collect();
    let items: Vec<&Expr> = match group {
        GroupBy::All => projections
            .iter()
            .flatten()
            .filter(|p| !has_aggregate(p))
            .copied()
            .collect(),
        GroupBy::Items(items) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    GroupByItem::Expr(e) => out.push(e),
                    _ => return None,
                }
            }
            out
        }
    };
    let mut names = HashSet::new();
    for item in items {
        let mut item = item;
        if let Expr::Literal(Literal::Int(n)) = item {
            if let Ok(i) = n.parse::<usize>() {
                if i > 0 && i <= projections.len() {
                    item = projections[i - 1]?;
                }
            }
        } else if let Some((None, name)) = column_of(item) {
            if let Some(found) = aliased.get(&name.to_lowercase()) {
                if column_of(found).is_some() {
                    item = found;
                }
            }
        }
        let item = unparen(item);
        let (qualifier, name) = column_of(item)?;
        if let Some(q) = qualifier {
            if q.to_lowercase() != alias.to_lowercase() {
                continue;
            }
        }
        names.insert(name.to_lowercase());
    }
    Some(names)
}

fn same_grain(
    walker: &Walker<'_>,
    select: &Select,
    tree: &Query,
    ctes: &Ctes<'_>,
) -> Option<TableRead> {
    let found = sources(select);
    let has_joins = select.from.iter().any(|t| !t.joins.is_empty()) || select.from.len() > 1;
    if found.len() != 1 || has_joins {
        return None;
    }
    let source = *found.values().next()?;
    let read = walker.read(&source, tree, ctes);
    let grain = read.grain.clone()?;
    let names = group_names(select, &source.alias_or_name())?;
    grain
        .iter()
        .all(|k| names.contains(&k.to_lowercase()))
        .then_some(read)
}

/// A [`Judged::Site`] for an `AVG` or `SUM` of a ratio, [`Judged::Unknown`] when the argument
/// could not be followed, [`Judged::None`] when it is not a ratio.
pub fn judge(
    walker: &Walker<'_>,
    aggregate: &Function,
    select: &Select,
    tree: &Query,
    model: &str,
) -> Judged {
    walker.register(tree);
    let found_ctes = ctes(tree);
    judge_in(walker, aggregate, select, tree, &found_ctes, model)
}

fn judge_in(
    walker: &Walker<'_>,
    aggregate: &Function,
    select: &Select,
    tree: &Query,
    ctes: &Ctes<'_>,
    model: &str,
) -> Judged {
    let args = expr_args(aggregate);
    if args.len() != 1 {
        return Judged::None;
    }
    let argument = args[0];
    let trace = walker.argument(argument, select, ctes, model);
    let Some(ratio) = trace.ratio.clone() else {
        return if trace.unknown.is_empty() {
            Judged::None
        } else {
            Judged::Unknown(Box::new(trace))
        };
    };
    let name = function_name(aggregate);
    let name = name.as_str();
    let shown = clip(
        &expr_to_sql(&Expr::Function(Box::new(aggregate.clone()))),
        70,
    );
    let same_hop = ratio.select == address(select);
    let written = rewrite(
        &ratio.op,
        &ratio.numerator,
        &ratio.denominator,
        &trace.scale,
        !ratio.aggregated,
    );

    let (numerator, denominator, rewritten, conversion, holder, peeled);
    if same_hop {
        numerator = ratio.numerator.clone();
        denominator = ratio.denominator.clone();
        rewritten = written.clone();
        let meaning = ratio.denominator_column.as_ref().and_then(|bottom| {
            let (q, n) = column_of(bottom)?;
            let source = walker.source_of(q, n, select, ctes).0?;
            meaning_of(Some(&walker.read(&source, tree, ctes)), n)
        });
        conversion = match meaning {
            None => ratio.per_row,
            Some(m) => !m.starts_with("agg:"),
        };
        holder = String::new();
        peeled = None;
    } else {
        let p = peel(argument).0;
        peeled = column_of(p);
        let read = peeled.and_then(|(q, n)| {
            let source = walker.source_of(q, n, select, ctes).0?;
            Some(walker.read(&source, tree, ctes))
        });
        let parts = match (&read, peeled) {
            (Some(r), Some((_, n))) => ratio_parts(meaning_of(Some(r), n).as_deref()),
            _ => None,
        };
        let carriers = match (&parts, &read) {
            (Some((n, d)), Some(r)) => (carrier(n, r), carrier(d, r)),
            _ => (None, None),
        };
        holder = read
            .as_ref()
            .map(|r| r.label.clone())
            .unwrap_or_else(|| "the table it reads".into());
        numerator = carriers.0.clone().unwrap_or_else(|| "unknown".into());
        denominator = carriers.1.clone().unwrap_or_else(|| "unknown".into());
        let qualifier = peeled
            .and_then(|(q, _)| q)
            .map(|q| format!("{q}."))
            .unwrap_or_default();
        rewritten = match &carriers {
            (Some(n), Some(d)) => rewrite(
                &ratio.op,
                &format!("{qualifier}{n}"),
                &format!("{qualifier}{d}"),
                &trace.scale,
                true,
            ),
            _ => String::new(),
        };
        conversion = match &parts {
            None => ratio.per_row,
            Some((_, d)) => !d.starts_with("agg:"),
        };
    }

    let computed = if ratio.kind == "average" {
        format!("an average, {}", ratio.written)
    } else {
        ratio.written.clone()
    };
    let claim = if same_hop {
        "a per-row ratio".to_string()
    } else {
        let same_name =
            peeled.is_some_and(|(_, n)| ratio.column.to_lowercase() == n.to_lowercase());
        let it = if same_name || ratio.column.is_empty() {
            "it".to_string()
        } else {
            ratio.column.clone()
        };
        format!("a ratio: {} computes {it} as {computed}", place(&ratio))
    };
    let verb = if name == "AVG" { "averages" } else { "adds up" };
    let what = format!("{shown} {verb} {claim}; {}.", why(&ratio.kind, &[name]));

    if let Some(grain) = same_grain(walker, select, tree, ctes) {
        let keys = grain.grain.clone().unwrap_or_default().join(", ");
        let coarser = if rewritten.is_empty() {
            &written
        } else {
            &rewritten
        };
        let note = format!(
            "{shown} reads {}, which has one row per ({keys}), and groups by all of them: each group holds one row, so the {name} is the ratio itself. A coarser grouping needs {coarser}.",
            grain.label
        );
        return Judged::Site(Box::new(Site {
            aggregate: name.into(),
            level: "note".into(),
            ratio,
            what: clip(&note, 300),
            fix: String::new(),
            numerator,
            denominator,
            rewrite: rewritten,
            same_hop,
            subject: shown,
            claim,
        }));
    }

    let mut fix = if !rewritten.is_empty() {
        format!("Divide the sums instead: {rewritten}.")
    } else {
        let missing = [("numerator", &numerator), ("denominator", &denominator)]
            .iter()
            .filter(|(_, found)| found.as_str() == "unknown")
            .map(|(part, _)| *part)
            .collect::<Vec<_>>()
            .join(" and ");
        format!(
            "Divide the sums instead: {written}, where {} computes the ratio, grouped at the new grain; lineage finds no column of {holder} holding the {missing}.",
            place(&ratio)
        )
    };
    if conversion && ratio.kind == "ratio" {
        fix.push_str(&format!(
            " (If the division converts a unit, such as an exchange rate, the {name} is right.)"
        ));
    }
    Judged::Site(Box::new(Site {
        aggregate: name.into(),
        level: "caution".into(),
        ratio,
        what: clip(&what, 300),
        fix: clip(&fix, 300),
        numerator,
        denominator,
        rewrite: rewritten,
        same_hop,
        subject: shown,
        claim,
    }))
}

/// Every `AVG` and `SUM` (not a window aggregate) of a tree, with the `SELECT` it belongs to.
pub fn aggregates(tree: &Query) -> Vec<(&Function, &Select)> {
    let mut out: Vec<(&Function, &Select)> = Vec::new();
    let mut selects: Vec<&Select> = Vec::new();
    collect_selects(tree, &mut selects);
    for select in selects {
        for e in select_exprs(select) {
            e.walk_shallow(&mut |node| {
                if let Expr::Function(f) = node {
                    if f.over.is_none() && matches!(function_name(f).as_str(), "AVG" | "SUM") {
                        out.push((&**f, select));
                    }
                }
                true
            });
        }
    }
    out
}

fn collect_selects<'q>(tree: &'q Query, out: &mut Vec<&'q Select>) {
    walk_tree(tree, &mut |node| {
        if let Node::Select(select) = node {
            out.push(select);
        }
    });
}

// ------------------------------------------------------------------ check_query

/// A `check_query` finding for the aggregates of one ratio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RatioFinding {
    pub check: String,
    pub level: String,
    pub what: String,
    pub fix: String,
    pub numerator: String,
    pub denominator: String,
}

impl RatioFinding {
    pub fn to_json(&self) -> Value {
        json!({"check": self.check, "level": self.level, "what": self.what, "fix": self.fix,
               "numerator": self.numerator, "denominator": self.denominator})
    }
}

/// What the check says about a draft: findings, notes (same grain) and gaps (`(what, reason)`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftCheck {
    pub findings: Vec<RatioFinding>,
    pub notes: Vec<String>,
    pub gaps: Vec<(String, String)>,
}

/// Run [`check_draft`] directly on GoogleSQL or Dataform SQLX.
pub fn check_sql(sql: &str, ctx: &dyn RatioContext) -> Result<DraftCheck, String> {
    let input = crate::sqlx::prepare(sql).map_err(|e| e.to_string())?;
    let tree = kumosql_sql::parse_query(&input.sql).map_err(|e| e.to_string())?;
    Ok(check_draft(ctx, &tree))
}

/// Check a draft query: one finding per re-aggregated ratio, same-grain cases as notes, and the
/// arguments that could not be followed as gaps.
pub fn check_draft(ctx: &dyn RatioContext, tree: &Query) -> DraftCheck {
    let walker = Walker::new(ctx);
    walker.register(tree);
    let found_ctes = ctes(tree);
    let mut check = DraftCheck::default();
    let mut unknown: IndexMap<String, Vec<String>> = IndexMap::new();
    let mut groups: IndexMap<String, Vec<Site>> = IndexMap::new();
    for (aggregate, select) in aggregates(tree) {
        match judge_in(&walker, aggregate, select, tree, &found_ctes, "") {
            Judged::Unknown(trace) => {
                if trace.unknown != OUTSIDE {
                    let shown = clip(
                        &expr_to_sql(&Expr::Function(Box::new(aggregate.clone()))),
                        50,
                    );
                    unknown.entry(trace.unknown).or_default().push(shown);
                }
            }
            Judged::None => {}
            Judged::Site(site) => {
                if site.level == "note" {
                    if !check.notes.contains(&site.what) {
                        check.notes.push(site.what.clone());
                    }
                    continue;
                }
                let ratio = &site.ratio;
                let key = format!(
                    "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
                    ratio.model,
                    ratio.scope,
                    ratio.column,
                    ratio.written,
                    if site.same_hop { ratio.select } else { 0 },
                    site.fix
                );
                let sites = groups.entry(key).or_default();
                if sites.iter().all(|s| s.subject != site.subject) {
                    sites.push(*site);
                }
            }
        }
    }
    check.findings = groups.values().map(|sites| finding(sites)).collect();
    for (reason, items) in unknown {
        let mut items_unique: Vec<String> = Vec::new();
        for item in items {
            if !items_unique.contains(&item) {
                items_unique.push(item);
            }
        }
        let mut names = items_unique
            .iter()
            .take(EXAMPLES)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if items_unique.len() > EXAMPLES {
            names.push_str(", ...");
        }
        let verb = if items_unique.len() != 1 {
            "s are"
        } else {
            " is"
        };
        check.gaps.push((
            format!(
                "whether {} AVG/SUM argument{verb} a ratio: {names}",
                items_unique.len()
            ),
            clip(&reason, 160),
        ));
    }
    check
}

fn finding(sites: &[Site]) -> RatioFinding {
    let first = &sites[0];
    let mut what = first.what.clone();
    if sites.len() > 1 {
        let names: Vec<&str> = sites.iter().map(|s| s.aggregate.as_str()).collect();
        let mut subjects = sites
            .iter()
            .take(2)
            .map(|s| s.subject.clone())
            .collect::<Vec<_>>()
            .join(", ");
        if sites.len() > 2 {
            subjects.push_str(&format!(" and {} more", sites.len() - 2));
        }
        what = clip(
            &format!(
                "{subjects} re-aggregate {}; {}.",
                first.claim,
                why(&first.ratio.kind, &names)
            ),
            300,
        );
    }
    RatioFinding {
        check: CHECK.into(),
        level: "caution".into(),
        what,
        fix: first.fix.clone(),
        numerator: clip(&first.numerator, 60),
        denominator: clip(&first.denominator, 60),
    }
}

// ------------------------------------------------------------------ project_checks

/// A model that averages or sums a ratio computed upstream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRatioFinding {
    pub model: String,
    pub line: String,
    /// The model that computes the ratio, when it is another one.
    pub related: Vec<String>,
}

/// Models (`keys`, in the order given) that average or sum a ratio computed upstream (in another
/// model, a CTE or a subquery). Same-grain cases and ratios computed in the aggregating `SELECT`
/// itself are left out.
pub fn project_findings<'k>(
    ctx: &dyn RatioContext,
    keys: impl IntoIterator<Item = &'k str>,
) -> Vec<ProjectRatioFinding> {
    let walker = Walker::new(ctx);
    let mut found = Vec::new();
    for key in keys {
        let Some(tree) = ctx.parsed(key) else {
            continue;
        };
        walker.register(tree);
        let found_ctes = ctes(tree);
        let mut seen: HashSet<String> = HashSet::new();
        for (aggregate, select) in aggregates(tree) {
            let Judged::Site(site) = judge_in(&walker, aggregate, select, tree, &found_ctes, key)
            else {
                continue;
            };
            if site.level != "caution" || site.same_hop {
                continue;
            }
            let ratio = &site.ratio;
            let origin = if ratio.model != key {
                short(&ratio.model)
            } else if ratio.scope.is_empty() {
                "its own query".to_string()
            } else {
                ratio.scope.clone()
            };
            let fix = if site.rewrite.is_empty() {
                "re-aggregates a ratio whose parts it does not have".to_string()
            } else {
                format!("should be {}", site.rewrite)
            };
            let shown = clip(
                &expr_to_sql(&Expr::Function(Box::new(aggregate.clone()))),
                60,
            );
            let line = format!("{}: {shown} {fix}; the ratio is from {origin}", short(key));
            if !seen.insert(line.clone()) {
                continue;
            }
            let related = if !ratio.model.is_empty() && ratio.model != key {
                vec![ratio.model.clone()]
            } else {
                Vec::new()
            };
            found.push(ProjectRatioFinding {
                model: key.to_string(),
                line: clip(&line, 200),
                related,
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use kumosql_sql::parse_query;

    #[test]
    fn ratio_shapes() {
        let ratio = |sql: &str| expression_ratio(&parse_expr(sql).unwrap());
        assert_eq!(
            ratio("SAFE_DIVIDE(actual, budget)").map(|r| (r.0, r.1, r.2)),
            Some(("SAFE_DIVIDE".into(), "actual".into(), "budget".into()))
        );
        let scaled = ratio("ROUND(a / NULLIF(b, 0) * 100, 2)").unwrap();
        assert_eq!(scaled.0, "SAFE_DIVIDE");
        assert_eq!(scaled.2, "b");
        assert_eq!(scaled.3, vec!["* 100".to_string()]);
        // left to right: (100 * a) / b keeps the factor in the numerator
        let inside = ratio("100 * a / b").unwrap();
        assert_eq!((inside.1.as_str(), inside.3.len()), ("100 * a", 0));
        assert!(ratio("a / 100").is_none());
        assert!(ratio("1 / x").is_none());
        assert!(ratio("a / (SELECT MAX(b) FROM t)").is_none());
        assert!(ratio("a / SUM(b) OVER ()").is_none());
        assert!(ratio("a * b").is_none());
        assert!(ratio("IEEE_DIVIDE(a, b)").is_some());
        assert!(ratio("COALESCE(a / b, 0)").is_some());
        assert!(ratio("IF(b > 0, a / b, NULL)").is_some());
    }

    #[test]
    fn meanings_split_at_the_division() {
        assert_eq!(
            ratio_parts(Some(
                "expr:SAFE_DIVIDE(agg:SUM(col:p.d.t.a), agg:SUM(col:p.d.t.b))"
            )),
            Some(("agg:SUM(col:p.d.t.a)".into(), "agg:SUM(col:p.d.t.b)".into()))
        );
        assert_eq!(
            ratio_parts(Some("agg:AVG(col:p.d.t.x)")),
            Some((
                "agg:SUM(col:p.d.t.x)".into(),
                "agg:COUNT(col:p.d.t.x)".into()
            ))
        );
        assert_eq!(ratio_parts(Some("col:p.d.t.x")), None);
        assert_eq!(
            normal_meaning(Some("expr:safe_divide( col:p.d.t.a ,col:p.d.t.b)")),
            Some("SAFE_DIVIDE(col:p.d.t.a, col:p.d.t.b)".into())
        );
    }

    struct NoProject;
    impl RatioContext for NoProject {
        fn resolve(&self, _: &TableName) -> Option<String> {
            None
        }
        fn is_model(&self, _: &str) -> bool {
            false
        }
        fn parsed(&self, _: &str) -> Option<&Query> {
            None
        }
        fn columns(&self, _: &str) -> Option<Vec<String>> {
            None
        }
        fn hop(&self, _: &str, _: &str) -> Option<LineageHop> {
            None
        }
    }

    #[test]
    fn a_draft_that_averages_a_cte_ratio() {
        let tree = parse_query(
            "WITH daily AS (SELECT day, SAFE_DIVIDE(actual, budget) AS utilization FROM spend) \
             SELECT AVG(utilization) AS avg_utilization FROM daily",
        )
        .unwrap();
        let check = check_draft(&NoProject, &tree);
        assert_eq!(check.findings.len(), 1, "{check:?}");
        let finding = &check.findings[0];
        assert!(
            finding.what.contains("averages a ratio"),
            "{}",
            finding.what
        );
        assert!(finding.what.contains("CTE daily"), "{}", finding.what);
        assert!(
            finding
                .fix
                .contains("SAFE_DIVIDE(SUM(actual), SUM(budget))"),
            "{}",
            finding.fix
        );
        assert_eq!(finding.numerator, "unknown");
    }

    #[test]
    fn same_select_ratio_and_weighted_average() {
        let tree = parse_query("SELECT SUM(a / b) AS s FROM t").unwrap();
        let check = check_draft(&NoProject, &tree);
        assert_eq!(check.findings.len(), 1);
        assert!(check.findings[0].what.contains("a per-row ratio"));
        assert!(check.findings[0].fix.contains("SUM(a) / SUM(b)"));
        let right = parse_query("SELECT SUM(r * w) / SUM(w) AS x FROM t").unwrap();
        assert!(check_draft(&NoProject, &right).findings.is_empty());
        let window = parse_query("SELECT AVG(a / b) OVER (ORDER BY d) AS m FROM t").unwrap();
        assert!(check_draft(&NoProject, &window).findings.is_empty());
        let max = parse_query("SELECT MAX(a / b) AS m FROM t").unwrap();
        assert!(check_draft(&NoProject, &max).findings.is_empty());
    }
}
