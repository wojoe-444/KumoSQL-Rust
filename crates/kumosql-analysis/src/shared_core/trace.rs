//! Reads one query as joined base tables, filters, a rollup and output columns on base columns.
//!
//! A [`Rel`] is that reading. A column of base table node `n` is written `~n.column`, so an
//! expression carries its origin through CTEs, subqueries and the in-repo models it was read
//! from. What does not fit one `SELECT` over joined tables is kept as a blocker: the joins and
//! expressions found are still compared, and only the rewrite is refused.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use kumosql_pipeline::sqlutil::{
    base_function_name, has_aggregate, has_subquery, has_window, is_aggregate_call, is_column,
    node_count, replace_columns, split_and, split_and_opt, transform_bottom_up, visit_columns,
};
use kumosql_pipeline::{Pipeline, SchemaFile};
use kumosql_sql::ast::*;
use kumosql_sql::expr_to_sql;

use crate::stand_in_discovery::{last_part, tokens, WrapperInfo};

/// Past this an expression, or a relation, is no longer followed.
const MAX_EXPR_NODES: usize = 1_500;
const MAX_NODES: usize = 48;
/// Past these, lineage is cut off: it is evidence, and a repository has thousands of models.
const MAX_LINEAGE_JOINS: usize = 256;
const MAX_LINEAGE_COLUMNS: usize = 1_000;
const MAX_ORIGINS: usize = 8;
const MAX_ORIGIN_TEXT: usize = 2_000;

const UNRESOLVED: &str = "~?";

/// How a node joins the ones before it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Step {
    pub kind: JoinKind,
    /// `(mine, other)`: an expression on this node and the earlier one it equals.
    pub on: Vec<(Expr, Expr)>,
    /// Other conditions of an outer join.
    pub extra: Vec<Expr>,
}

/// One read of a base table.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Node {
    /// The table it counts as (stand-ins and wrappers folded).
    pub table: String,
    /// The table it reads.
    pub read: String,
    /// Conditions applied to the table before it is joined, on its own columns.
    pub filters: Vec<Expr>,
    pub qualify: Vec<Expr>,
    pub step: Option<Step>,
    /// The query it stands for, when it is a rollup or a ranking rather than a table.
    pub derived: Option<Rc<Derived>>,
    /// Set when `read` is an in-repo wrapper read as a table of its own.
    pub mirror: Option<Rc<Mirror>>,
    /// What the table was built from, when it stands for a query that was not inlined.
    pub lineage: Option<Rc<Lineage>>,
}

/// An in-repo copy of one source table.
#[derive(Debug, PartialEq)]
pub(super) struct Mirror {
    /// The source it copies.
    pub root: String,
    /// It keeps every row of it, once.
    pub unfiltered: bool,
    /// Listed columns that are the source's column of that name.
    same: BTreeSet<String>,
    /// Listed columns that are something else.
    other: BTreeSet<String>,
    /// A star carries unlisted source columns, all but these.
    star: Option<BTreeSet<String>>,
}

impl Mirror {
    /// Whether `column` of the copy is the source's column of that name.
    pub fn carries(&self, column: &str) -> bool {
        self.same.contains(column)
            || (!self.other.contains(column)
                && self.star.as_ref().is_some_and(|x| !x.contains(column)))
    }

    /// The copy that the wrapper `key`, read as `rel`, makes of its source.
    fn of(key: &str, info: &WrapperInfo, rel: &Rel) -> Mirror {
        // a node whose columns are the source's own
        let source = |n: usize| {
            rel.nodes.get(n).is_some_and(|node| {
                node.read != key
                    && node.derived.is_none()
                    && node.filters.is_empty()
                    && node.qualify.is_empty()
                    && node.step.as_ref().is_none_or(|s| s.extra.is_empty())
            })
        };
        let mut same = BTreeSet::new();
        let mut other = BTreeSet::new();
        for (name, e) in &rel.columns {
            let copied = column_of(e).is_some_and(|(n, path)| {
                source(n)
                    && path_text(path) == *name
                    && rel.nodes[n].mirror.as_ref().is_none_or(|m| m.carries(name))
            });
            if copied {
                same.insert(name.clone());
            } else {
                other.insert(name.clone());
            }
        }
        let mut stars = rel
            .open
            .iter()
            .filter(|o| !o.known && source(o.node))
            .peekable();
        let star = stars
            .peek()
            .is_some()
            .then(|| stars.flat_map(|o| o.except.iter().cloned()).collect());
        Mirror {
            root: info.root.clone(),
            unfiltered: !info.has_filter && !info.has_dedup,
            same,
            other,
            star,
        }
    }
}

/// A join, as `(tables, equality)` on base columns.
pub(super) type JoinKey = ([String; 2], String);

/// What a column comes from: an expression on source tables.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Origin {
    pub text: String,
    /// The source table, when the expression is one of its columns.
    pub table: Option<String>,
}

/// One expression of a grain, on source tables.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Key {
    pub text: String,
    /// The `(table, column)`s it reads.
    pub columns: Vec<(String, String)>,
}

/// What a table that stands for a query was built from: a set operation, a subquery or a model
/// that is read as a table. Evidence only: nothing here makes a rewrite valid, and none of it is
/// a join the reading model writes itself.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Lineage {
    /// Every join behind it, over all branches and all upstream models.
    pub joins: BTreeSet<JoinKey>,
    /// Column to its origins; the branches of a union may differ. Unknown columns are left out.
    pub columns: BTreeMap<String, BTreeSet<Origin>>,
    /// The expressions that identify a row; `None` when it is one row per joined row.
    pub grain: Option<BTreeSet<Key>>,
    /// The source table whose rows it keeps.
    pub grain_table: Option<String>,
    /// Its rows are rows of its sources rather than rollups of them.
    pub rows: bool,
    /// Per branch, the one source read through a `*` whose columns are not known. A column that
    /// is not listed is that source's column of the same name.
    pub stars: Vec<Star>,
}

/// A `*` over one source with unknown columns.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Star {
    pub table: String,
    pub except: BTreeSet<String>,
}

impl Lineage {
    /// The origins of the column `name`.
    pub fn origins(&self, name: &str) -> Option<Cow<'_, BTreeSet<Origin>>> {
        let name = name.to_lowercase();
        if let Some(listed) = self.columns.get(&name) {
            return Some(Cow::Borrowed(listed));
        }
        if self.stars.is_empty() || self.stars.iter().any(|s| s.except.contains(&name)) {
            return None;
        }
        let read = self.stars.iter().map(|s| Origin {
            text: format!("{}.{name}", s.table),
            table: Some(s.table.clone()),
        });
        Some(Cow::Owned(read.collect()))
    }

    /// The one source column behind `path`, when every branch agrees on it.
    fn source(&self, path: &[Ident]) -> Option<Origin> {
        let [only] = path else { return None };
        let origins = self.origins(&only.value)?;
        let mut all = origins.iter();
        match (all.next(), all.next()) {
            (Some(origin), None) if origin.table.is_some() => Some(origin.clone()),
            _ => None,
        }
    }
}

/// A joined subquery that keeps its own `SELECT`.
#[derive(Debug, PartialEq)]
pub(super) struct Derived {
    pub query: Query,
    /// The output columns that identify a row, when it is a rollup.
    pub unique: Option<BTreeSet<String>>,
    /// Output columns that are a base table's column: `(table, table.column)`.
    origins: BTreeMap<String, (String, String)>,
}

/// Columns of a node that pass through a star.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Open {
    pub node: usize,
    pub except: Vec<String>,
    /// The table's columns are known, so they are already listed.
    pub known: bool,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Rel {
    pub nodes: Vec<Node>,
    pub filters: Vec<Expr>,
    pub group: Option<Vec<Expr>>,
    pub having: Vec<Expr>,
    pub qualify: Vec<Expr>,
    pub limited: bool,
    /// Lower-case name and definition, in output order.
    pub columns: Vec<(String, Expr)>,
    pub open: Vec<Open>,
    /// Why this is not one `SELECT` over joined tables.
    pub blockers: BTreeSet<String>,
}

/// Stands for a column that holds a whole row of a node, whose columns are not known.
pub(super) const WHOLE_ROW: &str = "~row";

pub(super) fn column(node: usize, name: &str) -> Expr {
    Expr::CompoundIdentifier(vec![
        Ident::new(format!("~{node}")),
        Ident::new(name.to_lowercase()),
    ])
}

/// The node and the column path of a traced column reference.
pub(super) fn column_of(e: &Expr) -> Option<(usize, &[Ident])> {
    match e {
        Expr::CompoundIdentifier(parts) if parts.len() > 1 => {
            let node = parts[0].value.strip_prefix('~')?.parse().ok()?;
            Some((node, &parts[1..]))
        }
        _ => None,
    }
}

/// The nodes an expression reads.
pub(super) fn nodes_of(e: &Expr) -> BTreeSet<usize> {
    let mut out = BTreeSet::new();
    visit_columns(e, &mut |c| {
        out.extend(column_of(c).map(|(n, _)| n));
    });
    out
}

/// Whether part of `e` could not be followed to a base column.
pub(super) fn unresolved(e: &Expr) -> bool {
    let mut found = has_subquery(e);
    visit_columns(e, &mut |c| found |= column_of(c).is_none());
    found
}

/// `e` with every node number changed by `f`.
pub(super) fn renumber(e: &Expr, f: &dyn Fn(usize) -> usize) -> Expr {
    let mut out = e.clone();
    let _ = replace_columns::<()>(&mut out, &mut |c| {
        Ok(match (column_of(c), c) {
            (Some((n, _)), Expr::CompoundIdentifier(parts)) => {
                let mut parts = parts.clone();
                parts[0] = Ident::new(format!("~{}", f(n)));
                Expr::CompoundIdentifier(parts)
            }
            _ => c.clone(),
        })
    });
    out
}

impl Rel {
    pub fn renumbered(&self, offset: usize) -> Rel {
        let f = |n: usize| n + offset;
        let all = |v: &[Expr]| v.iter().map(|e| renumber(e, &f)).collect::<Vec<_>>();
        Rel {
            nodes: self
                .nodes
                .iter()
                .map(|n| Node {
                    table: n.table.clone(),
                    read: n.read.clone(),
                    filters: all(&n.filters),
                    qualify: all(&n.qualify),
                    step: n.step.as_ref().map(|s| Step {
                        kind: s.kind,
                        on: s
                            .on
                            .iter()
                            .map(|(a, b)| (renumber(a, &f), renumber(b, &f)))
                            .collect(),
                        extra: all(&s.extra),
                    }),
                    derived: n.derived.clone(),
                    mirror: n.mirror.clone(),
                    lineage: n.lineage.clone(),
                })
                .collect(),
            filters: all(&self.filters),
            group: self.group.as_deref().map(all),
            having: all(&self.having),
            qualify: all(&self.qualify),
            limited: self.limited,
            columns: self
                .columns
                .iter()
                .map(|(n, e)| (n.clone(), renumber(e, &f)))
                .collect(),
            open: self
                .open
                .iter()
                .map(|o| Open {
                    node: o.node + offset,
                    ..o.clone()
                })
                .collect(),
            blockers: self.blockers.clone(),
        }
    }

    fn windowed(&self) -> bool {
        !self.qualify.is_empty() || self.columns.iter().any(|(_, e)| has_window(e))
    }

    fn outer_joined_only(&self) -> bool {
        let mut rest = self.nodes.iter().skip(1);
        rest.all(|n| matches!(&n.step, Some(s) if s.kind == JoinKind::Left))
    }

    pub fn fits_outer_join(mut self) -> bool {
        self.seal(true) && self.outer_joined_only()
    }

    /// Whether this is one row per row of the joined tables, moving a single table's own
    /// conditions into its node when that makes it so. `outer`: it is about to be joined by an
    /// outer join, so its filters may not float up.
    pub fn seal(&mut self, outer: bool) -> bool {
        if self.group.is_some()
            || self.limited
            || !self.blockers.is_empty()
            || self.columns.iter().any(|(_, e)| has_window(e))
        {
            return false;
        }
        if self.qualify.is_empty() && (!outer || self.filters.is_empty()) {
            return true;
        }
        if self.nodes.len() != 1 {
            return false;
        }
        let node = &mut self.nodes[0];
        node.filters.append(&mut self.filters);
        node.qualify.append(&mut self.qualify);
        true
    }
}

/// What a model writes itself, in the scope it was written in.
#[derive(Debug, Default)]
pub(super) struct Own {
    /// `(tables, equality)` of each join, on base columns.
    pub joins: BTreeSet<([String; 2], String)>,
    /// Joins to a rollup of a table, as if to the table: alike, but not the same logic.
    pub near_joins: BTreeSet<([String; 2], String)>,
    /// Canonical text of each derived expression.
    pub expressions: BTreeMap<String, OwnExpr>,
    /// `(cte, source)`.
    pub pass_through: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct OwnExpr {
    /// `WHEN`s it holds; 0 for an expression that is no `CASE`.
    pub branches: usize,
    /// Names given to exactly this expression.
    pub names: Vec<String>,
    /// Names of columns that use it inside something larger.
    pub inner_names: Vec<String>,
}

/// Canonical text over a relation's nodes: tables by name, and by role when read twice.
pub(super) struct Naming {
    names: Vec<String>,
    /// Columns a join makes equal, to the one written.
    same: BTreeMap<(usize, String), (usize, String)>,
}

impl Naming {
    pub fn of(nodes: &[Node]) -> Naming {
        let mut count: BTreeMap<&str, usize> = BTreeMap::new();
        for n in nodes {
            *count.entry(n.table.as_str()).or_default() += 1;
        }
        let names: Vec<String> = nodes
            .iter()
            .map(|n| {
                if count[n.table.as_str()] < 2 {
                    return n.table.clone();
                }
                let role = n
                    .step
                    .iter()
                    .flat_map(|s| &s.on)
                    .filter_map(|(_, other)| column_of(other))
                    .map(|(_, path)| path_text(path))
                    .collect::<Vec<_>>()
                    .join("+");
                format!("{}@{role}", n.table)
            })
            .collect();
        let mut naming = Naming {
            names,
            same: BTreeMap::new(),
        };
        for n in nodes {
            for (a, b) in n.step.iter().flat_map(|s| &s.on) {
                if let (Some((na, pa)), Some((nb, pb))) = (column_of(a), column_of(b)) {
                    naming.equate((na, path_text(pa)), (nb, path_text(pb)));
                }
            }
        }
        naming
    }

    /// Only the columns the inner joins make equal.
    pub fn strict(nodes: &[Node]) -> Naming {
        let mut naming = Naming {
            names: Naming::of(nodes).names,
            same: BTreeMap::new(),
        };
        for step in nodes.iter().filter_map(|n| n.step.as_ref()) {
            if step.kind == JoinKind::Inner {
                for (a, b) in &step.on {
                    naming.join(a, b);
                }
            }
        }
        naming
    }

    /// Read two joined columns as one.
    pub fn join(&mut self, a: &Expr, b: &Expr) {
        if let (Some((na, pa)), Some((nb, pb))) = (column_of(a), column_of(b)) {
            if na < self.names.len() && nb < self.names.len() {
                self.equate((na, path_text(pa)), (nb, path_text(pb)));
            }
        }
    }

    fn equate(&mut self, a: (usize, String), b: (usize, String)) {
        let (a, b) = (self.root(a), self.root(b));
        if a == b {
            return;
        }
        let key = |x: &(usize, String)| (self.names[x.0].clone(), x.1.clone(), x.0);
        let (keep, drop) = if key(&a) <= key(&b) { (a, b) } else { (b, a) };
        self.same.insert(drop, keep);
    }

    fn root(&self, mut at: (usize, String)) -> (usize, String) {
        while let Some(next) = self.same.get(&at) {
            at = next.clone();
        }
        at
    }

    pub fn text(&self, e: &Expr) -> String {
        canonical_text(e, &mut |node, path| {
            let (node, path) = self.root((node, path_text(path)));
            match self.names.get(node) {
                Some(name) => format!("{name}.{path}"),
                None => format!("~{node}.{path}"),
            }
        })
    }
}

/// `e` with tables by name, equal columns kept apart: what a join or a filter itself says.
pub(super) fn plain_text(e: &Expr, nodes: &[Node]) -> String {
    canonical_text(e, &mut |node, path| {
        format!("{}.{}", nodes[node].table, path_text(path))
    })
}

pub(super) fn path_text(path: &[Ident]) -> String {
    path.iter()
        .map(|p| p.value.to_lowercase())
        .collect::<Vec<_>>()
        .join(".")
}

/// `e` in canonical form, each traced column written by `name`.
pub(super) fn canonical_text(e: &Expr, name: &mut dyn FnMut(usize, &[Ident]) -> String) -> String {
    let mut copy = e.clone();
    let _ = replace_columns::<()>(&mut copy, &mut |c| {
        Ok(match column_of(c) {
            Some((node, path)) => Expr::Identifier(Ident::quoted(name(node, path))),
            None => c.clone(),
        })
    });
    transform_bottom_up(&mut copy, &mut normalize);
    kumosql_pipeline::sqlutil::canon_sql(&copy).replace('`', "")
}

/// Spellings of one thing: no parentheses, `IF` as `CASE`, `IFNULL` as `COALESCE`.
fn normalize(e: &mut Expr) {
    match e {
        Expr::Nested(inner) => *e = (**inner).clone(),
        Expr::Function(f) if f.over.is_none() && f.name.0.len() == 1 => {
            let upper = f.upper_name();
            let args: Vec<Expr> = f
                .args
                .iter()
                .filter_map(|a| match a {
                    FunctionArg::Expr(x) => Some(x.clone()),
                    _ => None,
                })
                .collect();
            if upper == "IF" && args.len() == 3 {
                *e = Expr::Case {
                    operand: None,
                    branches: vec![CaseWhen {
                        condition: args[0].clone(),
                        result: args[1].clone(),
                    }],
                    else_result: (!is_null(&args[2])).then(|| Box::new(args[2].clone())),
                };
            } else if upper == "IFNULL" && args.len() == 2 {
                *e = Expr::function("COALESCE", args);
            }
        }
        Expr::Case { else_result, .. } if else_result.as_deref().is_some_and(is_null) => {
            *else_result = None;
        }
        Expr::Literal(Literal::String(s)) => {
            s.quote = kumosql_sql::token::QuoteStyle::Single;
            s.raw = false;
        }
        _ => {}
    }
}

/// `NULL`, with or without a type: a placeholder in one branch of a union.
fn is_empty_value(e: &Expr) -> bool {
    match e.unnested() {
        Expr::Cast { expr, .. } => is_empty_value(expr),
        e => is_null(e),
    }
}

fn is_null(e: &Expr) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Null))
}

/// A table that only lists dates: joining it is not shared logic.
pub(super) fn is_calendar(table: &str) -> bool {
    let words = tokens(last_part(table));
    let dates = ["date", "dates", "day", "days"];
    let filler = ["dim", "d", "stg", "fiscal", "all", "table", "ref"];
    words.iter().any(|w| w == "calendar" || w == "spine")
        || (words.iter().any(|w| dates.contains(&w.as_str()))
            && words
                .iter()
                .all(|w| dates.contains(&w.as_str()) || filler.contains(&w.as_str())))
}

/// The expression below aggregates that only pick or add up its rows.
pub(super) fn below_aggregate(e: &Expr) -> &Expr {
    let e = e.unnested();
    if let Expr::Function(f) = e {
        if let [FunctionArg::Expr(x)] = f.args.as_slice() {
            let picks = matches!(
                base_function_name(f).as_str(),
                "SUM" | "MAX" | "MIN" | "ANY_VALUE"
            );
            if picks && is_aggregate_call(f) && !f.distinct {
                return below_aggregate(x);
            }
        }
    }
    e
}

/// A truncation of one column to a period: grain, not a definition.
pub(super) fn is_date_bucket(e: &Expr) -> bool {
    match e.unnested() {
        Expr::Function(f) => matches!(
            base_function_name(f).as_str(),
            "DATE_TRUNC" | "TIMESTAMP_TRUNC" | "DATETIME_TRUNC" | "DATE" | "LAST_DAY"
        ),
        Expr::Extract { .. } => true,
        Expr::Cast { expr, .. } => is_date_bucket(expr),
        _ => false,
    }
}

/// The expression a date truncation cuts to a period; `e` itself when it is none.
pub(super) fn below_date_bucket(e: &Expr) -> &Expr {
    if !is_date_bucket(e) {
        return e;
    }
    match e.unnested() {
        Expr::Function(f) => match f.args.first() {
            // `DATE(year, month, day)` builds a date rather than cutting one
            Some(FunctionArg::Expr(x)) if nodes_of(x) == nodes_of(e) => below_date_bucket(x),
            _ => e,
        },
        Expr::Extract { expr, .. } | Expr::Cast { expr, .. } => below_date_bucket(expr),
        _ => e,
    }
}

pub(super) type Env = BTreeMap<String, Rc<Rel>>;

pub(super) struct Source {
    alias: String,
    columns: Vec<(String, Expr)>,
    open: Vec<Open>,
}

impl Source {
    pub fn new(alias: String, rel: &Rel) -> Source {
        Source {
            alias,
            columns: rel.columns.clone(),
            open: rel.open.clone(),
        }
    }
}

/// Traces the models of one pipeline, parents first, keeping each reading for its readers.
pub(super) struct Tracer<'a> {
    pipeline: &'a Pipeline,
    schema: Option<&'a SchemaFile>,
    wrappers: &'a BTreeMap<String, WrapperInfo>,
    /// The table each key counts as.
    canonical: &'a dyn Fn(&str) -> String,
    models: HashMap<String, Rc<Rel>>,
    own: Own,
    /// The lineage of each model read as a table, made when first asked for.
    lineages: RefCell<HashMap<String, Rc<Lineage>>>,
}

impl<'a> Tracer<'a> {
    pub fn new(
        pipeline: &'a Pipeline,
        schema: Option<&'a SchemaFile>,
        wrappers: &'a BTreeMap<String, WrapperInfo>,
        canonical: &'a dyn Fn(&str) -> String,
    ) -> Self {
        Tracer {
            pipeline,
            schema,
            wrappers,
            canonical,
            models: HashMap::new(),
            own: Own::default(),
            lineages: RefCell::default(),
        }
    }

    /// Read a model and remember it for the models that read it.
    pub fn model(&mut self, key: &str, query: &Query) -> (Rc<Rel>, Own) {
        self.own = Own::default();
        let rel = Rc::new(self.query(query, &Env::new()));
        self.lineages.borrow_mut().remove(key);
        self.models.insert(key.to_string(), rel.clone());
        (rel, std::mem::take(&mut self.own))
    }

    fn known_columns(&self, key: &str) -> Vec<String> {
        if let Some(declared) = self.pipeline.source_schema.get(key) {
            if !declared.is_empty() {
                return declared.keys().map(|c| c.to_lowercase()).collect();
            }
        }
        if let Some(fields) = self.schema.and_then(|s| s.fields(key)) {
            return fields.iter().map(|f| f.name.to_lowercase()).collect();
        }
        Vec::new()
    }

    fn leaf(&self, key: &str, columns: Vec<String>) -> Rel {
        Rel {
            nodes: vec![Node {
                table: (self.canonical)(key),
                read: key.to_string(),
                filters: Vec::new(),
                qualify: Vec::new(),
                step: None,
                derived: None,
                mirror: None,
                lineage: self.model_lineage(key),
            }],
            open: vec![Open {
                node: 0,
                except: Vec::new(),
                known: !columns.is_empty(),
            }],
            columns: columns
                .into_iter()
                .map(|c| {
                    let e = column(0, &c);
                    (c, e)
                })
                .collect(),
            ..Rel::default()
        }
    }

    /// A wrapper read as a table of its own: its joins are not its readers' logic.
    fn mirror_leaf(&self, key: &str, info: &WrapperInfo, rel: &Rel) -> Rel {
        let mirror = Mirror::of(key, info, rel);
        let names: Vec<String> = rel.columns.iter().map(|(n, _)| n.clone()).collect();
        let mut leaf = self.leaf(key, names);
        // a star over a table with unknown columns leaves the wrapper's unknown too
        leaf.open[0].known &= rel.open.iter().all(|o| o.known);
        leaf.open[0].except = mirror.star.iter().flatten().cloned().collect();
        leaf.nodes[0].mirror = Some(Rc::new(mirror));
        // it counts as the source itself, not as a query over it
        leaf.nodes[0].lineage = None;
        leaf
    }

    fn model_lineage(&self, key: &str) -> Option<Rc<Lineage>> {
        if let Some(found) = self.lineages.borrow().get(key) {
            return Some(found.clone());
        }
        let lineage = Rc::new(self.lineage_of(self.models.get(key)?));
        let mut lineages = self.lineages.borrow_mut();
        lineages.insert(key.to_string(), lineage.clone());
        Some(lineage)
    }

    fn declared_unique(&self, table: &str, columns: &BTreeSet<String>) -> bool {
        let declared = &self.pipeline.source_unique_keys;
        declared
            .get(table)
            .or_else(|| declared.get(&self.wrappers.get(table)?.root))
            .is_some_and(|keys| {
                keys.iter()
                    .any(|k| !k.is_empty() && k.iter().all(|c| columns.contains(&c.to_lowercase())))
            })
    }

    /// The lineage of one traced relation, seen as a table of its output columns.
    fn lineage_of(&self, rel: &Rel) -> Lineage {
        let unique = |t: &str, c: &BTreeSet<String>| self.declared_unique(t, c);
        let in_repo = |t: &str| self.pipeline.models.contains_key(t);
        let facts = super::plan::Facts {
            declared_unique: &unique,
            in_repo: &in_repo,
        };
        let mut columns = BTreeMap::new();
        for (i, origins) in column_origins(rel).into_iter().enumerate() {
            if columns.len() == MAX_LINEAGE_COLUMNS {
                break;
            }
            if let Some(origins) = origins {
                columns.entry(rel.columns[i].0.clone()).or_insert(origins);
            }
        }
        let node = rel.nodes.get(super::plan::grain_node(&rel.nodes, &facts));
        Lineage {
            joins: bounded(joins_behind(&rel.nodes)),
            columns,
            grain: grain_of(rel, &facts),
            grain_table: node.and_then(source_table),
            rows: rel.group.is_none(),
            stars: star_of(rel).into_iter().flatten().collect(),
        }
    }

    fn table(&self, name: &ObjectName, env: &Env) -> Rel {
        let parts = name.parts();
        if let [only] = parts.as_slice() {
            if let Some(rel) = env.get(&only.to_lowercase()) {
                return (**rel).clone();
            }
        }
        let written = parts.join(".");
        let key = self
            .pipeline
            .resolve(&written)
            .unwrap_or_else(|| written.to_lowercase());
        if let Some(rel) = self.models.get(&key) {
            let wrapper = self.wrappers.get(&key);
            if let Some(info) = wrapper {
                if rel.nodes.len() > 1 || rel.nodes.iter().any(|n| n.read == key) {
                    return self.mirror_leaf(&key, info, rel);
                }
            }
            let mut rel = (**rel).clone();
            if rel.nodes.len() <= MAX_NODES / 2 && rel.seal(false) {
                return rel;
            }
            if let Some(info) = wrapper {
                return self.mirror_leaf(&key, info, &rel);
            }
            let names = rel.columns.into_iter().map(|(n, _)| n).collect();
            return self.leaf(&key, names);
        }
        self.leaf(&key, self.known_columns(&key))
    }

    /// The model a table reference names, as a table instead of its query.
    pub fn model_leaf(&self, factor: &TableFactor, env: &Env) -> Option<Rel> {
        let TableFactor::Table { name, .. } = factor else {
            return None;
        };
        let parts = name.parts();
        if parts.len() == 1 && env.contains_key(&parts[0].to_lowercase()) {
            return None;
        }
        let key = self.pipeline.resolve(&parts.join("."))?;
        let rel = self.models.get(&key)?;
        if let Some(info) = self.wrappers.get(&key) {
            return Some(self.mirror_leaf(&key, info, rel));
        }
        let names = rel.columns.iter().map(|(n, _)| n.clone()).collect();
        Some(self.leaf(&key, names))
    }

    /// A rollup, a ranking or an inner-joined subquery as one table of its output columns.
    fn derive(&self, rel: &Rel) -> Option<Rel> {
        let query = super::plan::relation_query(rel)?;
        let kind = if rel.group.is_some() {
            "grouped"
        } else if rel.windowed() {
            "ranked"
        } else {
            "filtered"
        };
        let sql = kumosql_sql::query_to_sql(&query);
        let digest = kumosql_pipeline::sqlutil::digest(&sql, 8);
        let name = format!("{}#{kind}_{digest}", rel.nodes.first()?.table);
        let unique = rel.group.as_ref().and_then(|keys| {
            keys.iter()
                .filter(|k| !nodes_of(k).is_empty())
                .map(|k| {
                    let named = rel.columns.iter().find(|(_, e)| e == k);
                    named.map(|(n, _)| n.clone())
                })
                .collect()
        });
        let origins = rel
            .columns
            .iter()
            .filter_map(|(n, e)| {
                let (node, _) = column_of(e)?;
                let table = rel.nodes[node].table.clone();
                Some((n.clone(), (table, plain_text(e, &rel.nodes))))
            })
            .collect();
        let names = rel.columns.iter().map(|(n, _)| n.clone()).collect();
        let mut leaf = self.leaf(&name, names);
        leaf.nodes[0].table = name;
        leaf.nodes[0].lineage = Some(Rc::new(self.lineage_of(rel)));
        leaf.nodes[0].derived = Some(Rc::new(Derived {
            query,
            unique,
            origins,
        }));
        Some(leaf)
    }

    /// Something that is not rows of a table we can follow.
    fn opaque(&self, what: &str) -> Rel {
        let mut rel = self.leaf("", Vec::new());
        rel.nodes[0].table = format!("({what})");
        rel.nodes[0].read = format!("({what})");
        rel.blockers.insert(format!("reads {what}"));
        rel
    }

    pub fn factor(&mut self, factor: &TableFactor, env: &Env) -> (Rel, String) {
        let alias = factor.alias().map(|a| a.value.to_lowercase());
        let rel = match factor {
            TableFactor::Table {
                name,
                system_time,
                sample,
                ..
            } => {
                let mut rel = self.table(name, env);
                if system_time.is_some() || sample.is_some() {
                    rel.blockers
                        .insert("reads a table sample or snapshot".into());
                }
                let alias = alias.unwrap_or_else(|| {
                    name.parts()
                        .last()
                        .map(|p| p.rsplit('.').next().unwrap_or(p).to_lowercase())
                        .unwrap_or_default()
                });
                return (rel, alias);
            }
            TableFactor::Derived {
                subquery, sample, ..
            } => {
                let mut rel = self.query(subquery, env);
                if sample.is_some() {
                    rel.blockers
                        .insert("reads a table sample or snapshot".into());
                }
                rel
            }
            TableFactor::NestedJoin { .. } => self.opaque("a parenthesized join"),
            TableFactor::Unnest { .. } => self.opaque("an unnested array"),
            TableFactor::TableFunction { .. } => self.opaque("a table function"),
            TableFactor::Pivot { .. } | TableFactor::Unpivot { .. } => self.opaque("a pivot"),
            TableFactor::MatchRecognize { .. } | TableFactor::Align { .. } => {
                self.opaque("a pattern match")
            }
        };
        (rel, alias.unwrap_or_default())
    }

    fn from(&mut self, from: &[TableWithJoins], env: &Env) -> (Rel, Vec<Source>) {
        let mut acc = Rel::default();
        let mut sources: Vec<Source> = Vec::new();
        if let [TableWithJoins { relation, joins }] = from {
            if joins.is_empty() {
                let (rel, alias) = self.factor(relation, env);
                let source = Source::new(alias, &rel);
                return (rel, vec![source]);
            }
        }
        for item in from {
            let (rel, alias) = self.factor(&item.relation, env);
            self.attach(&mut acc, &mut sources, rel, alias, JoinKind::Cross, None);
            for join in &item.joins {
                let (mut rel, alias) = self.factor(&join.relation, env);
                if matches!(join.kind, JoinKind::Left | JoinKind::Full)
                    && !rel.clone().fits_outer_join()
                {
                    // a model of its own is then joined as the table it is
                    if let Some(leaf) = self.model_leaf(&join.relation, env) {
                        rel = leaf;
                    }
                }
                if join.natural {
                    acc.blockers.insert("uses a natural join".into());
                }
                let on = Some(&join.constraint);
                self.attach(&mut acc, &mut sources, rel, alias, join.kind, on);
            }
        }
        (acc, sources)
    }

    fn attach(
        &mut self,
        acc: &mut Rel,
        sources: &mut Vec<Source>,
        mut rel: Rel,
        alias: String,
        kind: JoinKind,
        constraint: Option<&JoinConstraint>,
    ) {
        let first = acc.nodes.is_empty();
        let outer = matches!(kind, JoinKind::Left | JoinKind::Full);
        if !rel.seal(outer) || (outer && !rel.outer_joined_only()) {
            if let Some(leaf) = self.derive(&rel) {
                rel = leaf;
            } else if rel.group.is_some() {
                acc.blockers.insert("aggregates before joining".into());
            } else {
                acc.blockers
                    .insert("filters, ranks or limits a subquery before joining it".into());
            }
        }
        if matches!(kind, JoinKind::Full | JoinKind::Right) {
            acc.blockers.insert("uses a full or right join".into());
        }
        if acc.nodes.len() + rel.nodes.len() > MAX_NODES {
            let mut lineage = self.lineage_of(&rel);
            lineage.columns.clear();
            lineage.stars.clear();
            rel = self.opaque("too many tables");
            rel.nodes[0].lineage = Some(Rc::new(lineage));
        }
        let offset = acc.nodes.len();
        let rel = rel.renumbered(offset);
        let source = Source::new(alias, &rel);
        acc.blockers.extend(rel.blockers);
        acc.filters.extend(rel.filters);
        acc.nodes.extend(rel.nodes);
        if first {
            sources.push(source);
            return;
        }
        let mut conditions: Vec<Expr> = Vec::new();
        match constraint {
            Some(JoinConstraint::On(e)) => {
                sources.push(source);
                for c in split_and(e.unnested()) {
                    conditions.push(self.expr(c, sources, &[], acc));
                }
            }
            Some(JoinConstraint::Using(names)) => {
                let mut source = source;
                for n in names {
                    let id = Expr::Identifier(n.clone());
                    let left = self.expr(&id, sources, &[], acc);
                    let right = self.expr(&id, std::slice::from_ref(&source), &[], acc);
                    conditions.push(Expr::binary(left, BinaryOperator::Eq, right));
                    // from here on the bare name reads the left side
                    let name = n.value.to_lowercase();
                    source.columns.retain(|(c, _)| *c != name);
                    for o in &mut source.open {
                        o.except.push(name.clone());
                    }
                }
                sources.push(source);
            }
            _ => sources.push(source),
        }
        let strict = outer || kind == JoinKind::Right;
        acc.nodes[offset].step = Some(Step {
            kind: if strict { kind } else { JoinKind::Cross },
            on: Vec::new(),
            extra: Vec::new(),
        });
        if !strict {
            for c in conditions {
                self.condition(acc, c);
            }
            return;
        }
        for c in conditions {
            let pair = equality(&c).and_then(|(a, b)| {
                let (na, nb) = (nodes_of(&a), nodes_of(&b));
                let mine = |n: &BTreeSet<usize>| n.len() == 1 && n.contains(&offset);
                let earlier = |n: &BTreeSet<usize>| n.len() == 1 && n.iter().all(|x| *x < offset);
                if mine(&na) && earlier(&nb) {
                    Some((a, b))
                } else if mine(&nb) && earlier(&na) {
                    Some((b, a))
                } else {
                    None
                }
            });
            if let Some(step) = acc.nodes[offset].step.as_mut() {
                match pair {
                    Some(pair) => step.on.push(pair),
                    None => step.extra.push(c),
                }
            }
        }
        self.record_joins(acc, offset);
    }

    /// Record the equalities of one node's own step.
    fn record_joins(&mut self, acc: &Rel, node: usize) {
        self.own.joins.extend(joins_of(&acc.nodes, node));
        let near = keys(joins_through(&acc.nodes, node, true, true));
        self.own.near_joins.extend(near);
    }

    /// A row condition: an equality between two nodes joins them, anything else filters.
    pub fn condition(&mut self, acc: &mut Rel, c: Expr) {
        if let Some((a, b)) = equality(&c).filter(|_| !unresolved(&c)) {
            let (na, nb) = (nodes_of(&a), nodes_of(&b));
            if let (1, 1, Some(&x), Some(&y)) = (na.len(), nb.len(), na.first(), nb.first()) {
                if x != y {
                    let (later, pair) = if x > y { (x, (a, b)) } else { (y, (b, a)) };
                    if let Some(step) = acc.nodes[later].step.as_mut() {
                        if !matches!(step.kind, JoinKind::Right | JoinKind::Full) {
                            step.kind = JoinKind::Inner;
                            if !step.on.contains(&pair) {
                                step.on.push(pair);
                            }
                            acc.filters.append(&mut step.extra);
                            return self.record_joins(acc, later);
                        }
                    }
                }
            }
        }
        if !acc.filters.contains(&c) {
            acc.filters.push(c);
        }
    }

    /// What `name` is in one source. `named`: it was written with the source's alias.
    pub fn lookup(&self, name: &str, source: &Source, acc: &Rel, named: bool) -> Option<Expr> {
        if let Some((_, e)) = source.columns.iter().find(|(c, _)| c == name) {
            return Some(e.clone());
        }
        let open: Vec<&Open> = source
            .open
            .iter()
            .filter(|o| (named || !o.known) && !o.except.iter().any(|x| x == name))
            .collect();
        match open.as_slice() {
            [only] => Some(column(only.node, name)),
            many => {
                // several stars: only a table whose columns are known can settle it
                let mut holds = many.iter().filter(|o| {
                    self.known_columns(&acc.nodes[o.node].read)
                        .iter()
                        .any(|c| c == name)
                });
                match (holds.next(), holds.next()) {
                    (Some(only), None) => Some(column(only.node, name)),
                    _ => None,
                }
            }
        }
    }

    /// `e` on base columns. `aliases` are the select-list names a clause may use.
    fn expr(
        &self,
        e: &Expr,
        sources: &[Source],
        aliases: &[(String, Expr)],
        acc: &mut Rel,
    ) -> Expr {
        let mut out = e.clone();
        let mut failed = false;
        let _ = replace_columns::<()>(&mut out, &mut |c| {
            let mut tail: Vec<Ident> = Vec::new();
            let mut at = c.unnested();
            while let Expr::FieldAccess { expr, field } = at {
                tail.insert(0, field.clone());
                at = expr.unnested();
            }
            let mut parts: Vec<Ident> = match at {
                Expr::Identifier(i) => vec![i.clone()],
                Expr::CompoundIdentifier(p) => p.clone(),
                _ => Vec::new(),
            };
            parts.extend(tail);
            Ok(match self.resolve(&parts, sources, aliases, acc) {
                Some(e) => e,
                None => {
                    failed = true;
                    let mut p = vec![Ident::new(UNRESOLVED)];
                    p.extend(parts);
                    Expr::CompoundIdentifier(p)
                }
            })
        });
        transform_bottom_up(&mut out, &mut |x| {
            if let Expr::Nested(inner) = x {
                *x = (**inner).clone();
            }
        });
        if failed {
            acc.blockers
                .insert("has a column whose table is unknown".into());
        }
        if has_subquery(&out) {
            acc.blockers
                .insert("uses a subquery inside an expression".into());
        }
        if node_count(&out) > MAX_EXPR_NODES {
            acc.blockers
                .insert("has an expression too large to follow".into());
            return Expr::CompoundIdentifier(vec![Ident::new(UNRESOLVED), Ident::new("large")]);
        }
        out
    }

    fn resolve(
        &self,
        parts: &[Ident],
        sources: &[Source],
        aliases: &[(String, Expr)],
        acc: &Rel,
    ) -> Option<Expr> {
        let first = parts.first()?.value.to_lowercase();
        let with_path = |e: Expr, path: &[Ident]| -> Expr {
            match e {
                e if path.is_empty() => e,
                Expr::CompoundIdentifier(mut p) => {
                    p.extend(path.iter().map(|i| Ident::new(i.value.to_lowercase())));
                    Expr::CompoundIdentifier(p)
                }
                other => path.iter().fold(other, |e, f| Expr::FieldAccess {
                    expr: Box::new(e),
                    field: f.clone(),
                }),
            }
        };
        if parts.len() > 1 {
            if let Some(source) = sources.iter().find(|s| s.alias == first) {
                let name = parts[1].value.to_lowercase();
                let e = self.lookup(&name, source, acc, true)?;
                return Some(with_path(e, &parts[2..]));
            }
        }
        if let Some((_, e)) = aliases.iter().find(|(n, _)| *n == first) {
            return Some(with_path(e.clone(), &parts[1..]));
        }
        // a listed column wins over a table whose columns are unknown
        let listed: Vec<&Expr> = sources
            .iter()
            .filter_map(|s| s.columns.iter().find(|(c, _)| *c == first))
            .map(|(_, e)| e)
            .collect();
        let hit = match listed.as_slice() {
            [only] => (*only).clone(),
            [] => {
                let mut open = sources
                    .iter()
                    .filter_map(|s| self.lookup(&first, s, acc, false));
                match (open.next(), open.next()) {
                    (Some(only), None) => only,
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some(with_path(hit, &parts[1..]))
    }

    pub fn query(&mut self, q: &Query, env: &Env) -> Rel {
        if q.is_pipe() {
            return self.opaque("pipe syntax");
        }
        let mut local = env.clone();
        if let Some(with) = &q.with {
            for cte in &with.ctes {
                if let Some(source) = pass_through(&cte.query, &local) {
                    self.own.pass_through.push((cte.name.value.clone(), source));
                }
                let rel = if with.recursive {
                    self.opaque("a recursive table")
                } else {
                    self.query(&cte.query, &local)
                };
                local.insert(cte.name.value.to_lowercase(), Rc::new(rel));
            }
        }
        let mut rel = match &q.body {
            SetExpr::Select(s) => self.select(s, &local),
            SetExpr::Query(inner) => self.query(inner, &local),
            SetExpr::SetOperation { .. } => self.set_operation(&q.body, &local),
            SetExpr::From(_) => self.opaque("pipe syntax"),
        };
        rel.limited |= q.limit.is_some();
        rel
    }

    fn set_operation(&mut self, body: &SetExpr, env: &Env) -> Rel {
        let mut names: Vec<String> = Vec::new();
        // per branch that gives values: its columns, by name, and their origins (none at all for
        // a column that is only NULL)
        let mut branches: Vec<Vec<(String, Option<BTreeSet<Origin>>)>> = Vec::new();
        let mut joins: BTreeSet<JoinKey> = BTreeSet::new();
        let mut grains: BTreeSet<Option<BTreeSet<Key>>> = BTreeSet::new();
        let mut tables: BTreeSet<Option<String>> = BTreeSet::new();
        let mut by_name = false;
        let mut incomplete = false;
        // one per branch, while every branch is a star over one source
        let mut stars: Option<Vec<Star>> = Some(Vec::new());
        let mut stack = vec![(body, true)];
        while let Some((at, gives)) = stack.pop() {
            let rel = match at {
                SetExpr::SetOperation {
                    op,
                    mode,
                    corresponding,
                    left,
                    right,
                    ..
                } => {
                    by_name |= mode.is_some() || corresponding.is_some();
                    // the right side of EXCEPT only takes rows away
                    stack.push((right, gives && *op != SetOperator::Except));
                    stack.push((left, gives));
                    continue;
                }
                SetExpr::Select(s) => self.select(s, env),
                SetExpr::Query(q) => self.query(q, env),
                SetExpr::From(_) => continue,
            };
            let lineage = self.lineage_of(&rel);
            joins.extend(lineage.joins);
            if gives {
                grains.insert(lineage.grain.filter(|_| !lineage.rows));
                tables.insert(lineage.grain_table);
                incomplete |= rel.open.iter().any(|o| !o.known);
                match (&mut stars, star_of(&rel)) {
                    (Some(all), Some(of_branch)) => all.extend(of_branch),
                    _ => stars = None,
                }
                let origins = column_origins(&rel);
                let named = rel.columns.iter().zip(origins).map(|((n, e), origins)| {
                    let origins = if is_empty_value(e) {
                        Some(BTreeSet::new())
                    } else {
                        origins
                    };
                    (n.clone(), origins)
                });
                branches.push(named.collect());
            }
            if names.is_empty() {
                names = rel.columns.into_iter().map(|(n, _)| n).collect();
            }
        }
        let width = names.len();
        incomplete |= !by_name && branches.iter().any(|b| b.len() != width);
        let mut columns = BTreeMap::new();
        for (i, name) in names.iter().enumerate().take(MAX_LINEAGE_COLUMNS) {
            let mut all = BTreeSet::new();
            let agreed = branches.iter().all(|branch| {
                let found = if by_name {
                    branch.iter().find(|(n, _)| n == name)
                } else {
                    branch.get(i)
                };
                let origins = found.and_then(|(_, o)| o.as_ref());
                all.extend(origins.into_iter().flatten().cloned());
                origins.is_some()
            });
            if agreed && !incomplete && !all.is_empty() && all.len() <= MAX_ORIGINS {
                columns.insert(name.clone(), all);
            }
        }
        let only = |mut set: BTreeSet<Option<String>>| {
            (set.len() == 1)
                .then(|| set.pop_first())
                .flatten()
                .flatten()
        };
        // a union of rollups keeps their grain; anything else is taken row by row
        let grain = (grains.len() == 1).then(|| grains.pop_first()).flatten();
        let lineage = Lineage {
            joins: bounded(joins),
            columns,
            grain: grain.flatten(),
            grain_table: only(tables),
            rows: true,
            stars: stars.unwrap_or_default(),
        };
        let mut out = self.opaque("a set operation");
        out.nodes[0].lineage = Some(Rc::new(lineage));
        out.columns = names
            .into_iter()
            .map(|n| {
                let e = column(0, &n);
                (n, e)
            })
            .collect();
        out
    }

    fn select(&mut self, s: &Select, env: &Env) -> Rel {
        if s.from.is_empty() {
            return self.opaque("a query without a table");
        }
        let (mut rel, sources) = self.from(&s.from, env);
        let any = |f: fn(&Expr) -> bool| {
            s.projection
                .iter()
                .any(|p| matches!(p, SelectItem::Expr { expr, .. } if f(expr)))
        };
        let aggregated = s.group_by.is_some() || s.having.is_some() || any(has_aggregate);
        let windows = !s.window.is_empty() || s.qualify.is_some() || any(has_window);

        // Over a rollup or a ranking only a projection, a filter and (over a rollup) a window
        // still fit the same `SELECT`.
        if rel.group.is_some() || rel.windowed() || rel.limited {
            let fits = !aggregated
                && !s.distinct
                && !(rel.limited && s.where_clause.is_some())
                && !(windows && (rel.windowed() || rel.limited));
            if !fits && !rel.seal(false) {
                rel.blockers
                    .insert("works on an already grouped, ranked or limited result".into());
                rel.group = None;
                rel.having.clear();
                rel.qualify.clear();
                rel.limited = false;
            }
        }
        let ranked = rel.group.is_none() && rel.windowed();
        for c in split_and_opt(s.where_clause.as_ref().map(Expr::unnested)) {
            let c = self.expr(c, &sources, &[], &mut rel);
            if rel.group.is_some() {
                if rel.windowed() {
                    rel.qualify.push(c);
                } else {
                    rel.having.push(c);
                }
            } else if ranked && rel.blockers.is_empty() {
                rel.qualify.push(c);
            } else {
                self.condition(&mut rel, c);
            }
        }

        let mut columns: Vec<(String, Expr)> = Vec::new();
        let mut open: Vec<Open> = Vec::new();
        for (i, item) in s.projection.iter().enumerate() {
            let (only, options) = match item {
                SelectItem::Expr { expr, .. } => {
                    let traced = self.expr(expr, &sources, &[], &mut rel);
                    let name = item
                        .output_name()
                        .unwrap_or_else(|| format!("f{i}_"))
                        .to_lowercase();
                    self.record_expression(&rel, &name, expr, &traced);
                    columns.push((name, traced));
                    continue;
                }
                SelectItem::Wildcard(options) => (None, options),
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    match qualifier.unnested() {
                        Expr::Identifier(i) => (Some(i.value.to_lowercase()), options),
                        _ => {
                            rel.blockers.insert("expands a struct".into());
                            continue;
                        }
                    }
                }
            };
            self.star(&mut rel, &sources, only, options, &mut columns, &mut open);
        }
        if s.select_as.is_some() {
            rel.blockers.insert("selects structs".into());
        }
        if !s.window.is_empty() {
            rel.blockers.insert("uses named windows".into());
        }

        match &s.group_by {
            Some(GroupBy::Items(items)) => {
                let mut keys = Vec::new();
                for item in items {
                    let GroupByItem::Expr(e) = item else {
                        rel.blockers.insert("uses grouping sets".into());
                        continue;
                    };
                    let e = e.unnested();
                    let key = match e {
                        Expr::Literal(_) => expr_to_sql(e)
                            .parse::<usize>()
                            .ok()
                            .and_then(|n| columns.get(n.wrapping_sub(1)))
                            .map(|(_, e)| e.clone()),
                        Expr::Identifier(i) => columns
                            .iter()
                            .find(|(n, _)| i.value.eq_ignore_ascii_case(n))
                            .filter(|(_, e)| !has_aggregate(e))
                            .map(|(_, e)| e.clone())
                            .or_else(|| Some(self.expr(e, &sources, &[], &mut rel))),
                        _ => Some(self.expr(e, &sources, &[], &mut rel)),
                    };
                    match key {
                        Some(k) => keys.push(k),
                        None => {
                            rel.blockers.insert("groups by an unknown position".into());
                        }
                    }
                }
                rel.group = Some(keys);
            }
            Some(GroupBy::All) => {
                let keys = columns.iter().map(|(_, e)| e);
                rel.group = Some(
                    keys.filter(|e| !has_aggregate(e) && !nodes_of(e).is_empty())
                        .cloned()
                        .collect(),
                );
            }
            None if aggregated => rel.group = Some(Vec::new()),
            None => {}
        }
        for c in split_and_opt(s.having.as_ref().map(Expr::unnested)) {
            let c = self.clause(c, &sources, &columns, &mut rel);
            rel.having.push(c);
        }
        for c in split_and_opt(s.qualify.as_ref().map(Expr::unnested)) {
            let c = self.clause(c, &sources, &columns, &mut rel);
            rel.qualify.push(c);
        }
        let ranked = windows || rel.windowed();
        rel.columns = columns;
        rel.open = open;
        if s.distinct {
            if rel.group.is_some() || ranked || rel.open.iter().any(|o| !o.known) {
                rel.blockers.insert("removes duplicate rows".into());
            } else {
                rel.group = Some(rel.columns.iter().map(|(_, e)| e.clone()).collect());
            }
        }
        // a rewrite leaves constant keys out, so one with no other key would lose its grouping
        let keys = rel.group.as_deref().unwrap_or_default();
        if !keys.is_empty() && keys.iter().all(|k| nodes_of(k).is_empty()) {
            rel.blockers.insert("groups by constants only".into());
        }
        rel
    }

    /// A `HAVING` or `QUALIFY` condition: table columns first, then select-list names.
    fn clause(
        &self,
        c: &Expr,
        sources: &[Source],
        columns: &[(String, Expr)],
        rel: &mut Rel,
    ) -> Expr {
        // an unqualified name of a computed output, outside any aggregate, is that output
        let mut computed = false;
        visit_columns(c, &mut |x| {
            if let Expr::Identifier(i) = x {
                computed |= columns.iter().any(|(n, e)| {
                    i.value.eq_ignore_ascii_case(n) && (has_aggregate(e) || has_window(e))
                });
            }
        });
        if !(computed && !has_aggregate(c)) {
            let mut probe = Rel {
                nodes: rel.nodes.clone(),
                ..Rel::default()
            };
            let first = self.expr(c, sources, &[], &mut probe);
            if probe.blockers.is_empty() {
                return first;
            }
        }
        self.expr(c, sources, columns, rel)
    }

    fn star(
        &self,
        rel: &mut Rel,
        sources: &[Source],
        only: Option<String>,
        options: &WildcardOptions,
        columns: &mut Vec<(String, Expr)>,
        open: &mut Vec<Open>,
    ) {
        let except: Vec<String> = options
            .except
            .iter()
            .map(|i| i.value.to_lowercase())
            .collect();
        let wanted = |s: &&Source| only.as_ref().is_none_or(|o| s.alias == *o);
        for source in sources.iter().filter(wanted) {
            let kept = source.columns.iter().filter(|(n, _)| !except.contains(n));
            columns.extend(kept.cloned());
            for o in &source.open {
                let mut o = o.clone();
                o.except.extend(except.iter().cloned());
                open.push(o);
            }
        }
        for r in &options.replace {
            let e = self.expr(&r.expr, sources, &[], rel);
            let name = r
                .alias
                .as_ref()
                .map(|a| a.value.to_lowercase())
                .unwrap_or_default();
            match columns.iter_mut().find(|(n, _)| *n == name) {
                Some(slot) => slot.1 = e,
                None => {
                    for o in open.iter_mut() {
                        o.except.push(name.clone());
                    }
                    columns.push((name, e));
                }
            }
        }
    }

    /// Note what one select item computes itself.
    fn record_expression(&mut self, rel: &Rel, name: &str, written: &Expr, traced: &Expr) {
        let naming = Naming::of(&rel.nodes);
        if is_column(written.unnested()) {
            return;
        }
        let mut stack = vec![(traced, true)];
        while let Some((e, whole)) = stack.pop() {
            if has_aggregate(e) || has_window(e) {
                if !matches!(e, Expr::Function(f) if f.over.is_some()) {
                    stack.extend(e.children().into_iter().map(|c| (c, false)));
                }
                continue;
            }
            // the row-level expression, and every CASE inside it
            let mut found: Vec<(&Expr, bool)> = vec![(e, whole)];
            kumosql_pipeline::sqlutil::walk(e, &mut |x| {
                if !std::ptr::eq(x, e) && (matches!(x, Expr::Case { .. }) || is_if(x)) {
                    found.push((x, false));
                }
            });
            for (e, whole) in found {
                if is_trivial(e) || unresolved(e) {
                    continue;
                }
                let entry = self.own.expressions.entry(naming.text(e)).or_default();
                entry.branches = case_branches(e);
                let names = if whole {
                    &mut entry.names
                } else {
                    &mut entry.inner_names
                };
                if !names.iter().any(|n| n == name) {
                    names.push(name.to_string());
                }
            }
        }
    }
}

fn is_if(e: &Expr) -> bool {
    matches!(e, Expr::Function(f) if f.upper_name() == "IF")
}

/// Columns, constants, date buckets, and one small call over one column.
pub(super) fn is_trivial(e: &Expr) -> bool {
    if case_branches(e) > 0 {
        return false;
    }
    let mut columns = 0usize;
    visit_columns(e, &mut |_| columns += 1);
    columns == 0 || is_date_bucket(e) || (columns == 1 && node_count(e) <= 4)
}

/// How many `WHEN`s (or `IF`s) an expression holds.
pub(super) fn case_branches(e: &Expr) -> usize {
    let mut n = 0;
    kumosql_pipeline::sqlutil::walk(e, &mut |x| match x {
        Expr::Case { branches, .. } => n += branches.len(),
        x if is_if(x) => n += 1,
        _ => {}
    });
    n
}

pub(super) fn equality(e: &Expr) -> Option<(Expr, Expr)> {
    match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => Some(((**left).clone(), (**right).clone())),
        _ => None,
    }
}

/// The joins one node's step makes, as `(tables, equality)`, one per table it is joined to. A
/// column of a table that stands for a query is read as the source column behind it.
pub(super) fn joins_of(nodes: &[Node], node: usize) -> Vec<JoinKey> {
    keys(joins_through(nodes, node, false, true))
}

/// [`joins_of`], each with the node it joins to.
pub(super) fn joins_to(nodes: &[Node], node: usize) -> Vec<(usize, JoinKey)> {
    joins_through(nodes, node, false, true)
}

fn keys(joins: Vec<(usize, JoinKey)>) -> Vec<JoinKey> {
    joins.into_iter().map(|(_, key)| key).collect()
}

/// [`joins_of`] exactly as written, without looking through lineage.
pub(super) fn written_joins(nodes: &[Node], node: usize) -> Vec<JoinKey> {
    keys(joins_through(nodes, node, false, false))
}

/// Every join of the nodes and of what they were built from.
pub(super) fn joins_behind(nodes: &[Node]) -> BTreeSet<JoinKey> {
    let mut out: BTreeSet<JoinKey> = (0..nodes.len())
        .flat_map(|n| {
            joins_of(nodes, n)
                .into_iter()
                .chain(joins_per_branch(nodes, n))
        })
        .collect();
    for lineage in nodes.iter().filter_map(|n| n.lineage.as_ref()) {
        out.extend(lineage.joins.iter().cloned());
    }
    out
}

/// The join of a union column whose branches read different source columns, once per branch.
/// Evidence only: no branch's join is the one the model writes.
fn joins_per_branch(nodes: &[Node], node: usize) -> Vec<JoinKey> {
    let Some([(a, b)]) = nodes[node].step.as_ref().map(|s| s.on.as_slice()) else {
        return Vec::new();
    };
    // the source columns `e` may be: `(table, table.column)`
    let sources = |e: &Expr| -> Vec<(String, String)> {
        let Some((at, [column])) = column_of(e) else {
            return Vec::new();
        };
        let name = column.value.to_lowercase();
        let lineage = nodes[at].lineage.as_ref();
        match lineage.and_then(|l| l.origins(&name)) {
            Some(origins) => origins
                .iter()
                .filter_map(|o| Some((o.table.clone()?, o.text.clone())))
                .collect(),
            None if nodes[at].table.starts_with('(') => Vec::new(),
            None => vec![(
                nodes[at].table.clone(),
                format!("{}.{name}", nodes[at].table),
            )],
        }
    };
    let (left, right) = (sources(a), sources(b));
    if left.len() < 2 && right.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for l in &left {
        for r in right.iter().filter(|r| r.0 != l.0) {
            let mut tables = [l.0.clone(), r.0.clone()];
            tables.sort();
            let (x, y) = if l.1 <= r.1 { (l, r) } else { (r, l) };
            out.push((tables, format!("{} = {}", x.1, y.1)));
        }
    }
    out
}

/// `(table, text)` of `e` on the source columns behind node `at`, when its rows are rows of its
/// sources and every column `e` reads comes from one column of one table.
fn on_source(e: &Expr, nodes: &[Node], at: usize) -> Option<(String, String)> {
    let node = &nodes[at];
    let lineage = node.lineage.as_ref()?;
    if !lineage.rows || node.derived.is_some() {
        return None;
    }
    let mut tables: BTreeSet<String> = BTreeSet::new();
    let mut unknown = false;
    let text = canonical_text(e, &mut |n, path| {
        let found = lineage.source(path).filter(|_| n == at);
        match found.as_ref().and_then(|o| Some((o, o.table.as_deref()?))) {
            Some((origin, table)) => {
                tables.insert(table.to_string());
                origin.text.clone()
            }
            None => {
                unknown = true;
                String::new()
            }
        }
    });
    let table = tables.pop_first()?;
    (!unknown && tables.is_empty()).then_some((table, text))
}

/// [`joins_of`]; `through` keeps only joins to a rollup, written on the table rolled up, and
/// `sources` reads a column through its table's lineage.
fn joins_through(
    nodes: &[Node],
    node: usize,
    through: bool,
    sources: bool,
) -> Vec<(usize, JoinKey)> {
    let Some(step) = &nodes[node].step else {
        return Vec::new();
    };
    let side = |e: &Expr, at: usize| -> (String, String, bool) {
        if let (true, Some(d), Some((_, [c]))) = (through, &nodes[at].derived, column_of(e)) {
            if let Some((table, text)) = d.origins.get(&c.value) {
                return (table.clone(), text.clone(), true);
            }
        }
        (nodes[at].table.clone(), plain_text(e, nodes), false)
    };
    let mut by_other: BTreeMap<usize, ([String; 2], BTreeSet<String>)> = BTreeMap::new();
    for (a, b) in &step.on {
        let Some(other) = nodes_of(b).into_iter().next() else {
            continue;
        };
        let (mut left, mut right) = (side(a, node), side(b, other));
        if through && !(left.2 || right.2) {
            continue;
        }
        if sources {
            let found = (on_source(a, nodes, node), on_source(b, nodes, other));
            let table = |f: &Option<(String, String)>, s: &(String, String, bool)| {
                f.as_ref().map_or_else(|| s.0.clone(), |f| f.0.clone())
            };
            // a table joined back to what it was built from stays as written
            if table(&found.0, &left) != table(&found.1, &right) {
                if let Some((t, text)) = found.0 {
                    left = (t, text, left.2);
                }
                if let Some((t, text)) = found.1 {
                    right = (t, text, right.2);
                }
            }
        }
        let text = if left.1 <= right.1 {
            format!("{} = {}", left.1, right.1)
        } else {
            format!("{} = {}", right.1, left.1)
        };
        let mut tables = [left.0, right.0];
        tables.sort();
        let entry = by_other
            .entry(other)
            .or_insert_with(|| (tables, BTreeSet::new()));
        entry.1.insert(text);
    }
    by_other
        .into_iter()
        .filter(|(_, (tables, _))| !tables.iter().any(|t| t.starts_with('(')))
        .map(|(other, (tables, parts))| {
            let text = parts.into_iter().collect::<Vec<_>>().join(" AND ");
            (other, (tables, text))
        })
        .collect()
}

fn bounded(mut joins: BTreeSet<JoinKey>) -> BTreeSet<JoinKey> {
    while joins.len() > MAX_LINEAGE_JOINS {
        joins.pop_last();
    }
    joins
}

/// What the `*`s of `rel` read, when exactly one of its sources has unknown columns: that table,
/// or the sources behind it.
fn star_of(rel: &Rel) -> Option<Vec<Star>> {
    let mut unknown = rel.open.iter().filter(|o| !o.known);
    let (only, None) = (unknown.next()?, unknown.next()) else {
        return None;
    };
    let node = rel.nodes.get(only.node)?;
    let behind = match &node.lineage {
        Some(lineage) => lineage.stars.clone(),
        None if node.table.starts_with('(') || node.derived.is_some() => Vec::new(),
        None => vec![Star {
            table: node.table.clone(),
            except: BTreeSet::new(),
        }],
    };
    let except = |mut star: Star| {
        star.except.extend(only.except.iter().cloned());
        star
    };
    (!behind.is_empty()).then(|| behind.into_iter().map(except).collect())
}

/// The source table of a node: its own, or what its lineage keeps rows of.
pub(super) fn source_table(node: &Node) -> Option<String> {
    if node.table.starts_with('(') || node.table.contains('#') {
        return node.lineage.as_ref()?.grain_table.clone();
    }
    Some(node.table.clone())
}

/// The `(table, column)` a traced column is: the source column behind it when there is one.
fn source_column(nodes: &[Node], node: usize, path: &[Ident]) -> (String, String) {
    let found = nodes.get(node).and_then(|n| {
        let origin = n.lineage.as_ref()?.source(path)?;
        let table = origin.table.clone()?;
        let column = origin.text.strip_prefix(&format!("{table}."))?.to_string();
        Some((table, column))
    });
    found.unwrap_or_else(|| {
        let table = nodes.get(node).map(|n| n.table.clone()).unwrap_or_default();
        (table, path_text(path))
    })
}

/// Whether every column of `e` is a table's, or comes from one definition behind a pseudo table.
pub(super) fn traceable(e: &Expr, nodes: &[Node]) -> bool {
    let mut ok = true;
    visit_columns(e, &mut |c| {
        let Some((node, path)) = column_of(c) else {
            ok = false;
            return;
        };
        ok &= nodes.get(node).is_some_and(|n| {
            let origins = n.lineage.as_ref().zip(match path {
                [only] => Some(only.value.to_lowercase()),
                _ => None,
            });
            let one = origins.and_then(|(l, column)| l.origins(&column));
            !n.table.starts_with('(') || one.is_some_and(|o| o.len() == 1)
        });
    });
    ok
}

/// `e` on source tables: a column of a table that stands for a query is written as what it comes
/// from, when every branch agrees.
pub(super) fn origin_text(e: &Expr, nodes: &[Node]) -> String {
    let bare = column_of(e.unnested()).is_some();
    canonical_text(e, &mut |node, path| {
        let origins = nodes
            .get(node)
            .and_then(|n| n.lineage.as_ref())
            .and_then(|l| match path {
                [only] => l.origins(&only.value),
                _ => None,
            });
        match origins {
            Some(o) if o.len() == 1 => {
                let origin = o.first().expect("one origin");
                if bare || origin.table.is_some() {
                    origin.text.clone()
                } else {
                    format!("({})", origin.text)
                }
            }
            _ => {
                let (table, column) = source_column(nodes, node, path);
                format!("{table}.{column}")
            }
        }
    })
}

/// Per output column, where it comes from; `None` when that cannot be told.
pub(super) fn column_origins(rel: &Rel) -> Vec<Option<BTreeSet<Origin>>> {
    rel.columns
        .iter()
        .map(|(_, e)| {
            // picking one value of a group gives the column itself
            let e = match e.unnested() {
                Expr::Function(f)
                    if rel.group.is_some()
                        && matches!(
                            base_function_name(f).as_str(),
                            "ANY_VALUE" | "MAX" | "MIN"
                        )
                        && is_aggregate_call(f) =>
                {
                    let picked = below_aggregate(e);
                    if column_of(picked).is_some() {
                        picked
                    } else {
                        e
                    }
                }
                _ => e,
            };
            if unresolved(e) || has_aggregate(e) || has_window(e) || nodes_of(e).is_empty() {
                return None;
            }
            if let Some((node, path)) = column_of(e) {
                let lineage = rel.nodes.get(node).and_then(|n| n.lineage.as_ref());
                if let (Some(lineage), [only]) = (lineage, path) {
                    if let Some(origins) = lineage.origins(&only.value) {
                        return Some(origins.into_owned());
                    }
                }
                let (table, column) = source_column(&rel.nodes, node, path);
                if table.starts_with('(') {
                    return None;
                }
                return Some(BTreeSet::from([Origin {
                    text: format!("{table}.{column}"),
                    table: Some(table),
                }]));
            }
            let text = origin_text(e, &rel.nodes);
            (traceable(e, &rel.nodes) && text.len() <= MAX_ORIGIN_TEXT)
                .then(|| BTreeSet::from([Origin { text, table: None }]))
        })
        .collect()
}

/// The `PARTITION BY` of a `QUALIFY` that keeps one row per key: every condition is
/// `ROW_NUMBER() OVER (...) = 1`.
pub(super) fn dedup_keys(qualify: &[Expr]) -> Option<&[Expr]> {
    let mut keys = None;
    for condition in qualify {
        let Expr::BinaryOp { left, op, right } = condition.unnested() else {
            return None;
        };
        let first = matches!(op, BinaryOperator::Eq | BinaryOperator::LtEq)
            && expr_to_sql(right.unnested()) == "1";
        let Expr::Function(f) = left.unnested() else {
            return None;
        };
        let Some(WindowType::Spec(window)) = &f.over else {
            return None;
        };
        if !first || f.upper_name() != "ROW_NUMBER" {
            return None;
        }
        keys.get_or_insert(window.partition_by.as_slice());
    }
    keys
}

/// Grain expressions on source tables, constants left out.
pub(super) fn keys_of(exprs: &[Expr], nodes: &[Node]) -> BTreeSet<Key> {
    exprs
        .iter()
        .filter(|e| !nodes_of(e).is_empty())
        .map(|e| {
            let mut columns = Vec::new();
            visit_columns(e, &mut |c| {
                columns.extend(column_of(c).map(|(n, path)| source_column(nodes, n, path)));
            });
            Key {
                text: origin_text(e, nodes),
                columns,
            }
        })
        .collect()
}

/// What identifies a row of a relation: its group keys, the key it keeps one row of, or what the
/// table it keeps the rows of is grouped by. `None`: a row per row of its tables.
pub(super) fn grain_of(rel: &Rel, facts: &super::plan::Facts<'_>) -> Option<BTreeSet<Key>> {
    if let Some(keys) = &rel.group {
        return Some(keys_of(keys, &rel.nodes));
    }
    if let Some(keys) = dedup_keys(&rel.qualify) {
        return Some(keys_of(keys, &rel.nodes));
    }
    let node = rel.nodes.get(super::plan::grain_node(&rel.nodes, facts))?;
    if let Some(keys) = dedup_keys(&node.qualify) {
        return Some(keys_of(keys, &rel.nodes));
    }
    node.lineage.as_ref()?.grain.clone()
}

/// The table a CTE only lists columns of.
fn pass_through(q: &Query, env: &Env) -> Option<String> {
    if q.with.is_some() || q.limit.is_some() || q.is_pipe() {
        return None;
    }
    let SetExpr::Select(s) = &q.body else {
        return None;
    };
    let [TableWithJoins { relation, joins }] = s.from.as_slice() else {
        return None;
    };
    let TableFactor::Table {
        name,
        system_time: None,
        sample: None,
        ..
    } = relation
    else {
        return None;
    };
    let plain = joins.is_empty()
        && !s.distinct
        && s.select_as.is_none()
        && s.where_clause.is_none()
        && s.group_by.is_none()
        && s.having.is_none()
        && s.qualify.is_none()
        && s.projection.iter().all(|p| match p {
            SelectItem::Expr { expr, .. } => is_column(expr.unnested()),
            SelectItem::Wildcard(o) => o.replace.is_empty(),
            SelectItem::QualifiedWildcard { .. } => false,
        });
    let parts = name.parts();
    let cte = parts.len() == 1 && env.contains_key(&parts[0].to_lowercase());
    (plain && !cte).then(|| parts.join("."))
}
