//! A sound canonicalizer for BigQuery queries.
//!
//! [`canonicalize_query`] rewrites a query into a canonical form with steps that each preserve
//! the result bag under BigQuery's semantics (three-valued logic included). Two queries with
//! equal canonical forms return the same rows. A step that rests on a declared fact or a modeling
//! assumption records it in [`Canonical::assumptions`].
//!
//! The pipeline:
//!
//! 1. refuse what is not modeled (pipe syntax, recursive `WITH`, table functions,
//!    named windows, lambdas): an unsupported query is never canonicalized;
//! 2. inline every non-recursive CTE (bottom-up, scope-correct) and drop unused ones;
//! 3. resolve names: every table, CTE and subquery alias is renamed to a fresh unique name,
//!    column references are qualified with the source they read when that is certain, select
//!    aliases in `GROUP BY`/`HAVING`/`QUALIFY`/`ORDER BY` and ordinals are replaced by the
//!    expression they name, `USING (k)` becomes `ON l.k = r.k`, and every output column gets an
//!    explicit lower-case alias;
//! 4. normalize expressions: `IF` to `CASE`, `IFNULL` to `COALESCE`, simple `CASE` to searched,
//!    `BETWEEN` to a range, `IN` lists sorted and deduplicated (`IN (x)` to `=`), `NOT` pushed
//!    through `AND`/`OR`/comparisons (De Morgan, double negation), `AND`/`OR` flattened, sorted
//!    and deduplicated with `TRUE`/`FALSE` absorbed, comparisons oriented, literals folded
//!    (checked integer arithmetic only), `COUNT(1)` to `COUNT(*)`, `COALESCE(x, x)` to `x`,
//!    function names upper-cased;
//! 5. normalize relations: `LEFT JOIN` to `INNER JOIN` when the `WHERE` rejects the NULL row or a
//!    declared foreign key guarantees a match, join elimination on declared keys, self joins on a
//!    declared unique key read once (`aggregate_rules`), inner joins flattened into one `FROM` list with their `ON` predicates in `WHERE`, derived tables merged
//!    into the query reading them when safe, identity wrappers removed, `GROUP BY` without
//!    aggregates to `DISTINCT`, redundant `DISTINCT` removed (also a `DISTINCT` nested under a
//!    select that removes duplicates anyway), an aggregate over a grouped derived table rolled up
//!    into one aggregate when every aggregate is additive, `QUALIFY ROW_NUMBER() = 1` over a
//!    partition covering a declared non-null unique key dropped, set operations flattened, sorted and
//!    deduplicated where the algebra allows, `SUM` of branch `COUNT`s over a `UNION ALL` read as
//!    the aggregate over the union of the rows and unused `UNION ALL` columns dropped
//!    (`union_rules`), a join with a derived table that only tests for a match read as `EXISTS`
//!    or `NOT EXISTS` (`join_rules`), `ORDER BY` without `LIMIT` dropped where it cannot
//!    change the bag;
//! 6. rename aliases to `__t0`, `__t1`, ... in canonical order and normalize again.

mod aggregate_rules;
mod by_name;
mod dedupe;
mod group_by_all;
mod group_keys;
mod join_rules;
mod reshape;
mod union_rules;
mod unnest;

use join_rules::JoinNeed;

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use indexmap::IndexMap;
use kumosql_sql::ast::*;
use kumosql_sql::printer::{expr_to_sql, query_to_sql_compact, table_factor_to_sql};
use regex::Regex;

use crate::schema::{KeyComparison, ProverSchema};
use crate::util::{
    and_all, bool_lit, cannot_fail, column_parts, contains_aggregate, contains_window, is_constant,
    is_false_lit, is_non_null_literal, is_null_lit, is_true_lit, split_conjuncts, visit_shallow,
};

/// Disclosure that a step relies on a total order of FLOAT64 values. The canonicalizer itself
/// turns `NOT (a < b)` into `a >= b` only when neither operand can be NaN.
pub const NAN_ASSUMPTION: &str = "FLOAT64 values are never NaN";
/// Matching reductions can still round differently on separate executions.
pub const FLOAT_AGGREGATION_ASSUMPTION: &str = "matching FLOAT64 SUM/AVG over the same multiset per group use the same floating-point aggregation order and rounding on both sides (BigQuery does not guarantee this across executions)";
/// Assumption every proof carries: evaluation order and runtime errors are not modeled.
pub const ERRORS_ASSUMPTION: &str =
    "runtime errors (division by zero, overflow, failed casts) are not modeled";
/// Assumption recorded when a `USING` join becomes an `ON` join.
pub const USING_ASSUMPTION: &str = "columns joined with USING have the same type on both sides";
/// Assumption recorded when `x.c` is read as column `c` of the table aliased `x` in an
/// enclosing query although a nearer table's columns are not known.
pub const QUALIFIED_ASSUMPTION: &str =
    "a qualified name x.c reads the table aliased x, not a struct column x of a nearer table";
/// Assumption recorded when the query calls a user-defined routine.
pub const ROUTINE_ASSUMPTION: &str = "user-defined functions are deterministic";

/// Why a query was not canonicalized.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CanonError {
    #[error("unsupported: {0}")]
    Unsupported(String),
}

pub type CResult<T> = Result<T, CanonError>;

fn unsupported<T>(message: impl Into<String>) -> CResult<T> {
    Err(CanonError::Unsupported(message.into()))
}

/// How to canonicalize.
#[derive(Debug, Clone, Copy)]
pub struct CanonOptions<'a> {
    /// Declared facts the canonicalizer may use (each use is recorded as an assumption).
    pub schema: Option<&'a ProverSchema>,
    /// Compare result bags: a root `ORDER BY` without `LIMIT` is dropped.
    pub ignore_row_order: bool,
    /// Keep the root query's output column names.
    pub compare_names: bool,
    /// Also read columns a `WHERE` equality fixes as constants in plain selects. Off by default: it
    /// makes forms that a predicate proof relates (`c = s + 5` against `c = 8`) differ.
    pub propagate_constants: bool,
    /// Read `+`, `-` and `*` as exact arithmetic: a tree of them becomes a sum of products in a
    /// fixed order (see [`crate::exact`]). Off by default: FLOAT64 sums round and INT64 sums
    /// overflow, so reordering them changes results.
    pub exact_arithmetic: bool,
}

impl Default for CanonOptions<'_> {
    fn default() -> Self {
        CanonOptions {
            schema: None,
            ignore_row_order: true,
            compare_names: true,
            propagate_constants: false,
            exact_arithmetic: false,
        }
    }
}

/// What a canonical alias stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasInfo {
    /// The table key (the schema's key when the schema has the table), for a base table.
    pub table: Option<String>,
    /// The alias is a derived table (a subquery in `FROM`).
    pub derived: bool,
}

/// A canonical query and how it was reached.
#[derive(Debug, Clone)]
pub struct Canonical {
    pub query: Query,
    /// The canonical query, including the original blocks for SQLX. Templates containing
    /// dynamic SQL are returned unchanged because renaming aliases can break injected SQL.
    pub text: String,
    /// The rewrite steps that fired.
    pub steps: Vec<String>,
    /// Facts and modeling assumptions the steps rely on.
    pub assumptions: Vec<String>,
    /// Canonical alias (`__t0`) -> what it reads.
    pub aliases: IndexMap<String, AliasInfo>,
    /// Column names the resolver could not attribute to a source (compared as written).
    pub unresolved: Vec<String>,
}

/// Canonicalize a query.
pub fn canonicalize_query(query: &Query, opts: &CanonOptions) -> CResult<Canonical> {
    let mut q = query.clone();
    precheck(&q)?;
    let mut c = Canon::new(*opts);
    if opts.ignore_row_order
        && q.limit.is_none()
        && !q.order_by.is_empty()
        && q.order_by.iter().all(|o| cannot_fail(&o.expr))
        && !order_aggregates(&q)
    {
        q.order_by.clear();
        c.step("root ORDER BY without LIMIT dropped (bag comparison)");
    }
    let mut inlined = false;
    inline_ctes(&mut q, &mut inlined)?;
    if inlined {
        c.step("CTEs inlined");
    }
    c.resolve_query(&mut q)?;
    c.check_unresolved()?;
    q = c.norm_query(q, Pos::Root)?;
    if !opts.compare_names {
        strip_root_names(&mut q);
    }
    // final names in canonical order, then normalize once more so orderings use them
    let order = collect_alias_order(&q);
    let mut map = HashMap::new();
    for (i, alias) in order.iter().enumerate() {
        map.insert(alias.clone(), format!("__t{i}"));
    }
    rename_aliases(&mut q, &map);
    let mut aliases = IndexMap::new();
    for alias in &order {
        if let Some(info) = c.aliases.get(alias) {
            aliases.insert(map[alias].clone(), info.clone());
        }
    }
    c.aliases = aliases
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    q = c.norm_query(q, Pos::Root)?;
    let text = query_to_sql_compact(&q);
    Ok(Canonical {
        query: q,
        text,
        steps: c.steps,
        assumptions: c.assumptions,
        aliases,
        unresolved: c.unresolved,
    })
}

/// Parse and canonicalize one query.
pub fn canonicalize_sql(sql: &str, opts: &CanonOptions) -> CResult<Canonical> {
    let input = crate::sqlx::Input::new(sql).map_err(CanonError::Unsupported)?;
    let query = kumosql_sql::parse_query(&input.sql)
        .map_err(|e| CanonError::Unsupported(format!("parse error: {e}")))?;
    if input.dynamic {
        // Reordering predicates or renaming aliases can break SQL injected at compile time.
        return Ok(Canonical {
            query,
            text: sql.to_owned(),
            steps: vec![],
            assumptions: vec![crate::sqlx::DYNAMIC.into()],
            aliases: IndexMap::new(),
            unresolved: vec![],
        });
    }
    let bound = opts.schema.and_then(|s| input.schema(s));
    let mut result = canonicalize_query(
        &query,
        &CanonOptions {
            schema: bound.as_ref().or(opts.schema),
            ..*opts
        },
    )?;
    result.text = input.document(result.text);
    input.restore_assumptions(&mut result.assumptions);
    Ok(result)
}

/// Normalize one stand-alone expression (no name resolution): what the predicate prover and
/// the difference surface use to compare predicates.
pub fn canonicalize_expr(expr: &Expr) -> CResult<Expr> {
    let mut c = Canon::new(CanonOptions::default());
    c.norm_expr(expr.clone())
}

fn strip_root_names(q: &mut Query) {
    fn first(body: &mut SetExpr) {
        match body {
            SetExpr::Select(s) => {
                for item in &mut s.projection {
                    if let SelectItem::Expr { alias, .. } = item {
                        *alias = None;
                    }
                }
            }
            SetExpr::Query(q) => first(&mut q.body),
            SetExpr::SetOperation { left, .. } => first(left),
            SetExpr::From(_) => {}
        }
    }
    first(&mut q.body);
}

// ------------------------------------------------------------------------- checks

fn reserved_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)__[at]\d|__p\d").expect("valid regex"))
}

#[inline]
fn has_reserved_marker(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() < 4 {
        return false;
    }
    let mut i = 0;
    while i + 3 < b.len() {
        if b[i] == b'_'
            && b[i + 1] == b'_'
            && matches!(b[i + 2].to_ascii_lowercase(), b'a' | b't' | b'p')
            && b[i + 3].is_ascii_digit()
        {
            return true;
        }
        i += 1;
    }
    false
}

struct Precheck {
    problems: Vec<String>,
    /// How many positional `?` the query holds, subqueries included.
    positional: usize,
    has_reserved: bool,
    has_unscanned: bool,
}

impl Precheck {
    #[inline]
    fn check_str(&mut self, s: &str) {
        if !self.has_reserved && has_reserved_marker(s) {
            self.has_reserved = true;
        }
    }

    #[inline]
    fn check_ident(&mut self, ident: &Ident) {
        self.check_str(&ident.value);
    }

    #[inline]
    fn check_name(&mut self, name: &ObjectName) {
        for part in &name.0 {
            self.check_ident(part);
        }
    }

    fn check_data_type(&mut self, dt: &DataType) {
        match dt {
            DataType::Other(n) => self.check_str(n),
            DataType::Array(inner) => self.check_data_type(inner),
            DataType::Struct(fields) => {
                for f in fields {
                    if let Some(n) = &f.name {
                        self.check_ident(n);
                    }
                    if !f.options.is_empty() {
                        self.has_unscanned = true;
                    }
                    self.check_data_type(&f.data_type);
                }
            }
            DataType::Range(inner) => self.check_data_type(inner),
            _ => {}
        }
    }
}

impl Visitor for Precheck {
    fn visit_query(&mut self, q: &Query) {
        if q.is_pipe() {
            self.problems.push("pipe syntax".into());
        }
        if let Some(with) = &q.with {
            if with.recursive {
                self.problems.push("recursive WITH".into());
            }
            for cte in &with.ctes {
                self.check_ident(&cte.name);
            }
        }
    }

    fn visit_select(&mut self, s: &Select) {
        if !s.window.is_empty() {
            self.problems.push("named windows".into());
        }
        if s.select_as.is_some() {
            self.has_unscanned = true;
        }
        for item in &s.projection {
            match item {
                SelectItem::Expr { alias: Some(a), .. } => self.check_ident(a),
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                    for e in &o.except {
                        self.check_ident(e);
                    }
                    for r in &o.replace {
                        if let Some(a) = &r.alias {
                            self.check_ident(a);
                        }
                    }
                }
                _ => {}
            }
        }
        for t in &s.from {
            for j in &t.joins {
                if let JoinConstraint::Using(cols) = &j.constraint {
                    for c in cols {
                        self.check_ident(c);
                    }
                }
            }
        }
    }

    fn visit_expr(&mut self, e: &Expr) {
        match e {
            Expr::Identifier(i) => self.check_ident(i),
            Expr::CompoundIdentifier(parts) => {
                for p in parts {
                    self.check_ident(p);
                }
            }
            Expr::FieldAccess { field, .. } => self.check_ident(field),
            Expr::NamedArg { name, .. } => self.check_ident(name),
            Expr::Cast { data_type, .. } => self.check_data_type(data_type),
            Expr::Struct { fields, typed } => {
                for f in fields {
                    if let Some(a) = &f.alias {
                        self.check_ident(a);
                    }
                }
                if let Some(typed_fields) = typed {
                    for f in typed_fields {
                        if let Some(n) = &f.name {
                            self.check_ident(n);
                        }
                        if !f.options.is_empty() {
                            self.has_unscanned = true;
                        }
                        self.check_data_type(&f.data_type);
                    }
                }
            }
            Expr::Array {
                element_type: Some(dt),
                ..
            } => {
                self.check_data_type(dt);
            }
            Expr::Literal(l) => match l {
                Literal::String(s) => self.check_str(&s.value),
                Literal::Bytes(_) => self.has_unscanned = true,
                Literal::Date(s)
                | Literal::Time(s)
                | Literal::Datetime(s)
                | Literal::Timestamp(s)
                | Literal::Json(s) => self.check_str(s),
                Literal::Range { element, value } => {
                    self.check_data_type(element);
                    self.check_str(value);
                }
                Literal::Interval(iv) => {
                    self.check_str(&iv.leading);
                    if let Some(t) = &iv.trailing {
                        self.check_str(t);
                    }
                }
                _ => {}
            },
            Expr::Lambda { .. } => self.problems.push("lambda expressions".into()),
            Expr::ScalarWith { .. } => self.problems.push("WITH expressions".into()),
            Expr::Parameter(Parameter::Positional) => self.positional += 1,
            Expr::Parameter(Parameter::Named(s)) => self.check_str(s),
            Expr::Function(f) => {
                self.check_name(&f.name);
                if f.args
                    .iter()
                    .any(|a| matches!(a, FunctionArg::Table(_) | FunctionArg::Model(_)))
                {
                    self.problems.push("TABLE/MODEL function arguments".into());
                }
                if matches!(f.over, Some(WindowType::Named(_)))
                    || matches!(&f.over, Some(WindowType::Spec(s)) if s.base.is_some())
                {
                    self.problems.push("named windows".into());
                }
            }
            _ => {}
        }
    }

    fn visit_table_factor(&mut self, factor: &TableFactor) {
        match factor {
            TableFactor::Table { name, alias, .. } => {
                self.check_name(name);
                if let Some(a) = alias {
                    self.check_ident(a);
                }
            }
            TableFactor::Derived { alias, .. } => {
                if let Some(a) = alias {
                    self.check_ident(a);
                }
            }
            TableFactor::Unnest {
                alias, with_offset, ..
            } => {
                if let Some(a) = alias {
                    self.check_ident(a);
                }
                if let Some(Some(o)) = with_offset {
                    self.check_ident(o);
                }
            }
            TableFactor::TableFunction { .. } => {
                self.problems.push("table functions".into());
            }
            TableFactor::NestedJoin { alias, .. } => {
                if let Some(a) = alias {
                    self.check_ident(a);
                }
            }
            TableFactor::Pivot { .. }
            | TableFactor::Unpivot { .. }
            | TableFactor::MatchRecognize { .. }
            | TableFactor::Align { .. } => {
                self.has_unscanned = true;
            }
        }
    }
}

fn precheck(q: &Query) -> CResult<()> {
    let mut check = Precheck {
        problems: Vec::new(),
        positional: 0,
        has_reserved: false,
        has_unscanned: false,
    };
    walk_query(q, &mut check);
    if let Some(p) = check.problems.first() {
        return unsupported(p.clone());
    }
    // A `?` carries no index and every `?` compares equal, so sorting, merging or dropping
    // conjuncts and `IN` items would change which supplied value each `?` receives. One `?`
    // has a single binding. A named parameter is its own binding identity and stays supported.
    if check.positional > 1 {
        return unsupported(
            "more than one positional ? parameter (canonical forms reorder and merge them, \
             so the supplied values would bind differently); use named @parameters",
        );
    }
    let reserved = check.has_reserved
        || (check.has_unscanned && reserved_re().is_match(&query_to_sql_compact(q)));
    if reserved {
        return unsupported(
            "the query uses a name reserved for canonical aliases (__a0, __t0, __p0)",
        );
    }
    Ok(())
}

// ------------------------------------------------------------------ query traversal

/// Call `f` on every query nested directly in `q` (CTE bodies, derived tables, expression
/// subqueries), not on `q` itself and not deeper.
pub(crate) fn child_queries_mut(
    q: &mut Query,
    f: &mut dyn FnMut(&mut Query) -> CResult<()>,
) -> CResult<()> {
    if let Some(with) = &mut q.with {
        for cte in &mut with.ctes {
            f(&mut cte.query)?;
        }
    }
    set_expr_children_mut(&mut q.body, f)?;
    for o in &mut q.order_by {
        expr_queries_mut(&mut o.expr, f)?;
    }
    Ok(())
}

fn set_expr_children_mut(
    body: &mut SetExpr,
    f: &mut dyn FnMut(&mut Query) -> CResult<()>,
) -> CResult<()> {
    match body {
        SetExpr::Select(s) => select_children_mut(s, f),
        SetExpr::Query(q) => f(q),
        SetExpr::SetOperation { left, right, .. } => {
            set_expr_children_mut(left, f)?;
            set_expr_children_mut(right, f)
        }
        SetExpr::From(from) => {
            for t in from {
                twj_children_mut(t, f)?;
            }
            Ok(())
        }
    }
}

fn select_children_mut(
    s: &mut Select,
    f: &mut dyn FnMut(&mut Query) -> CResult<()>,
) -> CResult<()> {
    for item in &mut s.projection {
        match item {
            SelectItem::Expr { expr, .. } => expr_queries_mut(expr, f)?,
            SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                for r in &mut o.replace {
                    expr_queries_mut(&mut r.expr, f)?;
                }
            }
        }
    }
    for t in &mut s.from {
        twj_children_mut(t, f)?;
    }
    for e in s
        .where_clause
        .iter_mut()
        .chain(s.having.iter_mut())
        .chain(s.qualify.iter_mut())
    {
        expr_queries_mut(e, f)?;
    }
    if let Some(GroupBy::Items(items)) = &mut s.group_by {
        for item in items {
            group_item_queries_mut(item, f)?;
        }
    }
    Ok(())
}

fn group_item_queries_mut(
    item: &mut GroupByItem,
    f: &mut dyn FnMut(&mut Query) -> CResult<()>,
) -> CResult<()> {
    match item {
        GroupByItem::Expr(e) => expr_queries_mut(e, f),
        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
            for e in es {
                expr_queries_mut(e, f)?;
            }
            Ok(())
        }
        GroupByItem::GroupingSets(items) => {
            for i in items {
                group_item_queries_mut(i, f)?;
            }
            Ok(())
        }
        GroupByItem::Empty => Ok(()),
    }
}

fn twj_children_mut(
    t: &mut TableWithJoins,
    f: &mut dyn FnMut(&mut Query) -> CResult<()>,
) -> CResult<()> {
    factor_children_mut(&mut t.relation, f)?;
    for j in &mut t.joins {
        factor_children_mut(&mut j.relation, f)?;
        if let JoinConstraint::On(e) = &mut j.constraint {
            expr_queries_mut(e, f)?;
        }
    }
    Ok(())
}

fn factor_children_mut(
    factor: &mut TableFactor,
    f: &mut dyn FnMut(&mut Query) -> CResult<()>,
) -> CResult<()> {
    match factor {
        TableFactor::Derived { subquery, .. } => f(subquery),
        TableFactor::NestedJoin { table, .. } => twj_children_mut(table, f),
        TableFactor::Table {
            system_time: Some(e),
            ..
        } => expr_queries_mut(e, f),
        TableFactor::Unnest { array, .. } => expr_queries_mut(array, f),
        TableFactor::Pivot { table, .. } | TableFactor::Unpivot { table, .. } => {
            factor_children_mut(table, f)
        }
        _ => Ok(()),
    }
}

/// Call `f` on each query nested in an expression (not descending into it).
pub(crate) fn expr_queries_mut(
    e: &mut Expr,
    f: &mut dyn FnMut(&mut Query) -> CResult<()>,
) -> CResult<()> {
    let mut result = Ok(());
    walk_expr_mut(e, false, &mut |x| {
        if result.is_err() {
            return;
        }
        match x {
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => result = f(q),
            Expr::InSubquery { subquery, .. } => result = f(subquery),
            Expr::LikeQuantified {
                patterns: LikePatterns::Subquery(q),
                ..
            } => result = f(q),
            _ => {}
        }
    });
    result
}

// ---------------------------------------------------------------------- CTE inlining

/// Inline every non-recursive CTE, bottom-up. `changed` is set when a `WITH` was removed.
pub(crate) fn inline_ctes(q: &mut Query, changed: &mut bool) -> CResult<()> {
    child_queries_mut(q, &mut |child| inline_ctes(child, changed))?;
    let Some(with) = q.with.take() else {
        return Ok(());
    };
    if with.recursive {
        return unsupported("recursive WITH");
    }
    *changed = true;
    let mut defs: Vec<(String, Query)> = Vec::new();
    for cte in with.ctes {
        let name = cte.name.value.to_lowercase();
        if defs.iter().any(|(n, _)| *n == name) {
            return unsupported("a CTE name repeats");
        }
        let mut body = *cte.query;
        substitute_ctes(&mut body, &defs)?;
        defs.push((name, body));
    }
    substitute_ctes(q, &defs)
}

fn substitute_ctes(q: &mut Query, defs: &[(String, Query)]) -> CResult<()> {
    if defs.is_empty() {
        return Ok(());
    }
    let mut problem: Option<String> = None;
    q.visit_tables_mut(&mut |factor, _| {
        let TableFactor::Table {
            name,
            alias,
            system_time,
            sample,
        } = factor
        else {
            return;
        };
        if name.0.len() != 1 || (name.0[0].quoted && name.0[0].value.contains('.')) {
            return;
        }
        let key = name.0[0].value.to_lowercase();
        let Some((_, def)) = defs.iter().find(|(n, _)| *n == key) else {
            return;
        };
        if system_time.is_some() {
            problem = Some("FOR SYSTEM_TIME AS OF on a CTE".into());
            return;
        }
        let alias = alias
            .clone()
            .unwrap_or_else(|| Ident::new(name.0[0].value.clone()));
        *factor = TableFactor::Derived {
            subquery: Box::new(def.clone()),
            alias: Some(alias),
            sample: sample.clone(),
        };
    });
    match problem {
        Some(p) => unsupported(p),
        None => Ok(()),
    }
}

// ----------------------------------------------------------------- the canonicalizer

#[derive(Debug, Clone, Default)]
struct Scope {
    sources: Vec<Source>,
    /// `USING` columns: name -> the expression the merged column reads (`t1.k`, or
    /// `COALESCE(t1.k, t2.k)` after a `FULL JOIN`).
    using: Vec<(String, Expr)>,
    has_using: bool,
}

#[derive(Debug, Clone)]
struct Source {
    /// The name the query can qualify columns with (lower-case).
    orig: Option<String>,
    alias: String,
    columns: Option<Vec<String>>,
    /// UNNEST element and offset aliases are values in their own right.
    value: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lookup {
    Found,
    Maybe,
    NotFound,
}

/// Where a query sits; decides whether its `ORDER BY` matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pos {
    Root,
    Derived,
    Branch,
    Scalar,
    Exists,
    InSubquery,
    Array,
}

struct Canon<'a> {
    opts: CanonOptions<'a>,
    preserve_input_order: bool,
    steps: Vec<String>,
    assumptions: Vec<String>,
    next_alias: usize,
    scopes: Vec<Scope>,
    aliases: HashMap<String, AliasInfo>,
    orig_aliases: HashSet<String>,
    unresolved: Vec<String>,
}

impl<'a> Canon<'a> {
    fn new(opts: CanonOptions<'a>) -> Self {
        Canon {
            opts,
            preserve_input_order: false,
            steps: Vec::new(),
            assumptions: Vec::new(),
            next_alias: 0,
            scopes: Vec::new(),
            aliases: HashMap::new(),
            orig_aliases: HashSet::new(),
            unresolved: Vec::new(),
        }
    }

    fn step(&mut self, name: &str) {
        if !self.steps.iter().any(|s| s == name) {
            self.steps.push(name.to_string());
        }
    }

    fn assume(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.assumptions.contains(&text) {
            self.assumptions.push(text);
        }
    }

    fn fresh_alias(&mut self) -> String {
        let alias = format!("__a{}", self.next_alias);
        self.next_alias += 1;
        alias
    }

    fn check_unresolved(&self) -> CResult<()> {
        for name in &self.unresolved {
            if self.orig_aliases.contains(name) {
                return unsupported(format!(
                    "the name {name} could not be resolved and matches a table alias"
                ));
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------- name resolution

    fn resolve_query(&mut self, q: &mut Query) -> CResult<()> {
        if q.with.is_some() {
            return unsupported("WITH left after inlining");
        }
        if q.is_pipe() {
            return unsupported("pipe syntax");
        }
        let mut order_by = std::mem::take(&mut q.order_by);
        match &mut q.body {
            SetExpr::Select(s) => self.resolve_select(s, &mut order_by)?,
            body => {
                self.resolve_set_expr(body)?;
                for o in &mut order_by {
                    match &mut o.expr {
                        Expr::Identifier(id) => id.value = id.value.to_lowercase(),
                        Expr::Literal(Literal::Int(_)) => {}
                        _ => {
                            return unsupported(
                                "ORDER BY of a set operation reads more than output columns",
                            )
                        }
                    }
                }
            }
        }
        q.order_by = order_by;
        if let Some(limit) = &q.limit {
            for e in std::iter::once(&limit.count).chain(limit.offset.iter()) {
                if !is_constant(e) {
                    return unsupported("LIMIT with a computed count");
                }
            }
        }
        Ok(())
    }

    fn resolve_set_expr(&mut self, body: &mut SetExpr) -> CResult<()> {
        match body {
            SetExpr::Select(s) => self.resolve_select(s, &mut Vec::new()),
            SetExpr::Query(q) => self.resolve_query(q),
            SetExpr::SetOperation { left, right, .. } => {
                self.resolve_set_expr(left)?;
                self.resolve_set_expr(right)
            }
            SetExpr::From(_) => unsupported("pipe syntax"),
        }
    }

    fn top(&mut self) -> &mut Scope {
        self.scopes.last_mut().expect("a scope")
    }

    fn resolve_select(&mut self, s: &mut Select, order_by: &mut [OrderByExpr]) -> CResult<()> {
        self.scopes.push(Scope::default());
        let result = self.resolve_select_inner(s, order_by);
        self.scopes.pop();
        result?;
        // Inspect resolved operands once, before normalization can erase a coercion
        // (e.g. IF(TRUE, int_key, float_value)) or inline a computed projection.
        if self.unresolved.is_empty() && !unnest::has_expansion(s) {
            self.left_to_inner_by_foreign_key(s);
            self.eliminate_self_joins(s, order_by);
            self.eliminate_joins(s, order_by);
            self.derived_joins_to_exists(s, order_by);
        }
        Ok(())
    }

    fn resolve_select_inner(
        &mut self,
        s: &mut Select,
        order_by: &mut [OrderByExpr],
    ) -> CResult<()> {
        let single_pivot = matches!(s.from.as_slice(), [t] if t.joins.is_empty()
            && matches!(t.relation, TableFactor::Pivot { .. }));
        for t in &mut s.from {
            self.resolve_twj(t)?;
        }
        if unnest::has_expansion(s) {
            self.check_expansion(s)?;
        }
        // explicit lower-case output names, taken before columns are rewritten
        let mut outputs: Vec<(String, Expr)> = Vec::new();
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, alias } = item {
                let name = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .or_else(|| expr.implicit_name().map(|n| n.to_lowercase()));
                if let Some(n) = name {
                    *alias = Some(Ident::new(n.clone()));
                    outputs.push((n, expr.clone()));
                }
            }
        }
        if let Some(w) = &mut s.where_clause {
            self.resolve_expr(w)?;
        }
        let has_using = self.scopes.last().is_some_and(|s| s.has_using);
        for item in &mut s.projection {
            match item {
                SelectItem::Expr { expr, .. } => self.resolve_expr(expr)?,
                SelectItem::Wildcard(options) => {
                    if has_using {
                        return unsupported("SELECT * over a USING join");
                    }
                    self.resolve_wildcard_options(options)?;
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let parts = column_parts(qualifier)
                        .ok_or_else(|| CanonError::Unsupported("(expr).* items".into()))?;
                    if parts.len() != 1 {
                        return unsupported("struct.* items");
                    }
                    let name = parts[0].to_lowercase();
                    let alias = self
                        .scopes
                        .last()
                        .and_then(|scope| {
                            scope
                                .sources
                                .iter()
                                .find(|s| s.orig.as_deref() == Some(name.as_str()))
                        })
                        .map(|s| s.alias.clone());
                    match alias {
                        Some(a) => *qualifier = Expr::Identifier(Ident::new(a)),
                        None => return unsupported("a qualified * that does not name a FROM item"),
                    }
                    self.resolve_wildcard_options(options)?;
                }
            }
        }
        // a replaced column is an output name too: GROUP BY, HAVING, QUALIFY and ORDER BY may
        // read the replaced value under it, which the resolution below does not model
        let replaced: Vec<String> = s
            .projection
            .iter()
            .flat_map(|item| match item {
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => o
                    .replace
                    .iter()
                    .filter_map(|r| r.alias.as_ref().map(|a| a.value.clone()))
                    .collect::<Vec<_>>(),
                SelectItem::Expr { .. } => Vec::new(),
            })
            .collect();
        if !replaced.is_empty() {
            let mut clauses: Vec<&Expr> = s.having.iter().chain(s.qualify.iter()).collect();
            clauses.extend(order_by.iter().map(|o| &o.expr));
            if let Some(GroupBy::Items(items)) = &s.group_by {
                for item in items {
                    match item {
                        GroupByItem::Expr(e) => clauses.push(e),
                        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => clauses.extend(es),
                        _ => {}
                    }
                }
            }
            if clauses.iter().any(|e| names_any(e, &replaced)) {
                return unsupported(
                    "a column replaced by SELECT * REPLACE is named in GROUP BY, HAVING, QUALIFY or ORDER BY",
                );
            }
        }
        let resolved: Vec<(String, Expr)> = s
            .projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::Expr {
                    expr,
                    alias: Some(a),
                } => Some((a.value.clone(), expr.clone())),
                _ => None,
            })
            .collect();
        let projection = s.projection.clone();
        let aggregated = s.group_by.is_some()
            || projection
                .iter()
                .any(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr)))
            || s.having.as_ref().is_some_and(contains_aggregate);
        let mut group_names: Vec<String> = Vec::new();
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            for item in items.iter_mut() {
                match item {
                    GroupByItem::Expr(e) => {
                        if let Expr::Identifier(id) = e.unnested() {
                            group_names.push(id.value.to_lowercase());
                        }
                        self.resolve_group_key(e, &outputs, &resolved, &projection)?
                    }
                    GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                        for e in es {
                            self.resolve_group_key(e, &outputs, &resolved, &projection)?;
                        }
                    }
                    GroupByItem::GroupingSets(_) => return unsupported("GROUPING SETS"),
                    GroupByItem::Empty => {}
                }
            }
        }
        for e in s.having.iter_mut().chain(s.qualify.iter_mut()) {
            self.resolve_alias_refs(e, &outputs, &resolved, aggregated, &group_names)?;
            self.resolve_expr(e)?;
        }
        for o in order_by.iter_mut() {
            if let Expr::Literal(Literal::Int(text)) = o.expr.unnested() {
                o.expr = ordinal(text, &projection)?;
                continue;
            }
            self.resolve_alias_refs(&mut o.expr, &outputs, &resolved, aggregated, &group_names)?;
            self.resolve_expr(&mut o.expr)?;
        }
        if single_pivot && order_by.is_empty() {
            if let Some(projected) = reshape::project_pivot(s) {
                *s = projected;
                self.step("direct PIVOT projection retained all implicit grouping keys");
            }
        }
        Ok(())
    }

    fn resolve_wildcard_options(&mut self, options: &mut WildcardOptions) -> CResult<()> {
        for e in &mut options.except {
            e.value = e.value.to_lowercase();
        }
        // the replacing expressions read the FROM items' columns, not select aliases
        for r in &mut options.replace {
            self.resolve_expr(&mut r.expr)?;
            if let Some(a) = &mut r.alias {
                a.value = a.value.to_lowercase();
            }
        }
        Ok(())
    }

    fn resolve_group_key(
        &mut self,
        e: &mut Expr,
        outputs: &[(String, Expr)],
        resolved: &[(String, Expr)],
        projection: &[SelectItem],
    ) -> CResult<()> {
        if let Expr::Literal(Literal::Int(text)) = e.unnested() {
            *e = ordinal(text, projection)?;
            return Ok(());
        }
        if let Expr::Identifier(id) = e.unnested() {
            let name = id.value.to_lowercase();
            if let Some((_, original)) = outputs.iter().find(|(n, _)| *n == name) {
                let same_column = original
                    .implicit_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&name))
                    && column_parts(original.unnested()).is_some();
                if !same_column && !contains_aggregate(original) {
                    if self.lookup_status(&name) != Lookup::NotFound {
                        return unsupported(format!(
                            "GROUP BY {name} names a select alias and possibly a column"
                        ));
                    }
                    let (_, expr) = resolved.iter().find(|(n, _)| *n == name).ok_or_else(|| {
                        CanonError::Unsupported("alias without expression".into())
                    })?;
                    *e = expr.clone();
                    return Ok(());
                }
            }
        }
        self.resolve_expr(e)
    }

    fn resolve_alias_refs(
        &mut self,
        e: &mut Expr,
        outputs: &[(String, Expr)],
        resolved: &[(String, Expr)],
        aggregated: bool,
        group_names: &[String],
    ) -> CResult<()> {
        let mut problem: Option<String> = None;
        let statuses: HashMap<String, Lookup> = outputs
            .iter()
            .map(|(n, _)| (n.clone(), self.lookup_status(n)))
            .collect();
        walk_expr_mut(e, false, &mut |x| {
            let Expr::Identifier(id) = x else { return };
            let name = id.value.to_lowercase();
            let Some((_, original)) = outputs.iter().find(|(n, _)| *n == name) else {
                return;
            };
            let same_column = original
                .implicit_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(&name))
                && column_parts(original.unnested()).is_some();
            if same_column {
                return;
            }
            let computed = contains_aggregate(original) || contains_window(original);
            let alias_only = if aggregated && computed {
                !group_names.contains(&name)
            } else {
                statuses.get(&name) == Some(&Lookup::NotFound)
            };
            if !alias_only {
                problem = Some(format!("{name} names a select alias and possibly a column"));
                return;
            }
            if let Some((_, expr)) = resolved.iter().find(|(n, _)| *n == name) {
                *x = expr.clone();
            }
        });
        match problem {
            Some(p) => unsupported(p),
            None => Ok(()),
        }
    }

    fn resolve_twj(&mut self, t: &mut TableWithJoins) -> CResult<()> {
        self.resolve_factor(&mut t.relation)?;
        for join in &mut t.joins {
            if join.natural {
                return unsupported("NATURAL JOIN");
            }
            let before = self.top().sources.len();
            self.resolve_factor(&mut join.relation)?;
            match &mut join.constraint {
                JoinConstraint::On(e) => self.resolve_expr(e)?,
                JoinConstraint::Using(columns) => {
                    let scope = self.scopes.last().expect("scope").clone();
                    let left = &scope.sources[..before];
                    let right = &scope.sources[before..];
                    if right.len() != 1 {
                        return unsupported("USING with a parenthesized join on the right");
                    }
                    let mut conjuncts = Vec::new();
                    let mut merged = Vec::new();
                    for col in columns.iter() {
                        let c = col.value.to_lowercase();
                        let owner: Expr = if let Some((_, o)) =
                            scope.using.iter().find(|(n, _)| *n == c)
                        {
                            o.clone()
                        } else if left.len() == 1 {
                            compound(&left[0].alias, &c)
                        } else {
                            let known: Vec<&Source> = left
                                .iter()
                                .filter(|s| s.columns.as_ref().is_some_and(|cs| cs.contains(&c)))
                                .collect();
                            if known.len() == 1 && left.iter().all(|s| s.columns.is_some()) {
                                compound(&known[0].alias, &c)
                            } else {
                                return unsupported(
                                    "USING column whose left side is not certain (declare the columns of the tables in the schema)",
                                );
                            }
                        };
                        let right_column = compound(&right[0].alias, &c);
                        conjuncts.push(Expr::binary(
                            owner.clone(),
                            BinaryOperator::Eq,
                            right_column.clone(),
                        ));
                        // the merged column: the left column, the right one for RIGHT JOIN,
                        // the first non-NULL of both for FULL JOIN
                        let column = match join.kind {
                            JoinKind::Right => right_column,
                            JoinKind::Full => {
                                let mut args = match &owner {
                                    Expr::Function(f) if f.upper_name() == "COALESCE" => f
                                        .args
                                        .iter()
                                        .filter_map(|a| match a {
                                            FunctionArg::Expr(e) => Some(e.clone()),
                                            _ => None,
                                        })
                                        .collect(),
                                    _ => vec![owner],
                                };
                                args.push(right_column);
                                Expr::function("COALESCE", args)
                            }
                            _ => owner,
                        };
                        merged.push((c, column));
                    }
                    let top = self.top();
                    for (c, column) in merged {
                        top.using.retain(|(n, _)| *n != c);
                        top.using.push((c, column));
                    }
                    top.has_using = true;
                    join.constraint = match and_all(conjuncts) {
                        Some(e) => JoinConstraint::On(e),
                        None => JoinConstraint::None,
                    };
                    self.step("USING (k) to ON l.k = r.k");
                    self.assume(USING_ASSUMPTION);
                }
                JoinConstraint::None => {}
            }
        }
        Ok(())
    }

    fn resolve_factor(&mut self, factor: &mut TableFactor) -> CResult<()> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                system_time,
                ..
            } => {
                let parts = name.parts();
                *name = ObjectName(parts.iter().map(|p| Ident::new(p.clone())).collect());
                let orig = alias
                    .as_ref()
                    .map(|a| a.value.to_lowercase())
                    .unwrap_or_else(|| name.base_name().to_lowercase());
                let dotted = name.table_name().dotted();
                let (columns, key) = match self.opts.schema {
                    Some(schema) => match schema.resolve_key(&dotted) {
                        Some(key) => {
                            let cols = schema.tables[&key].columns.clone();
                            ((!cols.is_empty()).then_some(cols), key)
                        }
                        None => (None, dotted),
                    },
                    None => (None, dotted),
                };
                if let Some(e) = system_time {
                    self.resolve_expr(e)?;
                }
                let new = self.fresh_alias();
                *alias = Some(Ident::new(new.clone()));
                // A snapshot need not meet the declarations about the current table: its alias
                // gets none of the table's declared facts.
                let table = system_time.is_none().then_some(key);
                self.aliases.insert(
                    new.clone(),
                    AliasInfo {
                        table,
                        derived: false,
                    },
                );
                self.orig_aliases.insert(orig.clone());
                self.top().sources.push(Source {
                    orig: Some(orig),
                    alias: new,
                    columns,
                    value: false,
                });
                Ok(())
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let saved = self.scopes.pop().expect("scope");
                let result = self.resolve_query(subquery);
                self.scopes.push(saved);
                result?;
                let columns = output_columns(subquery);
                self.bind_derived(alias, columns);
                Ok(())
            }
            TableFactor::Pivot { .. } | TableFactor::Unpivot { .. } => self.resolve_reshape(factor),
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                // The array sees preceding ranges and outer scopes, never its own bindings.
                self.resolve_expr(array)?;
                self.bind_value(alias, false);
                if let Some(offset) = with_offset {
                    self.bind_value(offset, true);
                }
                Ok(())
            }
            TableFactor::NestedJoin { table, alias } => {
                if alias.is_some() {
                    return unsupported("an aliased parenthesized join");
                }
                self.resolve_twj(table)
            }
            _ => unsupported("this FROM item"),
        }
    }

    fn bind_derived(&mut self, alias: &mut Option<Ident>, columns: Option<Vec<String>>) {
        let orig = alias.as_ref().map(|a| a.value.to_lowercase());
        if let Some(o) = &orig {
            self.orig_aliases.insert(o.clone());
        }
        let new = self.fresh_alias();
        *alias = Some(Ident::new(new.clone()));
        self.aliases.insert(
            new.clone(),
            AliasInfo {
                table: None,
                derived: true,
            },
        );
        self.top().sources.push(Source {
            orig,
            alias: new,
            columns,
            value: false,
        });
    }

    fn lookup_status(&self, name: &str) -> Lookup {
        for scope in self.scopes.iter().rev() {
            if scope.using.iter().any(|(c, _)| c == name) {
                return Lookup::Found;
            }
            let known = scope.sources.iter().any(|s| {
                (s.value && s.orig.as_deref() == Some(name))
                    || s.columns
                        .as_ref()
                        .is_some_and(|c| c.iter().any(|x| x == name))
            });
            if known {
                return Lookup::Found;
            }
            if scope.sources.iter().any(|s| s.columns.is_none()) {
                return Lookup::Maybe;
            }
        }
        Lookup::NotFound
    }

    fn lookup(&mut self, parts: &[String]) -> CResult<Option<Expr>> {
        let first = parts[0].to_lowercase();
        if first.starts_with("__a") && self.aliases.contains_key(&first) {
            return Ok(None);
        }
        let lower: Vec<String> = parts.iter().map(|p| p.to_lowercase()).collect();
        if parts.len() >= 2 {
            // `x.c`: the nearest FROM item named x, unless a nearer source surely has a column x
            let mut passed_unknown = false;
            let mut hit: Option<String> = None;
            for scope in self.scopes.iter().rev() {
                if let Some(src) = scope
                    .sources
                    .iter()
                    .find(|s| s.orig.as_deref() == Some(first.as_str()))
                {
                    hit = Some(src.alias.clone());
                    break;
                }
                let column_here = scope.using.iter().any(|(c, _)| *c == first)
                    || scope
                        .sources
                        .iter()
                        .any(|s| s.columns.as_ref().is_some_and(|c| c.contains(&first)));
                if column_here {
                    break;
                }
                if scope.sources.iter().any(|s| s.columns.is_none()) {
                    passed_unknown = true;
                }
            }
            if let Some(alias) = hit {
                if passed_unknown {
                    self.assume(QUALIFIED_ASSUMPTION);
                }
                let mut out = vec![Ident::new(alias)];
                out.extend(lower[1..].iter().map(|p| Ident::new(p.clone())));
                return Ok(Some(Expr::CompoundIdentifier(out)));
            }
        }
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            if let Some(src) = scope
                .sources
                .iter()
                .find(|s| s.orig.as_deref() == Some(first.as_str()))
            {
                if parts.len() == 1 {
                    if src.value {
                        return Ok(Some(Expr::Identifier(Ident::new(src.alias.clone()))));
                    }
                    return unsupported(format!("the table alias {first} used as a value"));
                }
                let mut out = vec![Ident::new(src.alias.clone())];
                out.extend(lower[1..].iter().map(|p| Ident::new(p.clone())));
                return Ok(Some(Expr::CompoundIdentifier(out)));
            }
            if let Some((_, merged)) = scope.using.iter().find(|(c, _)| *c == first) {
                // `k` or `k.field`: the merged column, then any fields read from it
                let mut out = merged.clone();
                for part in &lower[1..] {
                    out = match out {
                        Expr::CompoundIdentifier(mut path) => {
                            path.push(Ident::new(part.clone()));
                            Expr::CompoundIdentifier(path)
                        }
                        other => Expr::FieldAccess {
                            expr: Box::new(other),
                            field: Ident::new(part.clone()),
                        },
                    };
                }
                return Ok(Some(out));
            }
            let known: Vec<&Source> = scope
                .sources
                .iter()
                .filter(|s| s.columns.as_ref().is_some_and(|c| c.contains(&first)))
                .collect();
            let maybe: Vec<&Source> = scope
                .sources
                .iter()
                .filter(|s| s.columns.is_none())
                .collect();
            let pick = match (known.len(), maybe.len()) {
                (1, 0) => known[0],
                (0, 0) => continue,
                // An array subquery in the first FROM factor can have an
                // enclosing scope with no sources. It cannot capture a column
                // from that scope. Retain uncertainty if any outer range exists.
                (0, 1) if self.scopes[..depth].iter().all(|s| s.sources.is_empty()) => maybe[0],
                (n, _) if n >= 2 => return unsupported(format!("the column {first} is ambiguous")),
                _ => {
                    self.unresolved.push(first);
                    return Ok(Some(lower_ident(&lower)));
                }
            };
            let mut out = vec![Ident::new(pick.alias.clone())];
            out.extend(lower.iter().map(|p| Ident::new(p.clone())));
            return Ok(Some(Expr::CompoundIdentifier(out)));
        }
        self.unresolved.push(first);
        Ok(Some(lower_ident(&lower)))
    }

    fn resolve_expr(&mut self, e: &mut Expr) -> CResult<()> {
        // STRUCT(x) inherits the name of x, even after a range is renamed.
        if let Expr::Struct {
            fields,
            typed: None,
        } = e
        {
            for field in fields {
                if field.alias.is_none() {
                    if let Expr::Identifier(id) = field.expr.unnested() {
                        if self.scopes.iter().any(|scope| {
                            scope
                                .sources
                                .iter()
                                .any(|s| s.value && s.orig.as_ref().is_some_and(|n| id.matches(n)))
                        }) {
                            field.alias = Some(id.clone());
                        }
                    }
                }
            }
        }
        match e {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts = column_parts(e).expect("a column");
                if let Some(new) = self.lookup(&parts)? {
                    *e = new;
                }
                Ok(())
            }
            Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => self.resolve_query(q),
            Expr::InSubquery { expr, subquery, .. } => {
                self.resolve_expr(expr)?;
                self.resolve_query(subquery)
            }
            Expr::LikeQuantified { expr, patterns, .. } => {
                self.resolve_expr(expr)?;
                match patterns {
                    LikePatterns::List(list) => {
                        for x in list {
                            self.resolve_expr(x)?;
                        }
                        Ok(())
                    }
                    LikePatterns::Unnest(x) => self.resolve_expr(x),
                    LikePatterns::Subquery(q) => self.resolve_query(q),
                }
            }
            Expr::Lambda { .. } | Expr::ScalarWith { .. } => unsupported("lambda/WITH expressions"),
            Expr::FieldAccess { expr, field } => {
                field.value = field.value.to_lowercase();
                self.resolve_expr(expr)
            }
            Expr::Function(f) => {
                if matches!(f.over, Some(WindowType::Named(_))) {
                    return unsupported("named windows");
                }
                for child in e.children_mut() {
                    self.resolve_expr(child)?;
                }
                Ok(())
            }
            Expr::NamedArg { value, .. } => self.resolve_expr(value),
            other => {
                for child in other.children_mut() {
                    self.resolve_expr(child)?;
                }
                Ok(())
            }
        }
    }

    // ----------------------------------------------------------- normalization

    fn norm_query(&mut self, q: Query, pos: Pos) -> CResult<Query> {
        if crate::work::tick() {
            return unsupported("the time limit was reached");
        }
        let mut q = q;
        let body = std::mem::replace(
            &mut q.body,
            SetExpr::Query(Box::new(Query::from_body(SetExpr::From(Vec::new())))),
        );
        let mut order_by = std::mem::take(&mut q.order_by);
        q.body = match body {
            SetExpr::Select(s) => {
                let s = self.norm_select(*s, &mut order_by)?;
                SetExpr::Select(Box::new(s))
            }
            other => self.norm_set_expr(other)?,
        };
        let mut normalized = Vec::new();
        for o in order_by {
            normalized.push(OrderByExpr {
                expr: self.norm_expr(o.expr)?,
                ..o
            });
        }
        q.order_by = normalized;
        if let Some(limit) = q.limit.take() {
            q.limit = Some(Limit {
                count: self.norm_expr(limit.count)?,
                offset: match limit.offset {
                    Some(o) => Some(self.norm_expr(o)?),
                    None => None,
                },
            });
        }
        if q.limit.is_none()
            && !q.order_by.is_empty()
            && !self.preserve_input_order
            && !matches!(pos, Pos::Root | Pos::Array)
            && q.order_by.iter().all(|o| cannot_fail(&o.expr))
            && !order_aggregates(&q)
        {
            q.order_by.clear();
            self.step("ORDER BY without LIMIT dropped in a subquery");
        }
        // SELECT * FROM (q') and SELECT <all columns> FROM (q') are q'
        loop {
            if !q.order_by.is_empty() || q.limit.is_some() {
                break;
            }
            match identity_inner(&q) {
                Some(inner) => {
                    q = inner;
                    self.step("identity projection over a subquery removed");
                }
                None => break,
            }
        }
        if let Some(merged) = self.merge_limited_projection(&q, pos) {
            q = merged;
            self.step("projection over an ordered LIMIT subquery moved inside it");
        }
        // what an EXISTS subquery selects does not matter, unless it aggregates (one row always)
        if pos == Pos::Exists && q.order_by.is_empty() && q.pipes.is_empty() {
            if let SetExpr::Select(s) = &mut q.body {
                let plain = !s.distinct
                    && s.select_as.is_none()
                    && s.group_by.is_none()
                    && s.having.is_none()
                    && s.qualify.is_none()
                    && s.window.is_empty()
                    && !s.projection.iter().any(|i| match i {
                        SelectItem::Expr { expr, .. } => {
                            contains_aggregate(expr) || contains_window(expr)
                        }
                        _ => false,
                    });
                let one = [SelectItem::Expr {
                    expr: Expr::Literal(Literal::int(1)),
                    alias: None,
                }];
                if plain && s.projection.as_slice() != one {
                    s.projection = one.to_vec();
                    self.step("EXISTS subquery selects 1");
                }
            }
        }
        // a parenthesized body alone
        if q.order_by.is_empty() && q.limit.is_none() {
            if let SetExpr::Query(inner) = &q.body {
                let inner = (**inner).clone();
                q = inner;
            }
        }
        Ok(q)
    }

    /// `SELECT f(a.x) FROM (SELECT ... FROM t ORDER BY k LIMIT n OFFSET m) AS a` is
    /// `SELECT f(t.x) FROM t ORDER BY k LIMIT n OFFSET m`: a row-wise projection commutes with
    /// the ordered limit when the outer query only projects (no filter, grouping, `DISTINCT` or
    /// `ORDER BY` of its own) and the inner `ORDER BY` reads table columns.
    fn merge_limited_projection(&mut self, q: &Query, pos: Pos) -> Option<Query> {
        if q.with.is_some() || !q.pipes.is_empty() || !q.order_by.is_empty() || q.limit.is_some() {
            return None;
        }
        let SetExpr::Select(s) = &q.body else {
            return None;
        };
        if s.distinct
            || s.select_as.is_some()
            || s.where_clause.is_some()
            || s.group_by.is_some()
            || s.having.is_some()
            || s.qualify.is_some()
            || !s.window.is_empty()
            || s.from.len() != 1
            || !s.from[0].joins.is_empty()
        {
            return None;
        }
        let TableFactor::Derived {
            subquery,
            alias: Some(alias),
            sample: None,
        } = &s.from[0].relation
        else {
            return None;
        };
        let alias = alias.value.clone();
        if subquery.with.is_some()
            || !subquery.pipes.is_empty()
            || subquery.order_by.is_empty()
            || subquery.limit.is_none()
        {
            return None;
        }
        let SetExpr::Select(inner) = &subquery.body else {
            return None;
        };
        if inner.distinct
            || inner.select_as.is_some()
            || inner.group_by.is_some()
            || inner.having.is_some()
            || inner.qualify.is_some()
            || !inner.window.is_empty()
            || inner.from.len() != 1
            || !inner.from[0].joins.is_empty()
        {
            return None;
        }
        // the inner ORDER BY must read columns by their table, not output names
        let mut qualified = true;
        for o in &subquery.order_by {
            if crate::util::contains_subquery(&o.expr) {
                qualified = false;
            }
            crate::util::visit_shallow(&o.expr, &mut |e: &Expr| {
                if matches!(e, Expr::Identifier(_)) {
                    qualified = false;
                }
            });
        }
        if !qualified {
            return None;
        }
        // what each column of the derived table is
        let star_source = match inner.projection.as_slice() {
            [SelectItem::Wildcard(o)] if o.except.is_empty() && o.replace.is_empty() => {
                match &inner.from[0].relation {
                    TableFactor::Table { alias: Some(a), .. } => Some(a.value.clone()),
                    _ => return None,
                }
            }
            _ => None,
        };
        let mut columns: HashMap<String, Expr> = HashMap::new();
        if star_source.is_none() {
            for item in &inner.projection {
                match item {
                    SelectItem::Expr {
                        expr,
                        alias: Some(a),
                    } if !contains_aggregate(expr)
                        && !contains_window(expr)
                        && !crate::util::contains_subquery(expr) =>
                    {
                        if columns.insert(a.value.clone(), expr.clone()).is_some() {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
        }
        let mut outer = (**s).clone();
        let mut ok = true;
        for item in &mut outer.projection {
            match item {
                SelectItem::Expr { expr, alias } => {
                    if contains_aggregate(expr)
                        || contains_window(expr)
                        || crate::util::contains_subquery(expr)
                    {
                        ok = false;
                    }
                    // an unaliased column keeps its name outside the root
                    if alias.is_none() && pos != Pos::Root {
                        if let Expr::CompoundIdentifier(parts) = expr.unnested() {
                            if parts.len() == 2 {
                                *alias = Some(parts[1].clone());
                            }
                        }
                    }
                }
                _ => ok = false,
            }
        }
        if !ok {
            return None;
        }
        let lookup = |c: &str| -> Option<Expr> {
            match &star_source {
                Some(src) => Some(Expr::CompoundIdentifier(vec![
                    Ident::new(src.clone()),
                    Ident::new(c.to_string()),
                ])),
                None => columns.get(c).cloned(),
            }
        };
        if !Self::replace_alias_reads(&mut outer, &mut [], &alias, &lookup) {
            return None;
        }
        let mut body = (**inner).clone();
        body.projection = outer.projection;
        self.aliases.remove(&alias);
        Some(Query {
            with: None,
            body: SetExpr::Select(Box::new(body)),
            order_by: subquery.order_by.clone(),
            limit: subquery.limit.clone(),
            pipes: Vec::new(),
        })
    }

    fn norm_set_expr(&mut self, body: SetExpr) -> CResult<SetExpr> {
        match body {
            SetExpr::Select(s) => {
                let s = self.norm_select(*s, &mut Vec::new())?;
                // `SELECT * FROM (inner)` as a branch is `inner`
                let as_query = Query::from_body(SetExpr::Select(Box::new(s)));
                match identity_inner(&as_query) {
                    Some(inner)
                        if inner.order_by.is_empty()
                            && inner.limit.is_none()
                            && inner.with.is_none()
                            && inner.pipes.is_empty() =>
                    {
                        self.step("identity projection over a subquery removed");
                        Ok(inner.body)
                    }
                    _ => Ok(as_query.body),
                }
            }
            SetExpr::Query(q) => {
                let inner = self.norm_query(*q, Pos::Branch)?;
                if inner.order_by.is_empty() && inner.limit.is_none() && inner.with.is_none() {
                    Ok(inner.body)
                } else {
                    Ok(SetExpr::Query(Box::new(inner)))
                }
            }
            SetExpr::SetOperation {
                op,
                quantifier,
                mode,
                corresponding,
                left,
                right,
            } => {
                let left = self.norm_set_expr(*left)?;
                let right = self.norm_set_expr(*right)?;
                // a by-name operation becomes the positional one when that is exact
                let (mode, corresponding, left, right) = match corresponding {
                    Some(c) => match by_name::positionalize(quantifier, mode, &c, &left, &right) {
                        Some((l, r)) => {
                            self.step(
                                "set operation matched by name rewritten to positional columns",
                            );
                            (None, None, l, r)
                        }
                        None => (mode, Some(c), left, right),
                    },
                    None => (mode, None, left, right),
                };
                if self.preserve_input_order || mode.is_some() || corresponding.is_some() {
                    return Ok(SetExpr::SetOperation {
                        op,
                        quantifier,
                        mode,
                        corresponding,
                        left: Box::new(left),
                        right: Box::new(right),
                    });
                }
                Ok(self.canonical_set_op(op, quantifier, left, right))
            }
            SetExpr::From(_) => unsupported("pipe syntax"),
        }
    }

    fn canonical_set_op(
        &mut self,
        op: SetOperator,
        quantifier: SetQuantifier,
        left: SetExpr,
        right: SetExpr,
    ) -> SetExpr {
        let distinct = quantifier != SetQuantifier::All;
        let flattenable = |x: &SetExpr| -> bool {
            match x {
                SetExpr::SetOperation {
                    op: o,
                    quantifier: q,
                    mode: None,
                    corresponding: None,
                    ..
                } => {
                    *o == op
                        && match op {
                            SetOperator::Union => {
                                if distinct {
                                    true
                                } else {
                                    *q == SetQuantifier::All
                                }
                            }
                            // A nested INTERSECT compares its rows in its own branches'
                            // supertype, before they are coerced to the enclosing one: INT64
                            // 2^53 + 1 and 2^53 differ there and agree as FLOAT64. Regrouping
                            // would compare them in the wider type, so only a binary INTERSECT's
                            // two operands are reordered (its supertype is symmetric).
                            SetOperator::Intersect | SetOperator::Except => false,
                        }
                }
                _ => false,
            }
        };
        if op == SetOperator::Except {
            return SetExpr::SetOperation {
                op,
                quantifier,
                mode: None,
                corresponding: None,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        let mut branches = Vec::new();
        fn collect(x: SetExpr, ok: &dyn Fn(&SetExpr) -> bool, out: &mut Vec<SetExpr>) {
            if ok(&x) {
                if let SetExpr::SetOperation { left, right, .. } = x {
                    collect(*left, ok, out);
                    collect(*right, ok, out);
                    return;
                }
            }
            out.push(x);
        }
        collect(left, &flattenable, &mut branches);
        collect(right, &flattenable, &mut branches);
        // commutativity needs every branch to name its columns alike (names come from the first)
        let names: Vec<Option<Vec<String>>> = branches
            .iter()
            .map(|b| output_columns(&Query::from_body(b.clone())))
            .collect();
        let sortable = names.iter().all(|n| n.is_some() && *n == names[0]);
        if sortable {
            let before: Vec<String> = branches.iter().map(set_expr_text).collect();
            branches.sort_by_cached_key(|b| (alpha_text(b), set_expr_text(b)));
            let after: Vec<String> = branches.iter().map(set_expr_text).collect();
            if before != after {
                self.step("set operation branches sorted (commutativity)");
            }
            if distinct {
                let mut seen = HashSet::new();
                let count = branches.len();
                let mut kept: Vec<SetExpr> = Vec::new();
                for b in branches {
                    if seen.insert(alpha_text(&b)) {
                        kept.push(b);
                    }
                }
                if kept.len() < count {
                    self.step("duplicate set operation branches removed (idempotence)");
                }
                if kept.len() == 1 {
                    let only = kept.pop().expect("one branch");
                    if let SetExpr::Select(mut s) = only {
                        s.distinct = true;
                        return SetExpr::Select(s);
                    }
                    kept = vec![only.clone(), only];
                }
                branches = kept;
            }
        }
        let mut iter = branches.into_iter();
        let first = iter.next().expect("a branch");
        iter.fold(first, |acc, b| SetExpr::SetOperation {
            op,
            quantifier: if distinct {
                SetQuantifier::Distinct
            } else {
                SetQuantifier::All
            },
            mode: None,
            corresponding: None,
            left: Box::new(acc),
            right: Box::new(b),
        })
    }

    fn norm_factor(&mut self, factor: TableFactor) -> CResult<TableFactor> {
        Ok(match factor {
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => TableFactor::Unnest {
                array: Box::new(self.norm_expr(*array)?),
                alias,
                with_offset,
            },
            TableFactor::Derived {
                subquery,
                alias,
                sample,
            } => TableFactor::Derived {
                subquery: Box::new(self.norm_query(*subquery, Pos::Derived)?),
                alias,
                sample,
            },
            TableFactor::NestedJoin { table, alias } => TableFactor::NestedJoin {
                table: Box::new(self.norm_twj(*table)?),
                alias,
            },
            TableFactor::Table {
                name,
                alias,
                system_time,
                sample,
            } => TableFactor::Table {
                name,
                alias,
                system_time: match system_time {
                    Some(e) => Some(self.norm_expr(e)?),
                    None => None,
                },
                sample,
            },
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => TableFactor::Pivot {
                table: Box::new(self.norm_factor(*table)?),
                aggregates,
                value_column,
                values,
                alias,
            },
            TableFactor::Unpivot {
                table,
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            } => TableFactor::Unpivot {
                table: Box::new(self.norm_factor(*table)?),
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            },
            other => other,
        })
    }

    fn norm_twj(&mut self, t: TableWithJoins) -> CResult<TableWithJoins> {
        let relation = self.norm_factor(t.relation)?;
        let mut joins = Vec::new();
        for j in t.joins {
            let unconstrained = matches!(j.constraint, JoinConstraint::None);
            joins.push(Join {
                relation: self.norm_factor(j.relation)?,
                constraint: match j.constraint {
                    JoinConstraint::On(e) => {
                        let e = self.norm_expr(e)?;
                        if is_true_lit(&e) && j.kind == JoinKind::Inner {
                            JoinConstraint::None
                        } else {
                            JoinConstraint::On(e)
                        }
                    }
                    other => other,
                },
                kind: if j.kind == JoinKind::Inner && unconstrained {
                    JoinKind::Cross
                } else {
                    j.kind
                },
                natural: j.natural,
            });
        }
        Ok(TableWithJoins { relation, joins })
    }

    fn norm_select(&mut self, s: Select, order_by: &mut [OrderByExpr]) -> CResult<Select> {
        let mut s = s;
        // CTEs have been inlined. Keep inner ordering and set-operation trees
        // through every layer feeding a potentially inexact reduction.
        let outer = self.preserve_input_order;
        let reductions = crate::input_checks::reductions(&s, self.opts.schema, &|_| false);
        self.preserve_input_order |= reductions != crate::exact::Class::Exact;
        if reductions == crate::exact::Class::Reject {
            self.assume(FLOAT_AGGREGATION_ASSUMPTION);
        }
        let mut from = Vec::new();
        for t in std::mem::take(&mut s.from) {
            from.push(self.norm_twj(t)?);
        }
        self.preserve_input_order = outer;
        s.from = from;
        self.expand_star(&mut s);
        s.where_clause = match s.where_clause.take() {
            Some(e) => Some(self.norm_expr(e)?),
            None => None,
        };
        if s.where_clause.as_ref().is_some_and(is_true_lit) {
            s.where_clause = None;
            self.step("WHERE TRUE dropped");
        }
        let mut projection = Vec::new();
        for item in std::mem::take(&mut s.projection) {
            projection.push(match item {
                SelectItem::Expr { expr, alias } => SelectItem::Expr {
                    expr: self.norm_expr(expr)?,
                    alias,
                },
                SelectItem::Wildcard(mut options) => {
                    self.norm_wildcard_options(&mut options)?;
                    SelectItem::Wildcard(options)
                }
                SelectItem::QualifiedWildcard {
                    qualifier,
                    mut options,
                } => {
                    self.norm_wildcard_options(&mut options)?;
                    SelectItem::QualifiedWildcard { qualifier, options }
                }
            });
        }
        s.projection = projection;
        if let Some(keys) = group_by_all::keys(&s) {
            s.group_by = Some(GroupBy::Items(
                keys.into_iter().map(GroupByItem::Expr).collect(),
            ));
            self.step("GROUP BY ALL read as its explicit keys");
        }
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            let mut out = Vec::new();
            for item in std::mem::take(items) {
                out.push(match item {
                    GroupByItem::Expr(e) => GroupByItem::Expr(self.norm_expr(e)?),
                    GroupByItem::Rollup(es) => GroupByItem::Rollup(self.norm_exprs(es)?),
                    GroupByItem::Cube(es) => GroupByItem::Cube(self.norm_exprs(es)?),
                    other => other,
                });
            }
            *items = out;
        }
        s.having = match s.having.take() {
            Some(e) => Some(self.norm_expr(e)?),
            None => None,
        };
        s.qualify = match s.qualify.take() {
            Some(e) => {
                let e = self.norm_expr(e)?;
                Some(self.first_row_filters(e)?)
            }
            None => None,
        };

        self.left_to_inner_by_rejection(&mut s);
        self.flatten_inner_joins(&mut s)?;
        if self.unresolved.is_empty() {
            loop {
                if self.collapse_nested_distinct(&mut s)
                    || self.merge_rollup(&mut s, order_by)?
                    || self.absorb_one(&mut s, order_by)?
                    || self.absorb_join_operand(&mut s, order_by)
                {
                    self.flatten_inner_joins(&mut s)?;
                    self.left_to_inner_by_rejection(&mut s);
                } else {
                    break;
                }
            }
        }
        if self.unresolved.is_empty() {
            self.absorb_rank_filter(&mut s, order_by)?;
            self.unique_partition_qualify(&mut s);
        }
        if self.unresolved.is_empty() {
            self.group_key_rules(&mut s, order_by)?;
        }
        self.group_by_and_distinct(&mut s);
        self.count_not_null(&mut s);
        let lateral = unnest::has_expansion(&s);
        if !lateral {
            self.pull_up_union_aggregates(&mut s, order_by);
            self.prune_union_columns(&mut s, order_by);
        }
        // Even an inner UNNEST may read any range to its left.
        if !lateral && is_flat(&s) && s.from.len() > 1 {
            let before: Vec<String> = s
                .from
                .iter()
                .map(|t| table_factor_to_sql(&t.relation))
                .collect();
            s.from
                .sort_by_cached_key(|t| sort_key_text(&table_factor_to_sql(&t.relation)));
            let after: Vec<String> = s
                .from
                .iter()
                .map(|t| table_factor_to_sql(&t.relation))
                .collect();
            if before != after {
                self.step("inner join operands sorted (commutativity)");
            }
        }
        if let Some(w) = s.where_clause.take() {
            let w = self.norm_membership_filter(w)?;
            s.where_clause = (!is_true_lit(&w)).then_some(w);
        }
        if self.opts.propagate_constants {
            self.propagate_constants(&mut s);
        }
        self.aggregates_over_nothing(&mut s);
        // in these filters a NULL is as good as FALSE
        for slot in [&mut s.where_clause, &mut s.having, &mut s.qualify] {
            if let Some(e) = slot.take() {
                *slot = Some(self.drop_implied_not_null(e));
            }
        }
        for t in &mut s.from {
            for j in &mut t.joins {
                if let JoinConstraint::On(e) = &mut j.constraint {
                    *e = self.drop_implied_not_null(e.clone());
                }
            }
        }
        Ok(s)
    }

    fn norm_wildcard_options(&mut self, options: &mut WildcardOptions) -> CResult<()> {
        for r in &mut options.replace {
            r.expr = self.norm_expr(r.expr.clone())?;
        }
        Ok(())
    }

    /// `SELECT *` over one base table whose columns the schema declares lists them
    /// (`SELECT t.a AS a, t.b AS b`): the same columns in the same order.
    fn expand_star(&mut self, s: &mut Select) {
        if s.from.len() != 1 || !s.from[0].joins.is_empty() {
            return;
        }
        let TableFactor::Table {
            alias: Some(alias),
            system_time: None,
            sample: None,
            ..
        } = &s.from[0].relation
        else {
            return;
        };
        let alias = alias.value.clone();
        let plain = |o: &WildcardOptions| o.except.is_empty() && o.replace.is_empty();
        if !s.projection.iter().any(|i| match i {
            SelectItem::Wildcard(o) => plain(o),
            SelectItem::QualifiedWildcard {
                qualifier: Expr::Identifier(q),
                options,
            } => q.value == alias && plain(options),
            _ => false,
        }) {
            return;
        }
        let Some((key, table)) = self.table_of_ci(&alias) else {
            return;
        };
        let mut seen = HashSet::new();
        if table.columns.is_empty() || !table.columns.iter().all(|c| seen.insert(c.clone())) {
            return;
        }
        let columns: Vec<SelectItem> = table
            .columns
            .iter()
            .map(|c| SelectItem::Expr {
                expr: Expr::CompoundIdentifier(vec![
                    Ident::new(alias.clone()),
                    Ident::new(c.clone()),
                ]),
                alias: Some(Ident::new(c.clone())),
            })
            .collect();
        let mut out = Vec::new();
        for item in std::mem::take(&mut s.projection) {
            match &item {
                SelectItem::Wildcard(o) if plain(o) => out.extend(columns.iter().cloned()),
                SelectItem::QualifiedWildcard {
                    qualifier: Expr::Identifier(q),
                    options,
                } if q.value == alias && plain(options) => out.extend(columns.iter().cloned()),
                _ => out.push(item),
            }
        }
        s.projection = out;
        self.assume(format!("{key} has exactly its declared columns (declared)"));
        self.step("SELECT * listed as the table's declared columns");
    }

    /// `WHERE c = 10` (or `c IS NULL`) on a declared INT64 column fixes what a plain select
    /// reads from `c`: the projection reads `10` (or `NULL`, which is INT64) instead.
    fn propagate_constants(&mut self, s: &mut Select) {
        if s.group_by.is_some()
            || s.having.is_some()
            || s.qualify.is_some()
            || !s.window.is_empty()
            || s.select_as.is_some()
        {
            return;
        }
        let Some(w) = s.where_clause.clone() else {
            return;
        };
        let aggregated = s.projection.iter().any(|i| match i {
            SelectItem::Expr { expr, .. } => contains_aggregate(expr) || contains_window(expr),
            _ => true,
        });
        if aggregated {
            return;
        }
        let mut fixed: Vec<(Expr, Expr, String)> = Vec::new();
        for c in split_conjuncts(&w) {
            let (col, value) = match c.unnested() {
                Expr::BinaryOp {
                    left,
                    op: BinaryOperator::Eq,
                    right,
                } => match (int_value(left), int_value(right)) {
                    (None, Some(v)) => ((**left).clone(), int_expr(v)),
                    (Some(v), None) => ((**right).clone(), int_expr(v)),
                    _ => continue,
                },
                Expr::IsNull {
                    expr,
                    negated: false,
                } => ((**expr).clone(), Expr::null()),
                _ => continue,
            };
            let Some(fact) = self.exact_column(&col) else {
                continue;
            };
            if !fact.ends_with(" holds INT64 values (declared type)") {
                continue;
            }
            fixed.push((col.unnested().clone(), value, fact));
        }
        if fixed.is_empty() {
            return;
        }
        let mut used = Vec::new();
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                walk_expr_mut(expr, false, &mut |x| {
                    if let Some((_, value, fact)) = fixed.iter().find(|(c, _, _)| c == x) {
                        *x = value.clone();
                        used.push(fact.clone());
                    }
                });
            }
        }
        if !used.is_empty() {
            for fact in used {
                self.assume(fact);
            }
            self.step("columns fixed by the WHERE clause read as constants");
        }
    }

    /// `SELECT COUNT(*), SUM(x) FROM t WHERE FALSE` returns the one row `0, NULL`: a grand-total
    /// aggregate over no rows. Only plain aggregate calls (no `OVER`) and constants are read.
    fn aggregates_over_nothing(&mut self, s: &mut Select) {
        if !matches!(&s.where_clause, Some(w) if is_false_lit(w) || is_null_lit(w))
            || s.group_by.is_some()
            || s.having.is_some()
            || s.qualify.is_some()
            || s.distinct
            || s.select_as.is_some()
            || !s.window.is_empty()
            || s.from.is_empty()
        {
            return;
        }
        let mut out = Vec::new();
        let mut aggregated = false;
        for item in &s.projection {
            let SelectItem::Expr { expr, alias } = item else {
                return;
            };
            let value = match expr.unnested() {
                Expr::Function(f)
                    if f.over.is_none()
                        && f.name.0.len() == 1
                        && f.order_by.is_empty()
                        && f.limit.is_none()
                        && f.having.is_none()
                        && f.args.iter().all(|a| match a {
                            FunctionArg::Expr(x) => !crate::util::contains_subquery(x),
                            FunctionArg::Wildcard => true,
                            _ => false,
                        }) =>
                {
                    aggregated = true;
                    match f.upper_name().as_str() {
                        "COUNT" | "COUNTIF" => Expr::Literal(Literal::int(0)),
                        "SUM" | "AVG" | "MIN" | "MAX" | "ANY_VALUE" | "LOGICAL_AND"
                        | "LOGICAL_OR" => Expr::null(),
                        _ => return,
                    }
                }
                other if is_constant(other) && !matches!(other, Expr::Parameter(_)) => {
                    other.clone()
                }
                _ => return,
            };
            out.push(SelectItem::Expr {
                expr: value,
                alias: alias.clone(),
            });
        }
        // without an aggregate the select returns no rows, not one
        if !aggregated {
            return;
        }
        s.projection = out;
        s.from.clear();
        s.where_clause = None;
        self.step("aggregates over no rows replaced by their value (0 for COUNT, NULL otherwise)");
    }

    /// In a filter (`WHERE`, `ON`, `HAVING`, `QUALIFY`) `x IS NOT NULL` is redundant next to a
    /// conjunct that is NULL or FALSE whenever `x` is NULL (a comparison, `IN` or `LIKE` with `x` as
    /// an operand): the row is dropped either way.
    fn drop_implied_not_null(&mut self, e: Expr) -> Expr {
        let parts = split_conjuncts(&e);
        if parts.len() < 2 {
            return e;
        }
        let keep: Vec<bool> = parts
            .iter()
            .enumerate()
            .map(|(i, p)| match p.unnested() {
                Expr::IsNull {
                    expr: x,
                    negated: true,
                } => !parts
                    .iter()
                    .enumerate()
                    .any(|(j, q)| j != i && rejects_null_operand(q, x)),
                _ => true,
            })
            .collect();
        if keep.iter().all(|k| *k) {
            return e;
        }
        self.step("IS NOT NULL dropped next to a predicate that rejects NULL");
        let kept: Vec<Expr> = parts
            .into_iter()
            .zip(keep)
            .filter_map(|(p, k)| k.then_some(p))
            .collect();
        and_all(kept).expect("a conjunct is kept")
    }

    fn norm_exprs(&mut self, es: Vec<Expr>) -> CResult<Vec<Expr>> {
        es.into_iter().map(|e| self.norm_expr(e)).collect()
    }

    // ---------------------------------------------------------------- joins

    fn left_to_inner_by_rejection(&mut self, s: &mut Select) {
        let Some(where_clause) = s.where_clause.clone() else {
            return;
        };
        for t in &mut s.from {
            if t.joins
                .iter()
                .any(|j| matches!(j.kind, JoinKind::Right | JoinKind::Full))
            {
                continue;
            }
            for j in &mut t.joins {
                if j.kind != JoinKind::Left {
                    continue;
                }
                let right = factor_aliases(&j.relation);
                if right.iter().any(|a| rejects_null_row(&where_clause, a)) {
                    j.kind = JoinKind::Inner;
                    self.step("LEFT JOIN to INNER JOIN (the WHERE clause rejects the NULL row)");
                }
            }
        }
    }

    fn table_of(&self, alias: &str) -> Option<(String, &'a crate::schema::TableSchema)> {
        let schema = self.opts.schema?;
        let key = self.aliases.get(alias)?.table.clone()?;
        let table = schema.tables.get(&key)?;
        Some((key, table))
    }

    fn table_of_ci(&self, alias: &str) -> Option<(String, &'a crate::schema::TableSchema)> {
        let schema = self.opts.schema?;
        let key = self.aliases.get(alias)?.table.clone()?;
        let (resolved, table) = crate::schema::resolve_table_ci(&schema.tables, &key)?;
        Some((resolved.clone(), table))
    }

    /// Pairs `(child alias, child column, parent column)` when `on` is a conjunction of
    /// equalities between preserved base columns and columns of `parent`.
    fn key_equalities(
        &self,
        on: &Expr,
        parent: &str,
        need: JoinNeed,
        facts: &mut Vec<String>,
    ) -> Option<Vec<(String, String, String)>> {
        let mut pairs = Vec::new();
        for c in split_conjuncts(on) {
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = &c
            else {
                return None;
            };
            let (l, r) = (
                column_parts(left.unnested())?,
                column_parts(right.unnested())?,
            );
            if l.len() != 2 || r.len() != 2 {
                return None;
            }
            let (child, parent_col, key, probe) = if r[0] == parent && l[0] != parent {
                (l, r[1].clone(), right, left)
            } else if l[0] == parent && r[0] != parent {
                (r, l[1].clone(), left, right)
            } else {
                return None;
            };
            facts.extend(self.join_comparison(key, probe, need)?);
            pairs.push((child[0].clone(), child[1].clone(), parent_col));
        }
        (!pairs.is_empty()).then_some(pairs)
    }

    fn foreign_key_match(
        &self,
        pairs: &[(String, String, String)],
        parent_alias: &str,
    ) -> Option<Vec<String>> {
        let child = &pairs[0].0;
        if pairs.iter().any(|p| p.0 != *child) {
            return None;
        }
        let (child_key, child_table) = self.table_of(child)?;
        let (parent_key, _) = self.table_of(parent_alias)?;
        let schema = self.opts.schema?;
        for fk in &child_table.foreign_keys {
            if schema.resolve_key(&fk.parent).as_deref() != Some(parent_key.as_str()) {
                continue;
            }
            if fk.columns.len() != pairs.len() || fk.parent_columns.len() != pairs.len() {
                continue;
            }
            // Consume each pair once. Repeated FK columns must not hide a
            // residual ON predicate that could reject the referenced row.
            let mut remaining: Vec<_> = pairs.iter().collect();
            let matches = fk.columns.iter().zip(&fk.parent_columns).all(|(c, p)| {
                let Some(i) = remaining.iter().position(|(_, cc, pc)| cc == c && pc == p) else {
                    return false;
                };
                remaining.swap_remove(i);
                true
            });
            if !matches || !fk.columns.iter().all(|c| child_table.is_not_null(c)) {
                continue;
            }
            let mut facts = vec![format!(
                "{child_key}({}) references {parent_key}({}) (declared foreign key)",
                fk.columns.join(", "),
                fk.parent_columns.join(", ")
            )];
            for c in &fk.columns {
                facts.push(format!("{child_key}.{c} is NOT NULL (declared)"));
            }
            return Some(facts);
        }
        None
    }

    fn left_to_inner_by_foreign_key(&mut self, s: &mut Select) {
        if self.opts.schema.is_none() {
            return;
        }
        for t in &mut s.from {
            let mut preserved = preserved_base(&t.relation);
            let mut changes = Vec::new();
            for (i, j) in t.joins.iter().enumerate() {
                let right = factor_aliases(&j.relation);
                if j.kind == JoinKind::Left && right.len() == 1 && is_base(&j.relation) {
                    if let JoinConstraint::On(on) = &j.constraint {
                        let mut types = Vec::new();
                        if let Some(pairs) =
                            self.key_equalities(on, &right[0], JoinNeed::Coverage, &mut types)
                        {
                            if preserved.contains(&pairs[0].0) {
                                if let Some(facts) = self.foreign_key_match(&pairs, &right[0]) {
                                    types.extend(facts);
                                    changes.push((i, types));
                                }
                            }
                        }
                    }
                }
                match j.kind {
                    JoinKind::Inner | JoinKind::Cross => {
                        preserved.extend(preserved_base(&j.relation))
                    }
                    JoinKind::Right | JoinKind::Full => preserved.clear(),
                    JoinKind::Left => {}
                }
            }
            for (i, facts) in changes {
                t.joins[i].kind = JoinKind::Inner;
                for f in facts {
                    self.assume(f);
                }
                self.step("LEFT JOIN to INNER JOIN (a declared foreign key guarantees a match)");
            }
        }
    }

    fn eliminate_joins(&mut self, s: &mut Select, order_by: &[OrderByExpr]) {
        if self.opts.schema.is_none() {
            return;
        }
        if s.projection
            .iter()
            .any(|i| matches!(i, SelectItem::Wildcard(_)))
        {
            return;
        }
        loop {
            let mut done = None;
            'outer: for (ti, t) in s.from.iter().enumerate() {
                let mut preserved = preserved_base(&t.relation);
                for (ji, j) in t.joins.iter().enumerate() {
                    let right = factor_aliases(&j.relation);
                    if right.len() == 1 && is_base(&j.relation) {
                        let b = &right[0];
                        if let JoinConstraint::On(on) = &j.constraint {
                            if let Some(facts) =
                                self.removable_join(s, ti, ji, j.kind, on, b, &preserved, order_by)
                            {
                                done = Some((ti, ji, facts, "join eliminated on a declared key"));
                                break 'outer;
                            }
                        }
                    }
                    if let (
                        JoinKind::Left,
                        false,
                        JoinConstraint::On(on),
                        TableFactor::Derived {
                            subquery,
                            alias: Some(alias),
                            sample: None,
                        },
                    ) = (j.kind, j.natural, &j.constraint, &j.relation)
                    {
                        if !read_without_join(s, ti, ji, &alias.value, order_by) {
                            if let Some(facts) =
                                self.unique_derived_lookup(subquery, &alias.value, on)
                            {
                                done = Some((ti, ji, facts, UNIQUE_DERIVED_STEP));
                                break 'outer;
                            }
                        }
                    }
                    match j.kind {
                        JoinKind::Inner | JoinKind::Cross => {
                            preserved.extend(preserved_base(&j.relation))
                        }
                        JoinKind::Right | JoinKind::Full => preserved.clear(),
                        JoinKind::Left => {}
                    }
                }
            }
            match done {
                Some((ti, ji, facts, step)) => {
                    s.from[ti].joins.remove(ji);
                    for f in facts {
                        self.assume(f);
                    }
                    self.step(step);
                }
                None => break,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn removable_join(
        &self,
        s: &Select,
        ti: usize,
        ji: usize,
        kind: JoinKind,
        on: &Expr,
        b: &str,
        preserved: &[String],
        order_by: &[OrderByExpr],
    ) -> Option<Vec<String>> {
        // b must not be read anywhere else
        if read_without_join(s, ti, ji, b, order_by) {
            return None;
        }
        let (b_key, b_table) = self.table_of(b)?;
        match kind {
            JoinKind::Left => {
                // at most one match: the ON pins every column of a unique key of b
                let mut pinned: Vec<String> = Vec::new();
                let mut facts = Vec::new();
                for c in split_conjuncts(on) {
                    if let Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Eq,
                        right,
                    } = &c
                    {
                        for (x, other) in [(left, right), (right, left)] {
                            if let Some(p) = column_parts(x.unnested()) {
                                if p.len() == 2 && p[0] == b && !reads_alias(other, b) {
                                    if let Some(types) =
                                        self.join_comparison(x, other, JoinNeed::Multiplicity)
                                    {
                                        facts.extend(types);
                                        pinned.push(p[1].clone());
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(key) = b_table.key_within(&pinned) {
                    facts.push(format!(
                        "({}) is unique in {b_key} (declared key)",
                        key.join(", ")
                    ));
                    return Some(facts);
                }
                // A key unique only within a scope: every matched row of b must be in scope, so
                // the ON applies each scope conjunct, verbatim up to canonical form, to b alone.
                // The `=` pins never match a NULL key, so SQL matching suffices as well.
                let own: HashSet<String> = split_conjuncts(on)
                    .iter()
                    .filter_map(|c| crate::fd::own_conjunct_text(c, b))
                    .collect();
                let scoped = b_table.scoped_unique_keys.iter().find(|k| {
                    k.columns.iter().all(|c| pinned.contains(c))
                        && k.scope.iter().all(|c| {
                            crate::fd::canonical_scope_text(c).is_some_and(|t| own.contains(&t))
                        })
                })?;
                facts.push(scoped.text(&b_key));
                Some(facts)
            }
            JoinKind::Inner => {
                let mut facts = Vec::new();
                let pairs = self.key_equalities(on, b, JoinNeed::Both, &mut facts)?;
                if !preserved.contains(&pairs[0].0) {
                    return None;
                }
                facts.extend(self.foreign_key_match(&pairs, b)?);
                let parent_cols: Vec<String> = pairs.iter().map(|p| p.2.clone()).collect();
                let key = b_table.key_within(&parent_cols)?;
                facts.push(format!(
                    "({}) is unique in {b_key} (declared key)",
                    key.join(", ")
                ));
                Some(facts)
            }
            _ => None,
        }
    }

    fn flatten_inner_joins(&mut self, s: &mut Select) -> CResult<()> {
        fn all_inner(t: &TableWithJoins) -> bool {
            t.joins
                .iter()
                .all(|j| matches!(j.kind, JoinKind::Inner | JoinKind::Cross) && !j.natural)
                && factor_inner(&t.relation)
                && t.joins.iter().all(|j| factor_inner(&j.relation))
        }
        fn factor_inner(f: &TableFactor) -> bool {
            match f {
                TableFactor::NestedJoin { table, alias: None } => all_inner(table),
                TableFactor::NestedJoin { .. } => false,
                _ => true,
            }
        }
        fn flatten(t: TableWithJoins, out: &mut Vec<TableWithJoins>, conds: &mut Vec<Expr>) {
            flatten_factor(t.relation, out, conds);
            for j in t.joins {
                flatten_factor(j.relation, out, conds);
                if let JoinConstraint::On(e) = j.constraint {
                    conds.extend(split_conjuncts(&e));
                }
            }
        }
        fn flatten_factor(f: TableFactor, out: &mut Vec<TableWithJoins>, conds: &mut Vec<Expr>) {
            match f {
                TableFactor::NestedJoin { table, .. } => flatten(*table, out, conds),
                other => out.push(TableWithJoins {
                    relation: other,
                    joins: Vec::new(),
                }),
            }
        }
        if s.from.is_empty() || !s.from.iter().all(all_inner) || is_flat(s) {
            return Ok(());
        }
        let mut out = Vec::new();
        let mut conds = Vec::new();
        for t in std::mem::take(&mut s.from) {
            flatten(t, &mut out, &mut conds);
        }
        s.from = out;
        if !conds.is_empty() {
            let mut all: Vec<Expr> = s.where_clause.take().into_iter().collect();
            all.extend(conds);
            s.where_clause = Some(self.norm_expr(and_all(all).expect("conjuncts"))?);
        }
        self.step("inner joins flattened (ON predicates moved to WHERE)");
        Ok(())
    }

    // --------------------------------------------------------- derived tables

    fn absorb_one(&mut self, s: &mut Select, order_by: &mut [OrderByExpr]) -> CResult<bool> {
        if !is_flat(s) {
            return Ok(false);
        }
        for i in 0..s.from.len() {
            let TableFactor::Derived {
                subquery,
                alias: Some(alias),
                sample: None,
            } = &s.from[i].relation
            else {
                continue;
            };
            let alias = alias.value.clone();
            let Some(inner) = mergeable(subquery).or_else(|| mergeable_joined(subquery)) else {
                continue;
            };
            // what each output column of the derived table is
            let star_source = match inner.projection.as_slice() {
                [SelectItem::Wildcard(o)] if o.except.is_empty() && o.replace.is_empty() => {
                    match inner.from.as_slice() {
                        [TableWithJoins {
                            relation: TableFactor::Table { alias: Some(a), .. },
                            joins,
                        }] if joins.is_empty() => Some(a.value.clone()),
                        _ => continue,
                    }
                }
                _ => None,
            };
            if star_source.is_none()
                && inner
                    .projection
                    .iter()
                    .any(|i| !matches!(i, SelectItem::Expr { alias: Some(_), .. }))
            {
                continue;
            }
            let columns: Vec<(String, Expr)> = inner
                .projection
                .iter()
                .filter_map(|i| match i {
                    SelectItem::Expr {
                        expr,
                        alias: Some(a),
                    } => Some((a.value.clone(), expr.clone())),
                    _ => None,
                })
                .collect();
            let mut names = HashSet::new();
            if columns.iter().any(|(n, _)| !names.insert(n.clone())) {
                continue;
            }
            // outer stars
            let mut projection = Vec::new();
            let mut ok = true;
            for item in &s.projection {
                match item {
                    SelectItem::Wildcard(o) => {
                        if s.from.len() != 1 || !o.except.is_empty() || !o.replace.is_empty() {
                            ok = false;
                            break;
                        }
                        if star_source.is_some() {
                            projection.push(item.clone());
                        } else {
                            for (n, e) in &columns {
                                projection.push(SelectItem::Expr {
                                    expr: e.clone(),
                                    alias: Some(Ident::new(n.clone())),
                                });
                            }
                        }
                    }
                    SelectItem::QualifiedWildcard { qualifier, options } => {
                        let Expr::Identifier(q) = qualifier else {
                            ok = false;
                            break;
                        };
                        if q.value != alias {
                            projection.push(item.clone());
                            continue;
                        }
                        if !options.except.is_empty() || !options.replace.is_empty() {
                            ok = false;
                            break;
                        }
                        match &star_source {
                            Some(src) => projection.push(SelectItem::QualifiedWildcard {
                                qualifier: Expr::Identifier(Ident::new(src.clone())),
                                options: options.clone(),
                            }),
                            None => {
                                for (n, e) in &columns {
                                    projection.push(SelectItem::Expr {
                                        expr: e.clone(),
                                        alias: Some(Ident::new(n.clone())),
                                    });
                                }
                            }
                        }
                    }
                    other => projection.push(other.clone()),
                }
            }
            if !ok {
                continue;
            }
            let mut candidate = s.clone();
            candidate.projection = projection;
            let replace = |parts: &[Ident]| -> Option<Expr> {
                let col = parts.get(1)?.value.clone();
                let base = match &star_source {
                    Some(src) => {
                        let mut p = vec![Ident::new(src.clone()), Ident::new(col)];
                        p.extend(parts[2..].iter().cloned());
                        return Some(Expr::CompoundIdentifier(p));
                    }
                    None => columns.iter().find(|(n, _)| *n == col)?.1.clone(),
                };
                let mut e = base;
                for field in &parts[2..] {
                    e = Expr::FieldAccess {
                        expr: Box::new(Expr::Nested(Box::new(e))),
                        field: field.clone(),
                    };
                }
                Some(e)
            };
            let mut failed = false;
            let mut rewrite = |e: &mut Expr| {
                walk_expr_mut(e, true, &mut |x| {
                    let hit = match x {
                        Expr::CompoundIdentifier(parts) if parts[0].value == alias => {
                            Some(parts.clone())
                        }
                        Expr::Identifier(id) if id.value == alias => {
                            failed = true;
                            None
                        }
                        _ => None,
                    };
                    if let Some(parts) = hit {
                        match replace(&parts) {
                            Some(new) => *x = new,
                            None => failed = true,
                        }
                    }
                });
            };
            for item in &mut candidate.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    rewrite(expr);
                }
            }
            for t in &mut candidate.from {
                if let TableFactor::Unnest { array, .. } = &mut t.relation {
                    rewrite(array);
                }
            }
            for e in candidate
                .where_clause
                .iter_mut()
                .chain(candidate.having.iter_mut())
                .chain(candidate.qualify.iter_mut())
            {
                rewrite(e);
            }
            if let Some(GroupBy::Items(items)) = &mut candidate.group_by {
                for item in items {
                    match item {
                        GroupByItem::Expr(e) => rewrite(e),
                        GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                            es.iter_mut().for_each(&mut rewrite)
                        }
                        _ => {}
                    }
                }
            }
            let mut new_order: Vec<OrderByExpr> = order_by.to_vec();
            for o in &mut new_order {
                rewrite(&mut o.expr);
            }
            if failed {
                continue;
            }
            let mut from = candidate.from[..i].to_vec();
            from.extend(inner.from.iter().cloned());
            from.extend(candidate.from[i + 1..].iter().cloned());
            candidate.from = from;
            let mut conds: Vec<Expr> = candidate.where_clause.take().into_iter().collect();
            conds.extend(inner.where_clause.clone());
            candidate.where_clause = match and_all(conds) {
                Some(e) => Some(self.norm_expr(e)?),
                None => None,
            };
            let mut projection = Vec::new();
            for item in std::mem::take(&mut candidate.projection) {
                projection.push(match item {
                    SelectItem::Expr { expr, alias } => SelectItem::Expr {
                        expr: self.norm_expr(expr)?,
                        alias,
                    },
                    other => other,
                });
            }
            candidate.projection = projection;
            for e in candidate
                .having
                .iter_mut()
                .chain(candidate.qualify.iter_mut())
            {
                *e = self.norm_expr(e.clone())?;
            }
            for (slot, new) in order_by.iter_mut().zip(new_order) {
                *slot = new;
            }
            *s = candidate;
            self.aliases.remove(&alias);
            self.step("derived table merged into the query reading it");
            return Ok(true);
        }
        Ok(false)
    }

    /// Replace every read of the derived table `alias` by the expression its column stands for.
    /// `false` when some read could not be replaced (a bare `alias`, an unknown column).
    fn replace_alias_reads(
        s: &mut Select,
        order_by: &mut [OrderByExpr],
        alias: &str,
        columns: &dyn Fn(&str) -> Option<Expr>,
    ) -> bool {
        let mut failed = false;
        let mut rewrite = |e: &mut Expr| {
            walk_expr_mut(e, true, &mut |x| {
                let hit = match x {
                    Expr::CompoundIdentifier(parts) if parts[0].value == alias => {
                        Some(parts.clone())
                    }
                    Expr::Identifier(id) if id.value == alias => {
                        failed = true;
                        None
                    }
                    _ => None,
                };
                if let Some(parts) = hit {
                    match (parts.len() == 2)
                        .then(|| columns(&parts[1].value))
                        .flatten()
                    {
                        Some(new) => *x = new,
                        None => failed = true,
                    }
                }
            });
        };
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                rewrite(expr);
            }
        }
        for e in s
            .where_clause
            .iter_mut()
            .chain(s.having.iter_mut())
            .chain(s.qualify.iter_mut())
        {
            rewrite(e);
        }
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            for item in items {
                match item {
                    GroupByItem::Expr(e) => rewrite(e),
                    GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                        es.iter_mut().for_each(&mut rewrite)
                    }
                    _ => {}
                }
            }
        }
        for o in order_by.iter_mut() {
            rewrite(&mut o.expr);
        }
        for t in &mut s.from {
            if let TableFactor::Unnest { array, .. } = &mut t.relation {
                rewrite(array);
            }
            for j in &mut t.joins {
                if let TableFactor::Unnest { array, .. } = &mut j.relation {
                    rewrite(array);
                }
                if let JoinConstraint::On(e) = &mut j.constraint {
                    rewrite(e);
                }
            }
        }
        !failed
    }

    /// Merge a derived table that is an operand of a join chain into the chain:
    ///
    /// * the null-supplied side of a `LEFT JOIN` when it is a filtered projection of one table
    ///   (`LEFT JOIN (SELECT a, b FROM t WHERE p) AS d ON c` is `LEFT JOIN t ON c AND p`: a row
    ///   of `t` that fails `p` matches nothing, as in the derived table). Its columns must be
    ///   plain columns, so an unmatched row still reads NULL;
    /// * the first (preserved) operand of a chain of inner and left joins when it is a select
    ///   of one table: its filter moves to `WHERE` and its expressions replace its columns.
    fn absorb_join_operand(&mut self, s: &mut Select, order_by: &mut [OrderByExpr]) -> bool {
        // A wildcard can observe the operand's column set and order. A named window can
        // reference its alias outside the expressions rewritten by replace_alias_reads.
        if !s.window.is_empty()
            || s.projection
                .iter()
                .any(|i| !matches!(i, SelectItem::Expr { .. }))
        {
            return false;
        }
        for ti in 0..s.from.len() {
            let chain = &s.from[ti];
            if chain.joins.is_empty()
                || chain.joins.iter().any(|j| {
                    j.natural
                        || matches!(j.constraint, JoinConstraint::Using(_))
                        || !matches!(j.kind, JoinKind::Inner | JoinKind::Left)
                })
            {
                continue;
            }
            // position 0 is the first relation, k + 1 the k-th join's
            for pos in 0..=chain.joins.len() {
                let factor = if pos == 0 {
                    &chain.relation
                } else {
                    &chain.joins[pos - 1].relation
                };
                let TableFactor::Derived {
                    subquery,
                    alias: Some(alias),
                    sample: None,
                } = factor
                else {
                    continue;
                };
                let alias = alias.value.clone();
                let Some(inner) = mergeable(subquery) else {
                    continue;
                };
                if inner.from.len() != 1
                    || !inner.from[0].joins.is_empty()
                    || !matches!(
                        inner.from[0].relation,
                        TableFactor::Table { .. } | TableFactor::Derived { .. }
                    )
                {
                    continue;
                }
                let preserved = pos == 0;
                if !preserved && chain.joins[pos - 1].kind != JoinKind::Left {
                    continue;
                }
                let mut columns: HashMap<String, Expr> = HashMap::new();
                let mut ok = true;
                for item in &inner.projection {
                    match item {
                        SelectItem::Expr {
                            expr,
                            alias: Some(a),
                        } => {
                            let plain = matches!(expr.unnested(), Expr::CompoundIdentifier(p) if p.len() == 2);
                            if (!preserved && !plain)
                                || columns.insert(a.value.clone(), expr.clone()).is_some()
                            {
                                ok = false;
                            }
                        }
                        _ => ok = false,
                    }
                }
                let filter = inner.where_clause.clone();
                if !ok
                    || filter.as_ref().is_some_and(crate::util::contains_subquery)
                    || (!preserved
                        && columns.values().any(|c| {
                            // the filter and the columns read the inner table only (it is one table)
                            !matches!(c.unnested(), Expr::CompoundIdentifier(_))
                        }))
                {
                    continue;
                }
                let table = inner.from[0].relation.clone();
                let mut candidate = s.clone();
                let mut new_order = order_by.to_vec();
                if !Self::replace_alias_reads(&mut candidate, &mut new_order, &alias, &|c| {
                    columns.get(c).cloned()
                }) {
                    continue;
                }
                {
                    let chain = &mut candidate.from[ti];
                    if preserved {
                        chain.relation = table;
                        if let Some(f) = filter {
                            let mut all: Vec<Expr> =
                                candidate.where_clause.take().into_iter().collect();
                            all.push(f);
                            candidate.where_clause = and_all(all);
                        }
                    } else {
                        let j = &mut chain.joins[pos - 1];
                        j.relation = table;
                        if let Some(f) = filter {
                            j.constraint =
                                match std::mem::replace(&mut j.constraint, JoinConstraint::None) {
                                    JoinConstraint::On(on) => {
                                        JoinConstraint::On(Expr::binary(on, BinaryOperator::And, f))
                                    }
                                    _ => JoinConstraint::On(f),
                                };
                        }
                    }
                }
                // the rewritten expressions are normalized again by the caller's loop
                for item in &mut candidate.projection {
                    if let SelectItem::Expr { expr, .. } = item {
                        match self.norm_expr(expr.clone()) {
                            Ok(e) => *expr = e,
                            Err(_) => return false,
                        }
                    }
                }
                for e in candidate
                    .where_clause
                    .iter_mut()
                    .chain(candidate.having.iter_mut())
                    .chain(candidate.qualify.iter_mut())
                {
                    match self.norm_expr(e.clone()) {
                        Ok(x) => *e = x,
                        Err(_) => return false,
                    }
                }
                for t in &mut candidate.from {
                    for j in &mut t.joins {
                        if let JoinConstraint::On(e) = &mut j.constraint {
                            match self.norm_expr(e.clone()) {
                                Ok(x) => *e = x,
                                Err(_) => return false,
                            }
                        }
                    }
                }
                for (slot, new) in order_by.iter_mut().zip(new_order) {
                    *slot = new;
                }
                *s = candidate;
                self.aliases.remove(&alias);
                self.step("derived table merged into a join chain");
                return true;
            }
        }
        false
    }

    // ----------------------------------------------------- grouping and DISTINCT

    fn group_by_and_distinct(&mut self, s: &mut Select) {
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            if items.iter().all(|i| matches!(i, GroupByItem::Expr(_))) {
                let mut keys: Vec<Expr> = Vec::new();
                for item in items.iter() {
                    if let GroupByItem::Expr(e) = item {
                        if !keys.contains(e) {
                            keys.push(e.clone());
                        }
                    }
                }
                keys.sort_by_cached_key(|e| sort_key_text(&expr_to_sql(e)));
                *items = keys.iter().cloned().map(GroupByItem::Expr).collect();
                let projected: Option<Vec<Expr>> = s
                    .projection
                    .iter()
                    .map(|i| match i {
                        SelectItem::Expr { expr, .. } => Some(expr.clone()),
                        _ => None,
                    })
                    .collect();
                if let Some(projected) = projected {
                    let plain = !projected
                        .iter()
                        .any(|e| contains_aggregate(e) || contains_window(e))
                        && s.having.is_none()
                        && s.qualify.is_none();
                    let covers = keys.iter().all(|k| projected.contains(k));
                    let within = projected.iter().all(|p| keys.contains(p));
                    if plain && covers && within && !keys.is_empty() {
                        s.group_by = None;
                        s.distinct = true;
                        self.step("GROUP BY without aggregates to SELECT DISTINCT");
                    } else if s.distinct && covers {
                        s.distinct = false;
                        self.step("DISTINCT over every GROUP BY key removed");
                    }
                }
            }
        } else if s.group_by.is_none()
            && s.distinct
            && s.projection.iter().all(|i| matches!(i, SelectItem::Expr { expr, .. } if contains_aggregate(expr) && !contains_window(expr)))
            && !s.projection.is_empty()
        {
            s.distinct = false;
            self.step("DISTINCT over a one-row aggregate removed");
        }
        // DISTINCT over a declared key of the only table
        if s.distinct && s.group_by.is_none() && s.from.len() == 1 && s.from[0].joins.is_empty() {
            if let TableFactor::Table { alias: Some(a), .. } = &s.from[0].relation {
                let alias = a.value.clone();
                let projected: Vec<String> = s
                    .projection
                    .iter()
                    .filter_map(|i| match i {
                        SelectItem::Expr { expr, .. } => match column_parts(expr.unnested()) {
                            Some(p) if p.len() == 2 && p[0] == alias => Some(p[1].clone()),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                let simple = s
                    .projection
                    .iter()
                    .all(|i| matches!(i, SelectItem::Expr { expr, .. } if !contains_aggregate(expr) && !contains_window(expr)));
                if simple {
                    if let Some((key_name, table)) = self.table_of(&alias) {
                        // DISTINCT groups under the column's collation or float classes, which
                        // a declared key does not bound (F-01). Each key column is exact (its
                        // declared type groups by value identity), assumed (no type says: the
                        // proof records and discloses that it compares by exact value) or
                        // inexact (FLOAT64, a non-binary collation: the key is not used).
                        // A key with only exact columns is preferred.
                        let classify = |key: &Vec<String>| -> Option<(Vec<String>, bool)> {
                            let mut premises = Vec::new();
                            let mut assumed = false;
                            for c in key {
                                match crate::schema::key_comparison(
                                    &format!("{key_name}.{c}"),
                                    table.type_of(c),
                                ) {
                                    KeyComparison::Exact(p) => premises.push(p),
                                    KeyComparison::Assumed(p) => {
                                        assumed = true;
                                        premises.push(p);
                                    }
                                    KeyComparison::Inexact => return None,
                                }
                            }
                            Some((premises, assumed))
                        };
                        let candidates: Vec<(Vec<String>, Vec<String>, bool)> = table
                            .unique_keys
                            .iter()
                            .filter(|key| key.iter().all(|k| projected.contains(k)))
                            .filter_map(|key| {
                                classify(key).map(|(p, assumed)| (key.clone(), p, assumed))
                            })
                            .collect();
                        let found = candidates
                            .iter()
                            .find(|c| !c.2)
                            .or(candidates.first())
                            .map(|(key, premises, _)| (key.clone(), premises.clone()));
                        if let Some((key, types)) = found {
                            s.distinct = false;
                            self.assume(format!(
                                "({}) is unique in {key_name} (declared key)",
                                key.join(", ")
                            ));
                            for t in types {
                                self.assume(t);
                            }
                            self.step("DISTINCT over a declared key removed");
                        }
                    }
                }
            }
        }
    }

    fn count_not_null(&mut self, s: &mut Select) {
        if self.opts.schema.is_none() {
            return;
        }
        let nullable = null_supplied(s);
        let mut known: HashMap<(String, String), String> = HashMap::new();
        for alias in select_aliases(s) {
            if nullable.contains(&alias) {
                continue;
            }
            if let Some((key, table)) = self.table_of(&alias) {
                for c in &table.not_null {
                    known.insert(
                        (alias.clone(), c.clone()),
                        format!("{key}.{c} is NOT NULL (declared)"),
                    );
                }
            }
        }
        if known.is_empty() {
            return;
        }
        let mut facts: Vec<String> = Vec::new();
        let mut visit = |e: &mut Expr| {
            walk_expr_mut(e, false, &mut |x| {
                let Expr::Function(f) = x else { return };
                if f.upper_name() != "COUNT" || f.distinct || f.over.is_some() || f.args.len() != 1
                {
                    return;
                }
                let Some(FunctionArg::Expr(arg)) = f.args.first() else {
                    return;
                };
                let Some(parts) = column_parts(arg.unnested()) else {
                    return;
                };
                if parts.len() != 2 {
                    return;
                }
                if let Some(fact) = known.get(&(parts[0].clone(), parts[1].clone())) {
                    facts.push(fact.clone());
                    f.args = vec![FunctionArg::Wildcard];
                }
            });
        };
        for item in &mut s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                visit(expr);
            }
        }
        if let Some(h) = &mut s.having {
            visit(h);
        }
        if !facts.is_empty() {
            for f in facts {
                self.assume(f);
            }
            self.step("COUNT(column) to COUNT(*) on a declared NOT NULL column");
        }
    }

    // ----------------------------------------------------------- expressions

    fn norm_expr(&mut self, e: Expr) -> CResult<Expr> {
        if crate::work::tick() {
            return unsupported("the time limit was reached");
        }
        Ok(match e {
            Expr::Nested(inner) => return self.norm_expr(*inner),
            Expr::Identifier(id) => Expr::Identifier(id),
            Expr::Literal(lit) => Expr::Literal(norm_literal(lit)),
            Expr::Subquery(q) => Expr::Subquery(Box::new(self.norm_query(*q, Pos::Scalar)?)),
            Expr::Exists(q) => {
                let q = self.norm_query(*q, Pos::Exists)?;
                if provably_empty(&q) {
                    self.step("EXISTS over a provably empty query is FALSE");
                    return Ok(bool_lit(false));
                }
                Expr::Exists(Box::new(q))
            }
            Expr::ArraySubquery(q) => {
                Expr::ArraySubquery(Box::new(self.norm_query(*q, Pos::Array)?))
            }
            Expr::InUnnest {
                expr,
                array,
                negated,
            } => {
                let x = self.norm_expr(*expr)?;
                let array = self.norm_expr(*array)?;
                return self.membership(x, array, negated);
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated,
            } => {
                let x = self.norm_expr(*expr)?;
                let q = self.norm_query(*subquery, Pos::InSubquery)?;
                if let Some(array) = unnest::projected_elements(&q) {
                    return self.membership(x, array, negated);
                }
                // x IN (no rows) is FALSE and x NOT IN (no rows) is TRUE, even for a NULL x
                if provably_empty(&q) && cannot_fail(&x) {
                    self.step("IN over a provably empty query is FALSE");
                    return Ok(bool_lit(negated));
                }
                Expr::InSubquery {
                    expr: Box::new(x),
                    subquery: Box::new(q),
                    negated,
                }
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                // Preserve shared coercion and collation unless both bounds
                // give the same comparison domain in isolation.
                if !self.can_prune_results([low.as_ref(), high.as_ref()].into_iter()) {
                    return Ok(Expr::Between {
                        expr: Box::new(self.norm_expr(*expr)?),
                        negated,
                        low: Box::new(self.norm_expr(*low)?),
                        high: Box::new(self.norm_expr(*high)?),
                    });
                }
                let x = *expr;
                let range = Expr::binary(
                    Expr::binary(x.clone(), BinaryOperator::GtEq, *low),
                    BinaryOperator::And,
                    Expr::binary(x, BinaryOperator::LtEq, *high),
                );
                self.step("BETWEEN to a range");
                let e = if negated {
                    Expr::UnaryOp {
                        op: UnaryOperator::Not,
                        expr: Box::new(range),
                    }
                } else {
                    range
                };
                return self.norm_expr(e);
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let x = self.norm_expr(*expr)?;
                let mut items: Vec<Expr> = Vec::new();
                for item in list {
                    let item = self.norm_expr(item)?;
                    if !items.contains(&item) {
                        items.push(item);
                    }
                }
                items.sort_by_cached_key(|e| sort_key_text(&expr_to_sql(e)));
                if items.len() == 1 {
                    self.step("IN with one value to =");
                    let op = if negated {
                        BinaryOperator::NotEq
                    } else {
                        BinaryOperator::Eq
                    };
                    return self.norm_expr(Expr::binary(x, op, items.pop().expect("item")));
                }
                Expr::InList {
                    expr: Box::new(x),
                    list: items,
                    negated,
                }
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => {
                let inner = self.norm_expr(*expr)?;
                self.push_not(inner)?
            }
            Expr::UnaryOp {
                op: UnaryOperator::Plus,
                expr,
            } if matches!(
                expr.unnested(),
                Expr::Literal(Literal::Int(_) | Literal::Float(_))
            ) =>
            {
                self.norm_expr(*expr)?
            }
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } if self.opts.exact_arithmetic => {
                let x = self.norm_expr(*expr)?;
                let negated = Expr::UnaryOp {
                    op: UnaryOperator::Minus,
                    expr: Box::new(x),
                };
                self.exact_normalize(&negated).unwrap_or(negated)
            }
            Expr::BinaryOp { left, op, right }
                if matches!(op, BinaryOperator::And | BinaryOperator::Or) =>
            {
                let l = self.norm_expr(*left)?;
                let r = self.norm_expr(*right)?;
                self.norm_logic(op, vec![l, r])
            }
            Expr::BinaryOp { left, op, right } => {
                let l = self.norm_expr(*left)?;
                let r = self.norm_expr(*right)?;
                self.norm_binary(l, op, r)
            }
            Expr::IsNull { expr, negated } => {
                let x = self.norm_expr(*expr)?;
                if is_non_null_literal(&x) {
                    bool_lit(negated)
                } else if is_null_lit(&x) {
                    bool_lit(!negated)
                } else {
                    Expr::IsNull {
                        expr: Box::new(x),
                        negated,
                    }
                }
            }
            Expr::Function(f) => self.norm_function(*f)?,
            Expr::Case {
                operand,
                branches,
                else_result,
            } => self.norm_case(operand, branches, else_result)?,
            mut other => {
                let mut failure = None;
                for child in other.children_mut() {
                    let taken = std::mem::replace(child, Expr::Default);
                    match self.norm_expr(taken) {
                        Ok(n) => *child = n,
                        Err(e) => {
                            failure = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = failure {
                    return Err(e);
                }
                if let Expr::LikeQuantified {
                    patterns: LikePatterns::Subquery(q),
                    ..
                } = &mut other
                {
                    let taken =
                        std::mem::replace(q.as_mut(), Query::from_body(SetExpr::From(Vec::new())));
                    **q = self.norm_query(taken, Pos::InSubquery)?;
                }
                other
            }
        })
    }

    fn push_not(&mut self, e: Expr) -> CResult<Expr> {
        Ok(match e {
            Expr::Literal(Literal::Bool(b)) => bool_lit(!b),
            Expr::Literal(Literal::Null) => Expr::null(),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => {
                self.step("double negation removed");
                *expr
            }
            Expr::BinaryOp { left, op, right }
                if matches!(op, BinaryOperator::And | BinaryOperator::Or) =>
            {
                self.step("NOT pushed through AND/OR (De Morgan)");
                let parts = if op == BinaryOperator::And {
                    split_conjuncts(&Expr::BinaryOp { left, op, right })
                } else {
                    crate::util::split_disjuncts(&Expr::BinaryOp { left, op, right })
                };
                let mut negated = Vec::new();
                for p in parts {
                    negated.push(self.push_not(p)?);
                }
                let dual = if op == BinaryOperator::And {
                    BinaryOperator::Or
                } else {
                    BinaryOperator::And
                };
                self.norm_logic(dual, negated)
            }
            Expr::BinaryOp { left, op, right } if is_comparison(op) => {
                // NaN makes both ordered comparisons FALSE. Keep the NOT unless
                // both operands are ordered, and record only facts we actually use.
                if !matches!(op, BinaryOperator::Eq | BinaryOperator::NotEq) {
                    let (Some(l), Some(r)) = (self.nan_free(&left), self.nan_free(&right)) else {
                        return Ok(Expr::UnaryOp {
                            op: UnaryOperator::Not,
                            expr: Box::new(Expr::BinaryOp { left, op, right }),
                        });
                    };
                    for fact in [l, r].into_iter().flatten() {
                        self.assume(fact);
                    }
                }
                let flipped = match op {
                    BinaryOperator::Eq => BinaryOperator::NotEq,
                    BinaryOperator::NotEq => BinaryOperator::Eq,
                    BinaryOperator::Lt => BinaryOperator::GtEq,
                    BinaryOperator::LtEq => BinaryOperator::Gt,
                    BinaryOperator::Gt => BinaryOperator::LtEq,
                    _ => BinaryOperator::Lt,
                };
                self.step("NOT of a comparison to the opposite comparison");
                self.norm_binary(*left, flipped, *right)
            }
            Expr::IsNull { expr, negated } => Expr::IsNull {
                expr,
                negated: !negated,
            },
            Expr::IsBool {
                expr,
                value,
                negated,
            } => Expr::IsBool {
                expr,
                value,
                negated: !negated,
            },
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => Expr::IsDistinctFrom {
                left,
                right,
                negated: !negated,
            },
            Expr::InList {
                expr,
                list,
                negated,
            } => Expr::InList {
                expr,
                list,
                negated: !negated,
            },
            Expr::InUnnest {
                expr,
                array,
                negated,
            } => Expr::InUnnest {
                expr,
                array,
                negated: !negated,
            },
            Expr::Like {
                expr,
                negated,
                pattern,
            } => Expr::Like {
                expr,
                negated: !negated,
                pattern,
            },
            other => Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: Box::new(other),
            },
        })
    }

    fn norm_logic(&mut self, op: BinaryOperator, items: Vec<Expr>) -> Expr {
        let and = op == BinaryOperator::And;
        let mut flat = Vec::new();
        for item in items {
            let parts = if and {
                split_conjuncts(&item)
            } else {
                crate::util::split_disjuncts(&item)
            };
            flat.extend(parts);
        }
        let mut out: Vec<Expr> = Vec::new();
        for item in flat {
            if (and && is_true_lit(&item)) || (!and && is_false_lit(&item)) {
                self.step("TRUE/FALSE absorbed");
                continue;
            }
            if (and && is_false_lit(&item)) || (!and && is_true_lit(&item)) {
                self.step("TRUE/FALSE absorbed");
                return item;
            }
            if out.contains(&item) {
                self.step("duplicate AND/OR operands removed");
                continue;
            }
            out.push(item);
        }
        if out.is_empty() {
            return bool_lit(and);
        }
        out.sort_by_cached_key(|e| sort_key_text(&expr_to_sql(e)));
        crate::util::join_with(out, op).expect("operands")
    }

    fn norm_binary(&mut self, l: Expr, op: BinaryOperator, r: Expr) -> Expr {
        if is_comparison(op) {
            if let Some(b) = fold_comparison(&l, op, &r) {
                return b;
            }
            if (is_null_lit(&l) && cannot_fail(&r)) || (is_null_lit(&r) && cannot_fail(&l)) {
                return Expr::null();
            }
            let swap = if is_constant(&l) && !is_constant(&r) {
                true
            } else if is_constant(&l) == is_constant(&r) {
                sort_key_text(&expr_to_sql(&l)) > sort_key_text(&expr_to_sql(&r))
            } else {
                false
            };
            if swap {
                self.step("comparison operands oriented");
                return Expr::binary(r, mirror(op), l);
            }
            return Expr::binary(l, op, r);
        }
        if matches!(
            op,
            BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply
        ) {
            if let Some(e) = self.exact_normalize(&Expr::binary(l.clone(), op, r.clone())) {
                return e;
            }
        }
        if let Some(folded) = fold_arithmetic(&l, op, &r) {
            self.step("constants folded");
            return folded;
        }
        if let Some(e) = self.reassociate_offsets(&l, op, &r) {
            self.step("constant offsets of a declared exact column combined");
            return e;
        }
        // `c + x` is `x + c` and `c * x` is `x * c` in every numeric type
        if matches!(op, BinaryOperator::Plus | BinaryOperator::Multiply)
            && is_number_literal(&l)
            && !is_constant(&r)
        {
            self.step("numeric literal moved to the right of a commutative operator");
            return Expr::binary(r, op, l);
        }
        Expr::binary(l, op, r)
    }

    /// Why `e` can never evaluate to a FLOAT64 NaN: `Some(None)` for a literal (GoogleSQL has no
    /// NaN literal) or a base-table column whose declared type has no NaN, `Some(Some(fact))`
    /// for a column declared free of NaN (recorded when a step uses it), `None` when `e` may be
    /// NaN.
    fn nan_free(&self, e: &Expr) -> Option<Option<String>> {
        match e.unnested() {
            Expr::Literal(_) => Some(None),
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                let (key, table) = self.table_of(&parts[0].value)?;
                let column = parts[1].value.to_lowercase();
                if table
                    .base_type_of(&column)
                    .is_some_and(|t| crate::schema::type_excludes_nan(&t))
                {
                    return Some(None);
                }
                table
                    .is_not_nan(&column)
                    .then(|| Some(crate::schema::not_nan_fact(&key, &column)))
            }
            _ => None,
        }
    }

    /// How a column reference reads under `--exact-arithmetic`: a declared INT64, NUMERIC or
    /// BIGNUMERIC column is exact, a column declared anything else is not, and one without a
    /// declared type is assumed to be.
    fn exact_class_of_column(&self, e: &Expr) -> crate::exact::Class {
        use crate::exact::Class;
        if let Expr::CompoundIdentifier(parts) = e {
            if parts.len() == 2 {
                if let Some((_, table)) = self.table_of(&parts[0].value) {
                    if let Some(t) = table.base_type_of(&parts[1].value.to_lowercase()) {
                        return if matches!(t.as_str(), "INT64" | "NUMERIC" | "BIGNUMERIC") {
                            Class::Exact
                        } else {
                            Class::Reject
                        };
                    }
                }
            }
        }
        Class::Assumed
    }

    /// The exact-arithmetic normal form of `+`, `-`, `*` and unary `-` tree `e` (`None` when the
    /// option is off or an operand is not visibly an exact number).
    fn exact_normalize(&mut self, e: &Expr) -> Option<Expr> {
        if !self.opts.exact_arithmetic {
            return None;
        }
        let out = {
            let column = |x: &Expr| self.exact_class_of_column(x);
            crate::exact::normalize(e, &column)?
        };
        if out.expr != *e {
            self.step("sums, differences and products normalized as exact polynomials");
            self.assume(crate::exact::FIXED_POINT_ASSUMPTION);
            if out.assumed {
                self.assume(crate::exact::OPERAND_ASSUMPTION);
            }
            if out.reordered {
                self.assume(crate::exact::ORDER_ASSUMPTION);
            }
        }
        Some(out.expr)
    }

    /// The declared exact numeric type (`INT64`, `NUMERIC`, `BIGNUMERIC`) of a base-table column
    /// read as `alias.column`, with the fact it rests on.
    fn exact_column(&self, e: &Expr) -> Option<String> {
        let Expr::CompoundIdentifier(parts) = e.unnested() else {
            return None;
        };
        if parts.len() != 2 {
            return None;
        }
        let (key, table) = self.table_of(&parts[0].value)?;
        let column = parts[1].value.to_lowercase();
        match table.base_type_of(&column).as_deref() {
            Some(t @ ("INT64" | "NUMERIC" | "BIGNUMERIC")) => {
                Some(format!("{key}.{column} holds {t} values (declared type)"))
            }
            _ => None,
        }
    }

    /// `(x + k1) + k2` as `x + (k1 + k2)` for an exact column `x` and integer constants of one
    /// sign: the partial sum moves monotonically, so the combined sum overflows exactly when the
    /// original does. Constants of opposite signs (`x + 5 - 3`) are left alone, since the
    /// intermediate value can overflow where the final one does not, and FLOAT64 sums round.
    fn reassociate_offsets(&mut self, l: &Expr, op: BinaryOperator, r: &Expr) -> Option<Expr> {
        let (base, k) = match op {
            BinaryOperator::Plus => match (int_value(l), int_value(r)) {
                (_, Some(c)) => (l, c),
                (Some(c), _) => (r, c),
                _ => return None,
            },
            BinaryOperator::Minus => (l, int_value(r)?.checked_neg()?),
            _ => return None,
        };
        let (x, k0) = match base.unnested() {
            Expr::BinaryOp {
                left,
                op: inner @ (BinaryOperator::Plus | BinaryOperator::Minus),
                right,
            } => {
                let c = int_value(right)?;
                let c = if *inner == BinaryOperator::Plus {
                    c
                } else {
                    c.checked_neg()?
                };
                (&**left, c)
            }
            other => (other, 0),
        };
        let fact = self.exact_column(x)?;
        if k0 != 0 && k != 0 && (k0 < 0) != (k < 0) {
            return None;
        }
        let total = k0.checked_add(k)?;
        if total == i64::MIN {
            return None;
        }
        self.assume(fact);
        Some(match total {
            0 => x.clone(),
            t if t > 0 => Expr::binary(x.clone(), BinaryOperator::Plus, int_expr(t)),
            t => Expr::binary(x.clone(), BinaryOperator::Minus, int_expr(-t)),
        })
    }

    fn norm_function(&mut self, f: Function) -> CResult<Expr> {
        let mut f = f;
        let upper = f.upper_name();
        // Unknown names can denote case-sensitive routines, even without a dataset.
        let builtin = matches!(f.name.0.as_slice(), [name]
            if !name.quoted && kumosql_sql::formatting::is_builtin_function(&name.value));
        if builtin {
            f.name = ObjectName(
                f.name
                    .0
                    .iter()
                    .map(|p| Ident::new(p.value.to_ascii_uppercase()))
                    .collect(),
            );
        }
        f.no_parens = false;
        let mut args = Vec::new();
        for a in std::mem::take(&mut f.args) {
            args.push(match a {
                FunctionArg::Expr(e) => FunctionArg::Expr(self.norm_expr(e)?),
                other => other,
            });
        }
        f.args = args;
        if let Some(h) = f.having.take() {
            f.having = Some(HavingBound {
                max: h.max,
                expr: Box::new(self.norm_expr(*h.expr)?),
            });
        }
        let mut order = Vec::new();
        for o in std::mem::take(&mut f.order_by) {
            order.push(OrderByExpr {
                expr: self.norm_expr(o.expr)?,
                ..o
            });
        }
        f.order_by = order;
        if let Some(WindowType::Spec(spec)) = f.over.take() {
            let mut partition: Vec<Expr> = Vec::new();
            for e in spec.partition_by {
                let e = self.norm_expr(e)?;
                if !partition.contains(&e) {
                    partition.push(e);
                }
            }
            partition.sort_by_cached_key(|e| sort_key_text(&expr_to_sql(e)));
            let mut order = Vec::new();
            for o in spec.order_by {
                order.push(OrderByExpr {
                    expr: self.norm_expr(o.expr)?,
                    ..o
                });
            }
            f.over = Some(WindowType::Spec(WindowSpec {
                base: spec.base,
                partition_by: partition,
                order_by: order,
                frame: spec.frame,
            }));
        }
        let plain = f.over.is_none()
            && !f.distinct
            && f.order_by.is_empty()
            && f.having.is_none()
            && f.limit.is_none()
            && f.null_treatment.is_none();
        let exprs: Option<Vec<Expr>> = f
            .args
            .iter()
            .map(|a| match a {
                FunctionArg::Expr(e) => Some(e.clone()),
                _ => None,
            })
            .collect();
        match (upper.as_str(), exprs) {
            ("IF", Some(mut a)) if plain && a.len() == 3 => {
                let e = a.pop().expect("else");
                let t = a.pop().expect("then");
                let c = a.pop().expect("cond");
                self.step("IF to CASE");
                return self.norm_case(
                    None,
                    vec![CaseWhen {
                        condition: c,
                        result: t,
                    }],
                    Some(Box::new(e)),
                );
            }
            ("IFNULL", Some(a)) if plain && a.len() == 2 => {
                self.step("IFNULL to COALESCE");
                return self.norm_coalesce(a);
            }
            ("COALESCE", Some(a)) if plain && !a.is_empty() => return self.norm_coalesce(a),
            ("COUNT", Some(a))
                if f.over.is_none()
                    && !f.distinct
                    && a.len() == 1
                    && is_non_null_literal(&a[0]) =>
            {
                f.args = vec![FunctionArg::Wildcard];
                self.step("COUNT(literal) to COUNT(*)");
            }
            _ => {}
        }
        Ok(Expr::Function(Box::new(f)))
    }

    fn can_prune_results<'b>(&mut self, results: impl Iterator<Item = &'b Expr> + Clone) -> bool {
        let mut facts = Vec::new();
        let safe = crate::util::unchanged_branches(results, |e| {
            let Expr::CompoundIdentifier(parts) = e else {
                return false;
            };
            let [alias, column] = parts.as_slice() else {
                return false;
            };
            let Some((key, table)) = self.table_of(&alias.value) else {
                return false;
            };
            if table.base_type_of(&column.value).as_deref() != Some("INT64") {
                return false;
            }
            facts.push(format!(
                "{key}.{} holds INT64 values (declared type)",
                column.value
            ));
            true
        });
        if safe {
            for fact in facts {
                self.assume(fact);
            }
        }
        safe
    }

    fn norm_coalesce(&mut self, args: Vec<Expr>) -> CResult<Expr> {
        // Keep nested calls intact: each has its own coercion boundary.
        let prune = args.iter().rev().skip(1).any(is_non_null_literal)
            && self.can_prune_results(args.iter());
        let mut out: Vec<Expr> = Vec::new();
        for a in args {
            if out.contains(&a) || is_null_lit(&a) {
                self.step("COALESCE arguments deduplicated");
                continue;
            }
            let stop = prune && is_non_null_literal(&a);
            out.push(a);
            if stop {
                break;
            }
        }
        if out.is_empty() {
            return Ok(Expr::null());
        }
        if out.len() == 1 {
            return Ok(out.pop().expect("one"));
        }
        let mut f = Function::new("COALESCE", out);
        f.name = ObjectName::new(["COALESCE"]);
        Ok(Expr::Function(Box::new(f)))
    }

    fn norm_case(
        &mut self,
        operand: Option<Box<Expr>>,
        branches: Vec<CaseWhen>,
        else_result: Option<Box<Expr>>,
    ) -> CResult<Expr> {
        // A simple CASE compares its operand and every WHEN value in one common supertype,
        // while each `o = w` coerces only its own pair. As for BETWEEN, rewrite only when the
        // WHEN values give the same comparison domain in isolation.
        let whens = || branches.iter().map(|b| &b.condition);
        if operand.is_some() && !same_literal_type(whens()) && !self.can_prune_results(whens()) {
            let operand = operand.map(|o| self.norm_expr(*o)).transpose()?;
            let branches = branches
                .into_iter()
                .map(|b| {
                    Ok(CaseWhen {
                        condition: self.norm_expr(b.condition)?,
                        result: self.norm_expr(b.result)?,
                    })
                })
                .collect::<CResult<Vec<_>>>()?;
            let else_result = else_result.map(|e| self.norm_expr(*e)).transpose()?;
            return Ok(Expr::Case {
                operand: operand.map(Box::new),
                branches,
                else_result: else_result.map(Box::new),
            });
        }
        let operand = match operand {
            Some(o) => Some(self.norm_expr(*o)?),
            None => None,
        };
        if operand.is_some() {
            self.step("simple CASE to searched CASE");
        }
        let mut out: Vec<CaseWhen> = Vec::new();
        let mut else_value = match else_result {
            Some(e) => Some(self.norm_expr(*e)?),
            None => None,
        };
        for b in branches {
            let condition = match &operand {
                Some(o) => {
                    self.norm_expr(Expr::binary(o.clone(), BinaryOperator::Eq, b.condition))?
                }
                None => self.norm_expr(b.condition)?,
            };
            let result = self.norm_expr(b.result)?;
            out.push(CaseWhen { condition, result });
        }
        let first_true = out.iter().position(|b| is_true_lit(&b.condition));
        let unreachable = |b: &CaseWhen| is_false_lit(&b.condition) || is_null_lit(&b.condition);
        // A typed NULL can still widen an enclosing conditional. Never reduce
        // to a bare NULL just because the non-NULL result is unreachable.
        let fallback = match first_true {
            Some(i) => Some(&out[i].result),
            None => else_value.as_ref(),
        };
        if (first_true.is_some() || out.iter().any(unreachable))
            && fallback.is_some_and(|e| !is_null_lit(e))
            && self.can_prune_results(out.iter().map(|b| &b.result).chain(else_value.iter()))
        {
            if let Some(i) = first_true {
                out.truncate(i + 1);
                else_value = out.pop().map(|b| b.result);
            }
            out.retain(|b| !unreachable(b));
        }
        if else_value.as_ref().is_some_and(is_null_lit) {
            else_value = None;
        }
        if out.is_empty() {
            return Ok(else_value.unwrap_or_else(Expr::null));
        }
        Ok(Expr::Case {
            operand: None,
            branches: out,
            else_result: else_value.map(Box::new),
        })
    }
}

// --------------------------------------------------------------------- helpers

/// Whether an expression names one of `names` unqualified (anywhere, subqueries included).
fn names_any(e: &Expr, names: &[String]) -> bool {
    struct Names<'a> {
        names: &'a [String],
        found: bool,
    }
    impl Visitor for Names<'_> {
        fn visit_expr(&mut self, expr: &Expr) {
            if let Expr::Identifier(id) = expr {
                if self.names.iter().any(|n| n.eq_ignore_ascii_case(&id.value)) {
                    self.found = true;
                }
            }
        }
    }
    let mut v = Names {
        names,
        found: false,
    };
    walk_expr(e, &mut v);
    v.found
}

fn compound(alias: &str, column: &str) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new(alias), Ident::new(column)])
}

fn lower_ident(parts: &[String]) -> Expr {
    if parts.len() == 1 {
        Expr::Identifier(Ident::new(parts[0].clone()))
    } else {
        Expr::CompoundIdentifier(parts.iter().map(|p| Ident::new(p.clone())).collect())
    }
}

fn ordinal(text: &str, projection: &[SelectItem]) -> CResult<Expr> {
    let n: usize = text
        .parse()
        .map_err(|_| CanonError::Unsupported("a non-decimal ordinal".into()))?;
    // An ordinal counts output columns and a star expands to several of them (later, in
    // `norm_select`, and only when the schema lists them), so a select item after a star sits
    // at a position the item list does not give.
    if projection
        .iter()
        .take(n.saturating_sub(1))
        .any(|i| !matches!(i, SelectItem::Expr { .. }))
    {
        return unsupported("an ordinal after a star, which expands to several output columns");
    }
    match projection.get(n.wrapping_sub(1)) {
        Some(SelectItem::Expr { expr, .. }) => Ok(expr.clone()),
        _ => unsupported("an ordinal that does not name a select expression"),
    }
}

/// Whether `q` is NULL or FALSE whenever the expression `x` is NULL because `x` is a direct
/// operand of a comparison, `IN` or `LIKE` (all NULL on a NULL operand).
fn rejects_null_operand(q: &Expr, x: &Expr) -> bool {
    let x = x.unnested();
    match q.unnested() {
        Expr::BinaryOp { left, op, right } if is_comparison(*op) => {
            left.unnested() == x || right.unnested() == x
        }
        Expr::InList { expr, .. } | Expr::Like { expr, .. } => expr.unnested() == x,
        _ => false,
    }
}

fn is_comparison(op: BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
    )
}

fn mirror(op: BinaryOperator) -> BinaryOperator {
    match op {
        BinaryOperator::Lt => BinaryOperator::Gt,
        BinaryOperator::LtEq => BinaryOperator::GtEq,
        BinaryOperator::Gt => BinaryOperator::Lt,
        BinaryOperator::GtEq => BinaryOperator::LtEq,
        other => other,
    }
}

/// The sort key of a text: alias numbers erased first, the full text breaking ties.
pub(crate) fn sort_key_text(text: &str) -> String {
    let bytes = text.as_bytes();
    if bytes.len() < 4 || !text.contains("__a") {
        let mut out = String::with_capacity(text.len() * 2 + 1);
        out.push_str(text);
        out.push('\u{1}');
        out.push_str(text);
        return out;
    }
    let mut out = String::with_capacity(text.len() * 2 + 1);
    let mut i = 0;
    let mut last = 0;
    while i + 3 < bytes.len() {
        if bytes[i] == b'_'
            && bytes[i + 1] == b'_'
            && bytes[i + 2] == b'a'
            && bytes[i + 3].is_ascii_digit()
        {
            out.push_str(&text[last..i]);
            out.push('_');
            i += 4;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[last..]);
    out.push('\u{1}');
    out.push_str(text);
    out
}

fn set_expr_text(b: &SetExpr) -> String {
    query_to_sql_compact(&Query::from_body(b.clone()))
}

/// A branch's text with the aliases it defines renamed in order of appearance: equal texts
/// mean alpha-equivalent branches (references to aliases outside the branch keep their names).
fn alpha_text(b: &SetExpr) -> String {
    let mut q = Query::from_body(b.clone());
    let order = collect_alias_order(&q);
    let map: HashMap<String, String> = order
        .iter()
        .enumerate()
        .map(|(i, a)| (a.clone(), format!("__b{i}")))
        .collect();
    rename_aliases(&mut q, &map);
    query_to_sql_compact(&q)
}

/// The names of a query's output columns (`""` for an unnamed one), or `None` behind a `*`.
pub(crate) use by_name::unexpanded_construct as unexpanded_by_name;

/// The names of a query's output columns (`""` for an unnamed one), or `None` behind a `*`.
pub(crate) fn output_columns(q: &Query) -> Option<Vec<String>> {
    fn body(b: &SetExpr) -> Option<Vec<String>> {
        match b {
            SetExpr::Select(s) => s
                .projection
                .iter()
                .map(|i| match i {
                    SelectItem::Expr { .. } => {
                        Some(i.output_name().unwrap_or_default().to_lowercase())
                    }
                    _ => None,
                })
                .collect(),
            SetExpr::Query(q) => output_columns(q),
            // a set operation that matches by name has the columns of every branch
            SetExpr::SetOperation {
                corresponding: Some(_),
                ..
            }
            | SetExpr::SetOperation { mode: Some(_), .. } => None,
            SetExpr::SetOperation { left, .. } => body(left),
            SetExpr::From(_) => None,
        }
    }
    if !q.pipes.is_empty() {
        return None;
    }
    body(&q.body)
}

/// Whether the non-NULL values are literals of one type (a negated number counts as its
/// literal), so that each meets another operand in the same comparison domain alone as together.
fn same_literal_type<'a>(values: impl Iterator<Item = &'a Expr>) -> bool {
    let mut kind = None;
    for e in values.filter(|e| !is_null_lit(e)) {
        let literal = match e.unnested() {
            Expr::Literal(l) => l,
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr,
            } => match expr.unnested() {
                Expr::Literal(
                    l @ (Literal::Int(_)
                    | Literal::Float(_)
                    | Literal::Numeric(_)
                    | Literal::BigNumeric(_)),
                ) => l,
                _ => return false,
            },
            _ => return false,
        };
        // A range's type depends on its element type.
        if matches!(literal, Literal::Range { .. }) {
            return false;
        }
        let d = std::mem::discriminant(literal);
        if *kind.get_or_insert(d) != d {
            return false;
        }
    }
    true
}

/// Whether a query may return a value table (`SELECT AS STRUCT`, `SELECT AS VALUE`). A pipe
/// query counts, since a pipe may select one.
fn value_table(q: &Query) -> bool {
    fn body(b: &SetExpr) -> bool {
        match b {
            SetExpr::Select(s) => s.select_as.is_some(),
            SetExpr::Query(q) => value_table(q),
            SetExpr::SetOperation { left, right, .. } => body(left) || body(right),
            SetExpr::From(_) => true,
        }
    }
    !q.pipes.is_empty() || body(&q.body)
}

/// `q` is `SELECT * FROM (inner)` (or lists every column of `inner` in order under the same
/// names): `inner`.
fn identity_inner(q: &Query) -> Option<Query> {
    let SetExpr::Select(s) = &q.body else {
        return None;
    };
    if s.distinct
        || s.select_as.is_some()
        || s.where_clause.is_some()
        || s.group_by.is_some()
        || s.having.is_some()
        || s.qualify.is_some()
        || s.from.len() != 1
        || !s.from[0].joins.is_empty()
    {
        return None;
    }
    let TableFactor::Derived {
        subquery,
        alias,
        sample: None,
    } = &s.from[0].relation
    else {
        return None;
    };
    // A value table (SELECT AS STRUCT, SELECT AS VALUE) has one column; listing or starring
    // its fields gives several.
    if value_table(subquery) {
        return None;
    }
    let alias = alias.as_ref().map(|a| a.value.clone()).unwrap_or_default();
    let identity = match s.projection.as_slice() {
        [SelectItem::Wildcard(o)] => o.except.is_empty() && o.replace.is_empty(),
        [SelectItem::QualifiedWildcard {
            qualifier: Expr::Identifier(id),
            options,
        }] => id.value == alias && options.except.is_empty() && options.replace.is_empty(),
        items => {
            let columns = output_columns(subquery)?;
            columns.len() == items.len()
                && columns.iter().all(|c| !c.is_empty())
                && items.iter().zip(&columns).all(|(item, c)| match item {
                    SelectItem::Expr {
                        expr: Expr::CompoundIdentifier(parts),
                        alias: Some(a),
                    } => {
                        parts.len() == 2
                            && parts[0].value == alias
                            && parts[1].value == *c
                            && a.value == *c
                    }
                    _ => false,
                })
                && {
                    let mut seen = HashSet::new();
                    columns.iter().all(|c| seen.insert(c.clone()))
                }
        }
    };
    identity.then(|| (**subquery).clone())
}

/// A derived table's query that can be merged into the query reading it.
fn mergeable(q: &Query) -> Option<&Select> {
    if q.with.is_some() || !q.order_by.is_empty() || q.limit.is_some() || !q.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(s) = &q.body else {
        return None;
    };
    let simple = !s.distinct
        && s.select_as.is_none()
        && s.group_by.is_none()
        && s.having.is_none()
        && s.qualify.is_none()
        && s.window.is_empty()
        && !s.from.is_empty()
        && is_flat(s)
        && s.projection.iter().all(|i| match i {
            SelectItem::Expr { expr, .. } => !contains_aggregate(expr) && !contains_window(expr),
            _ => true,
        });
    simple.then_some(s)
}

/// Like [`mergeable`], for a query reading one FROM item that holds joins
/// (`SELECT a, b FROM x LEFT JOIN y ON ...`): it is spliced into the outer FROM unchanged.
fn mergeable_joined(q: &Query) -> Option<&Select> {
    if q.with.is_some() || !q.order_by.is_empty() || q.limit.is_some() || !q.pipes.is_empty() {
        return None;
    }
    let SetExpr::Select(s) = &q.body else {
        return None;
    };
    let simple = !s.distinct
        && s.select_as.is_none()
        && s.group_by.is_none()
        && s.having.is_none()
        && s.qualify.is_none()
        && s.window.is_empty()
        && s.from.len() == 1
        && !matches!(s.from[0].relation, TableFactor::NestedJoin { .. })
        && s.projection.iter().all(|i| match i {
            SelectItem::Expr { expr, .. } => !contains_aggregate(expr) && !contains_window(expr),
            _ => false,
        });
    simple.then_some(s)
}

/// Every FROM item is one factor without joins.
fn is_flat(s: &Select) -> bool {
    s.from
        .iter()
        .all(|t| t.joins.is_empty() && !matches!(t.relation, TableFactor::NestedJoin { .. }))
}

const UNIQUE_DERIVED_STEP: &str =
    "LEFT JOIN of a derived table with one row per join key removed (nothing else reads it)";

/// Whether anything but the join itself reads the relation aliased `b`.
fn read_without_join(s: &Select, ti: usize, ji: usize, b: &str, order_by: &[OrderByExpr]) -> bool {
    let mut copy = s.clone();
    copy.from[ti].joins.remove(ji);
    let mut q = Query::from_select(copy);
    q.order_by = order_by.to_vec();
    let mut used = false;
    q.walk_exprs(|e| {
        if let Expr::CompoundIdentifier(parts) = e {
            if parts[0].value == b {
                used = true;
            }
        }
        if let Expr::Identifier(id) = e {
            if id.value == b {
                used = true;
            }
        }
    });
    used
}

fn is_base(f: &TableFactor) -> bool {
    matches!(
        f,
        TableFactor::Table {
            system_time: None,
            sample: None,
            ..
        }
    )
}

/// A nested join may already have NULL-extended a child, and a historical
/// snapshot need not satisfy a foreign key against the current parent.
fn preserved_base(f: &TableFactor) -> Vec<String> {
    if is_base(f) {
        factor_aliases(f)
    } else {
        Vec::new()
    }
}

/// The aliases a FROM factor introduces.
pub(crate) fn factor_aliases(f: &TableFactor) -> Vec<String> {
    match f {
        TableFactor::Unnest {
            alias, with_offset, ..
        } => alias
            .iter()
            .chain(with_offset.iter().flatten())
            .map(|a| a.value.clone())
            .collect(),
        TableFactor::NestedJoin { table, .. } => {
            let mut out = factor_aliases(&table.relation);
            for j in &table.joins {
                out.extend(factor_aliases(&j.relation));
            }
            out
        }
        other => other
            .alias()
            .map(|a| vec![a.value.clone()])
            .unwrap_or_default(),
    }
}

/// Every alias of a select's FROM clause.
pub(crate) fn select_aliases(s: &Select) -> Vec<String> {
    let mut out = Vec::new();
    for t in &s.from {
        out.extend(factor_aliases(&t.relation));
        for j in &t.joins {
            out.extend(factor_aliases(&j.relation));
        }
    }
    out
}

/// Aliases whose columns an outer join may fill with NULLs in a select's result.
pub(crate) fn null_supplied(s: &Select) -> HashSet<String> {
    let mut out = HashSet::new();
    for t in &s.from {
        null_supplied_twj(t, &mut out);
    }
    out
}

/// The aliases an outer join inside a parenthesized join `f` may NULL-supply.
pub(crate) fn null_supplied_inside(f: &TableFactor) -> HashSet<String> {
    let mut out = HashSet::new();
    null_supplied_nested(f, &mut out);
    out
}

fn null_supplied_twj(t: &TableWithJoins, out: &mut HashSet<String>) {
    null_supplied_nested(&t.relation, out);
    let mut left = factor_aliases(&t.relation);
    for j in &t.joins {
        null_supplied_nested(&j.relation, out);
        let right = factor_aliases(&j.relation);
        match j.kind {
            JoinKind::Left => out.extend(right.iter().cloned()),
            JoinKind::Right => out.extend(left.iter().cloned()),
            JoinKind::Full => {
                out.extend(left.iter().cloned());
                out.extend(right.iter().cloned());
            }
            _ => {}
        }
        left.extend(right);
    }
}

fn null_supplied_nested(f: &TableFactor, out: &mut HashSet<String>) {
    if let TableFactor::NestedJoin { table, .. } = f {
        null_supplied_twj(table, out);
    }
}

fn reads_alias(e: &Expr, alias: &str) -> bool {
    let mut found = false;
    walk_expr(
        e,
        &mut AliasReader {
            alias,
            found: &mut found,
        },
    );
    found
}

struct AliasReader<'a> {
    alias: &'a str,
    found: &'a mut bool,
}

impl Visitor for AliasReader<'_> {
    fn visit_expr(&mut self, e: &Expr) {
        if let Expr::CompoundIdentifier(parts) = e {
            if parts[0].value == self.alias {
                *self.found = true;
            }
        }
    }
}

// ------------------------------------------------------------- NULL rejection

/// The truth values a predicate may take: bit 0 TRUE, bit 1 FALSE, bit 2 NULL.
const T: u8 = 1;
const F: u8 = 2;
const N: u8 = 4;
const ANY: u8 = T | F | N;

/// Whether `pred` is never TRUE on a row where every column of `alias` is NULL.
pub(crate) fn rejects_null_row(pred: &Expr, alias: &str) -> bool {
    truth(pred, alias) & T == 0
}

/// Possible values of a value expression on such a row: `Some(true)` always NULL,
/// `Some(false)` never NULL, `None` unknown.
fn nullness(e: &Expr, alias: &str) -> Option<bool> {
    match e.unnested() {
        Expr::Identifier(id) if id.value == alias => Some(true),
        Expr::CompoundIdentifier(parts) if parts[0].value == alias => Some(true),
        Expr::Literal(Literal::Null) => Some(true),
        // INTERVAL accepts an expression and propagates NULL from its value.
        Expr::Literal(Literal::Interval(i)) => nullness(&i.value, alias),
        Expr::Literal(_) => Some(false),
        Expr::BinaryOp { left, op, right }
            if !matches!(op, BinaryOperator::And | BinaryOperator::Or) =>
        {
            let (l, r) = (nullness(left, alias), nullness(right, alias));
            if l == Some(true) || r == Some(true) {
                Some(true)
            } else {
                None
            }
        }
        Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Plus | UnaryOperator::BitNot,
            expr,
        } => (nullness(expr, alias) == Some(true)).then_some(true),
        Expr::Cast { expr, .. } => (nullness(expr, alias) == Some(true)).then_some(true),
        Expr::Function(f) if f.over.is_none() => {
            let strict = matches!(
                crate::volatile::base_name(&f.upper_name()),
                "ABS"
                    | "UPPER"
                    | "LOWER"
                    | "LENGTH"
                    | "CHAR_LENGTH"
                    | "TRIM"
                    | "LTRIM"
                    | "RTRIM"
                    | "SUBSTR"
                    | "SUBSTRING"
                    | "CONCAT"
                    | "ROUND"
                    | "TRUNC"
                    | "FLOOR"
                    | "CEIL"
                    | "DATE"
                    | "DATE_TRUNC"
                    | "DATE_ADD"
                    | "DATE_SUB"
                    | "DATE_DIFF"
                    | "EXTRACT"
                    | "TIMESTAMP_TRUNC"
                    | "STARTS_WITH"
                    | "ENDS_WITH"
                    | "REGEXP_CONTAINS"
                    | "STRPOS"
                    | "MOD"
                    | "DIV"
                    | "SAFE_DIVIDE"
                    | "REPLACE"
                    | "SPLIT"
            );
            let any_null = f
                .args
                .iter()
                .any(|a| matches!(a, FunctionArg::Expr(x) if nullness(x, alias) == Some(true)));
            (strict && any_null).then_some(true)
        }
        _ => None,
    }
}

fn truth(e: &Expr, alias: &str) -> u8 {
    match e.unnested() {
        Expr::Literal(Literal::Bool(true)) => T,
        Expr::Literal(Literal::Bool(false)) => F,
        Expr::Literal(Literal::Null) => N,
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => combine(truth(left, alias), truth(right, alias), true),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => combine(truth(left, alias), truth(right, alias), false),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => {
            let t = truth(expr, alias);
            (if t & T != 0 { F } else { 0 }) | (if t & F != 0 { T } else { 0 }) | (t & N)
        }
        Expr::BinaryOp { left, op, right } if is_comparison(*op) => {
            if nullness(left, alias) == Some(true) || nullness(right, alias) == Some(true) {
                N
            } else {
                ANY
            }
        }
        Expr::Like { expr, pattern, .. } => {
            if nullness(expr, alias) == Some(true) || nullness(pattern, alias) == Some(true) {
                N
            } else {
                ANY
            }
        }
        Expr::InList { expr, list, .. } if !list.is_empty() => {
            if nullness(expr, alias) == Some(true) {
                N
            } else {
                ANY
            }
        }
        Expr::IsNull { expr, negated } => match nullness(expr, alias) {
            Some(true) => {
                if *negated {
                    F
                } else {
                    T
                }
            }
            Some(false) => {
                if *negated {
                    T
                } else {
                    F
                }
            }
            None => T | F,
        },
        Expr::IsBool {
            expr,
            value,
            negated,
        } => {
            let t = truth(expr, alias);
            let matches = match value {
                Some(true) => t & T != 0,
                Some(false) => t & F != 0,
                None => t & N != 0,
            };
            let others = match value {
                Some(true) => t & (F | N) != 0,
                Some(false) => t & (T | N) != 0,
                None => t & (T | F) != 0,
            };
            let (yes, no) = if *negated {
                (others, matches)
            } else {
                (matches, others)
            };
            (if yes { T } else { 0 }) | (if no { F } else { 0 })
        }
        Expr::CompoundIdentifier(parts) if parts[0].value == alias => N,
        _ => ANY,
    }
}

fn combine(a: u8, b: u8, and: bool) -> u8 {
    let values = |x: u8| -> Vec<u8> { [T, F, N].into_iter().filter(|v| x & v != 0).collect() };
    let mut out = 0;
    for x in values(a) {
        for y in values(b) {
            out |= if and {
                if x == F || y == F {
                    F
                } else if x == N || y == N {
                    N
                } else {
                    T
                }
            } else if x == T || y == T {
                T
            } else if x == N || y == N {
                N
            } else {
                F
            };
        }
    }
    out
}

// --------------------------------------------------------------------- literals

fn norm_literal(lit: Literal) -> Literal {
    match lit {
        Literal::Int(text) => match parse_int(&text) {
            Some(v) => Literal::Int(v.to_string()),
            None => Literal::Int(text),
        },
        Literal::Float(text) => match text.parse::<f64>() {
            Ok(v) if v.is_finite() => Literal::Float(format!("{v:?}")),
            _ => Literal::Float(text),
        },
        other => other,
    }
}

fn parse_int(text: &str) -> Option<i64> {
    let t = text.trim();
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        i64::from_str_radix(hex, 16).ok()
    } else {
        t.parse().ok()
    }
}

/// An integer literal's value (`-3` included).
pub(crate) fn int_value(e: &Expr) -> Option<i64> {
    match e.unnested() {
        Expr::Literal(Literal::Int(t)) => parse_int(t),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match expr.unnested() {
            Expr::Literal(Literal::Int(t)) => parse_int(t)?.checked_neg(),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a query returns no rows whatever the data: a plain select whose `WHERE` is FALSE or
/// NULL and that is not a grand-total aggregate (those return one row over empty input), or a
/// set operation that is empty for sure.
pub(crate) fn provably_empty(q: &Query) -> bool {
    q.pipes.is_empty() && q.with.is_none() && !order_aggregates(q) && set_expr_empty(&q.body)
}

/// Whether the query's `ORDER BY` holds an aggregate call. Like one in the select list, it
/// makes an ungrouped select a grand total: `SELECT 1 FROM t ORDER BY COUNT(*)` returns one row
/// whatever `t` holds, so that `ORDER BY` decides the rows and cannot be dropped.
fn order_aggregates(q: &Query) -> bool {
    q.order_by.iter().any(|o| contains_aggregate(&o.expr))
}

fn set_expr_empty(b: &SetExpr) -> bool {
    match b {
        SetExpr::Select(s) => select_empty(s),
        SetExpr::Query(q) => provably_empty(q),
        SetExpr::SetOperation {
            op,
            left,
            right,
            corresponding: None,
            ..
        } => match op {
            SetOperator::Union => set_expr_empty(left) && set_expr_empty(right),
            SetOperator::Intersect => set_expr_empty(left) || set_expr_empty(right),
            SetOperator::Except => set_expr_empty(left),
        },
        _ => false,
    }
}

fn select_empty(s: &Select) -> bool {
    if !matches!(&s.where_clause, Some(w) if is_false_lit(w) || is_null_lit(w)) {
        return false;
    }
    match &s.group_by {
        // grouped rows come from input rows; a grand-total grouping set returns one row
        Some(GroupBy::Items(items)) => {
            !items.is_empty() && items.iter().all(|i| matches!(i, GroupByItem::Expr(_)))
        }
        Some(GroupBy::All) => false,
        // a HAVING without GROUP BY makes the select a grand-total aggregate too, and so does
        // an aggregate in QUALIFY or in a named window (`QUALIFY MAX(COUNT(*)) OVER () >= 0`)
        None => {
            s.having.is_none()
                && !s.projection.iter().any(|i| match i {
                    SelectItem::Expr { expr, .. } => crate::util::contains_aggregate(expr),
                    _ => false,
                })
                && !s
                    .qualify
                    .as_ref()
                    .is_some_and(crate::util::contains_aggregate)
                && !s.window.iter().any(|w| {
                    w.spec
                        .partition_by
                        .iter()
                        .chain(w.spec.order_by.iter().map(|o| &o.expr))
                        .any(crate::util::contains_aggregate)
                })
        }
    }
}

/// An integer or float literal (`-3` included).
fn is_number_literal(e: &Expr) -> bool {
    match e.unnested() {
        Expr::Literal(Literal::Int(_) | Literal::Float(_)) => true,
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => matches!(
            expr.unnested(),
            Expr::Literal(Literal::Int(_) | Literal::Float(_))
        ),
        _ => false,
    }
}

fn int_expr(v: i64) -> Expr {
    if v < 0 {
        match v.checked_neg() {
            Some(abs) => Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr: Box::new(Expr::Literal(Literal::Int(abs.to_string()))),
            },
            None => Expr::Literal(Literal::Int(v.to_string())),
        }
    } else {
        Expr::Literal(Literal::Int(v.to_string()))
    }
}

fn string_value(e: &Expr) -> Option<&str> {
    match e.unnested() {
        Expr::Literal(Literal::String(s)) => Some(&s.value),
        _ => None,
    }
}

fn fold_arithmetic(l: &Expr, op: BinaryOperator, r: &Expr) -> Option<Expr> {
    if let (Some(a), Some(b)) = (int_value(l), int_value(r)) {
        let v = match op {
            BinaryOperator::Plus => a.checked_add(b)?,
            BinaryOperator::Minus => a.checked_sub(b)?,
            BinaryOperator::Multiply => a.checked_mul(b)?,
            _ => return None,
        };
        if v == i64::MIN {
            return None;
        }
        return Some(int_expr(v));
    }
    if op == BinaryOperator::Concat {
        if let (Some(a), Some(b)) = (string_value(l), string_value(r)) {
            return Some(Expr::Literal(Literal::string(format!("{a}{b}"))));
        }
    }
    None
}

fn fold_comparison(l: &Expr, op: BinaryOperator, r: &Expr) -> Option<Expr> {
    let ord = if let (Some(a), Some(b)) = (int_value(l), int_value(r)) {
        a.cmp(&b)
    } else if let (Some(a), Some(b)) = (string_value(l), string_value(r)) {
        a.cmp(b)
    } else if let (Expr::Literal(Literal::Bool(a)), Expr::Literal(Literal::Bool(b))) =
        (l.unnested(), r.unnested())
    {
        a.cmp(b)
    } else {
        return None;
    };
    use std::cmp::Ordering::*;
    let value = match op {
        BinaryOperator::Eq => ord == Equal,
        BinaryOperator::NotEq => ord != Equal,
        BinaryOperator::Lt => ord == Less,
        BinaryOperator::LtEq => ord != Greater,
        BinaryOperator::Gt => ord == Greater,
        BinaryOperator::GtEq => ord != Less,
        _ => return None,
    };
    Some(bool_lit(value))
}

// ------------------------------------------------------------- final renaming

/// Every alias of a query in canonical order: a select's FROM items first, then the queries
/// inside them, then subqueries in clause order.
pub(crate) fn collect_alias_order(q: &Query) -> Vec<String> {
    let mut out = Vec::new();
    collect_query(q, &mut out);
    out
}

fn collect_query(q: &Query, out: &mut Vec<String>) {
    collect_set_expr(&q.body, out);
    for o in &q.order_by {
        collect_expr(&o.expr, out);
    }
}

fn collect_set_expr(b: &SetExpr, out: &mut Vec<String>) {
    match b {
        SetExpr::Select(s) => collect_select(s, out),
        SetExpr::Query(q) => collect_query(q, out),
        SetExpr::SetOperation { left, right, .. } => {
            collect_set_expr(left, out);
            collect_set_expr(right, out);
        }
        SetExpr::From(_) => {}
    }
}

fn collect_select(s: &Select, out: &mut Vec<String>) {
    for a in select_aliases(s) {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    fn factor(f: &TableFactor, out: &mut Vec<String>) {
        match f {
            TableFactor::Derived { subquery, .. } => collect_query(subquery, out),
            TableFactor::Unnest { array, .. } => collect_expr(array, out),
            TableFactor::Pivot { table, .. } | TableFactor::Unpivot { table, .. } => {
                out.extend(factor_aliases(table));
                factor(table, out);
            }
            TableFactor::NestedJoin { table, .. } => {
                factor(&table.relation, out);
                for j in &table.joins {
                    factor(&j.relation, out);
                }
            }
            _ => {}
        }
    }
    for t in &s.from {
        factor(&t.relation, out);
        for j in &t.joins {
            factor(&j.relation, out);
        }
    }
    for item in &s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            collect_expr(expr, out);
        }
    }
    for t in &s.from {
        for j in &t.joins {
            if let JoinConstraint::On(e) = &j.constraint {
                collect_expr(e, out);
            }
        }
    }
    for e in s
        .where_clause
        .iter()
        .chain(s.having.iter())
        .chain(s.qualify.iter())
    {
        collect_expr(e, out);
    }
    if let Some(GroupBy::Items(items)) = &s.group_by {
        for item in items {
            if let GroupByItem::Expr(e) = item {
                collect_expr(e, out);
            }
        }
    }
}

fn collect_expr(e: &Expr, out: &mut Vec<String>) {
    crate::util::visit_shallow(e, &mut |x| match x {
        Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) => collect_query(q, out),
        Expr::InSubquery { subquery, .. } => collect_query(subquery, out),
        Expr::LikeQuantified {
            patterns: LikePatterns::Subquery(q),
            ..
        } => collect_query(q, out),
        _ => {}
    });
}

/// Rename aliases (and the column qualifiers naming them) everywhere in a query.
pub(crate) fn rename_aliases(q: &mut Query, map: &HashMap<String, String>) {
    fn factors(q: &mut Query, map: &HashMap<String, String>) {
        fn set_expr(b: &mut SetExpr, map: &HashMap<String, String>) {
            match b {
                SetExpr::Select(s) => {
                    for t in &mut s.from {
                        twj(t, map);
                    }
                    for item in &mut s.projection {
                        if let SelectItem::QualifiedWildcard {
                            qualifier: Expr::Identifier(id),
                            ..
                        } = item
                        {
                            if let Some(new) = map.get(&id.value) {
                                id.value = new.clone();
                            }
                        }
                    }
                }
                SetExpr::Query(q) => factors(q, map),
                SetExpr::SetOperation { left, right, .. } => {
                    set_expr(left, map);
                    set_expr(right, map);
                }
                SetExpr::From(_) => {}
            }
        }
        fn twj(t: &mut TableWithJoins, map: &HashMap<String, String>) {
            factor(&mut t.relation, map);
            for j in &mut t.joins {
                factor(&mut j.relation, map);
            }
        }
        fn factor(f: &mut TableFactor, map: &HashMap<String, String>) {
            if let TableFactor::Unnest {
                with_offset: Some(Some(id)),
                ..
            } = f
            {
                if let Some(new) = map.get(&id.value) {
                    id.value = new.clone();
                }
            }
            if let TableFactor::Pivot { table, .. } | TableFactor::Unpivot { table, .. } = f {
                factor(table, map);
            }
            if let TableFactor::NestedJoin { table, .. } = f {
                twj(table, map);
                return;
            }
            if let Some(a) = f.alias().map(|a| a.value.clone()) {
                if let Some(new) = map.get(&a) {
                    f.set_alias(Some(Ident::new(new.clone())));
                }
            }
        }
        set_expr(&mut q.body, map);
        let _ = child_queries_mut(q, &mut |child| {
            factors(child, map);
            Ok(())
        });
    }
    factors(q, map);
    walk_query_exprs_mut(q, &mut |e| {
        if let Expr::Identifier(id) = e {
            if let Some(new) = map.get(&id.value) {
                id.value = new.clone();
            }
        }
        if let Expr::CompoundIdentifier(parts) = e {
            if let Some(new) = map.get(&parts[0].value) {
                parts[0].value = new.clone();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canon(sql: &str) -> String {
        canonicalize_sql(sql, &CanonOptions::default())
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .text
    }

    fn same(a: &str, b: &str) {
        assert_eq!(canon(a), canon(b), "\n  {a}\n  {b}");
    }

    fn differ(a: &str, b: &str) {
        assert_ne!(canon(a), canon(b), "\n  {a}\n  {b}");
    }

    #[test]
    fn commutativity_and_orientation() {
        same(
            "SELECT a FROM t WHERE a = 1 AND b = 2",
            "SELECT a FROM t WHERE 2 = b AND (a = 1)",
        );
        same("SELECT a FROM t WHERE b > a", "SELECT a FROM t WHERE a < b");
        same("SELECT x.a FROM t AS x", "SELECT t.a FROM t");
    }

    #[test]
    fn de_morgan_and_double_negation() {
        same(
            "SELECT a FROM t WHERE NOT (a = 1 OR b = 2)",
            "SELECT a FROM t WHERE a <> 1 AND b != 2",
        );
        same(
            "SELECT a FROM t WHERE NOT NOT (a = 1)",
            "SELECT a FROM t WHERE a = 1",
        );
    }

    #[test]
    fn sugar() {
        same(
            "SELECT IF(a > 1, 'x', 'y') AS v FROM t",
            "SELECT CASE WHEN a > 1 THEN 'x' ELSE 'y' END AS v FROM t",
        );
        same(
            "SELECT a FROM t WHERE a BETWEEN 1 AND 5",
            "SELECT a FROM t WHERE a >= 1 AND a <= 5",
        );
        same(
            "SELECT IFNULL(a, 0) AS v FROM t",
            "SELECT COALESCE(a, 0) AS v FROM t",
        );
        same(
            "SELECT CASE a WHEN 1 THEN 'x' END AS v FROM t",
            "SELECT CASE WHEN a = 1 THEN 'x' ELSE NULL END AS v FROM t",
        );
        same(
            "SELECT a FROM t WHERE a IN (3)",
            "SELECT a FROM t WHERE a = 3",
        );
        same(
            "SELECT a FROM t WHERE a IN (2, 1, 2)",
            "SELECT a FROM t WHERE a IN (1, 2)",
        );
        same("SELECT COUNT(1) AS n FROM t", "SELECT count(*) AS n FROM t");
        same("SELECT COALESCE(a, a) AS a FROM t", "SELECT a FROM t");
        same(
            "SELECT a FROM t WHERE TRUE AND a = 1",
            "SELECT a FROM t WHERE a = 1 OR FALSE",
        );
        same(
            "SELECT a FROM t WHERE 1 + 2 = a",
            "SELECT a FROM t WHERE a = 3",
        );
    }

    #[test]
    fn ctes_and_derived_tables() {
        same(
            "WITH c AS (SELECT a FROM t WHERE b > 1) SELECT a FROM c",
            "SELECT a FROM t WHERE b > 1",
        );
        same(
            "SELECT s.a FROM (SELECT a, b FROM t WHERE b > 1) AS s WHERE s.a = 2",
            "SELECT a FROM t WHERE a = 2 AND b > 1",
        );
        same(
            "WITH s AS (SELECT a FROM t) SELECT * FROM s",
            "SELECT * FROM (SELECT a FROM t) AS s",
        );
        // a CTE shadowing a table of the same name inside its own body is the table
        same(
            "WITH t AS (SELECT a FROM t WHERE a > 0) SELECT a FROM t",
            "SELECT a FROM t WHERE a > 0",
        );
    }

    #[test]
    fn joins() {
        same(
            "SELECT a.x, b.y FROM a JOIN b ON a.k = b.k",
            "SELECT a.x, b.y FROM b INNER JOIN a ON b.k = a.k",
        );
        same(
            "SELECT a.x FROM a LEFT JOIN b ON a.k = b.k WHERE b.y = 1",
            "SELECT a.x FROM a JOIN b ON a.k = b.k WHERE b.y = 1",
        );
        differ(
            "SELECT a.x FROM a LEFT JOIN b ON a.k = b.k WHERE b.y IS NULL",
            "SELECT a.x FROM a JOIN b ON a.k = b.k WHERE b.y IS NULL",
        );
        differ(
            "SELECT a.x FROM a LEFT JOIN b ON a.k = b.k",
            "SELECT a.x FROM a JOIN b ON a.k = b.k",
        );
        same(
            "SELECT a.x FROM a JOIN b USING (k)",
            "SELECT a.x FROM a JOIN b ON a.k = b.k",
        );
    }

    #[test]
    fn grouping_and_sets() {
        same(
            "SELECT DISTINCT a, b FROM t",
            "SELECT a, b FROM t GROUP BY b, a",
        );
        same(
            "SELECT a, b FROM t GROUP BY 1, 2",
            "SELECT DISTINCT a, b FROM t",
        );
        same(
            "SELECT a FROM t UNION ALL SELECT a FROM u",
            "SELECT a FROM u UNION ALL SELECT a FROM t",
        );
        differ(
            "SELECT a FROM t UNION ALL SELECT a FROM u",
            "SELECT a FROM t UNION DISTINCT SELECT a FROM u",
        );
        same(
            "SELECT a FROM t UNION DISTINCT SELECT a FROM t",
            "SELECT DISTINCT a FROM t",
        );
        same(
            "SELECT DISTINCT a, COUNT(*) AS n FROM t GROUP BY a",
            "SELECT a, COUNT(*) AS n FROM t GROUP BY a",
        );
    }

    #[test]
    fn aliases_in_group_and_having() {
        same(
            "SELECT a AS k, COUNT(*) AS cnt FROM t GROUP BY a HAVING cnt > 1",
            "SELECT a AS k, COUNT(*) AS cnt FROM t GROUP BY 1 HAVING COUNT(*) > 1",
        );
    }

    fn ordered(sql: &str) -> CResult<String> {
        let opts = CanonOptions {
            ignore_row_order: false,
            ..CanonOptions::default()
        };
        canonicalize_sql(sql, &opts).map(|c| c.text)
    }

    fn refused(sql: &str, needle: &str) {
        match canonicalize_sql(sql, &CanonOptions::default()) {
            Err(CanonError::Unsupported(why)) => {
                assert!(why.contains(needle), "{sql}: refused for {why:?}")
            }
            other => panic!("{sql}: expected a refusal, got {other:?}"),
        }
    }

    // N-14: a `?` carries no index, so sorting or merging conjuncts moved the supplied values.
    #[test]
    fn positional_parameters_are_not_reordered_or_merged() {
        // minimal witness: the same canonical text for two queries that bind (1, 2) differently
        for sql in [
            "SELECT a FROM t WHERE b = ? AND a = ?",
            "SELECT a FROM t WHERE a = ? AND b = ?",
            "SELECT a FROM t WHERE b = ? OR a = ?",
            // merged into one `?`: the second value would never be read
            "SELECT a FROM t WHERE a = ? AND a = ?",
            "SELECT a FROM t WHERE a IN (?, ?)",
            // anywhere in the query, not only in one conjunction
            "SELECT ? AS x, a FROM t WHERE b = ?",
            "SELECT a FROM t WHERE a > ? LIMIT ?",
            "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.k = t.a AND u.v = ?) AND b = ?",
        ] {
            refused(sql, "positional");
        }
    }

    #[test]
    fn single_positional_and_named_parameters_stay_supported() {
        same(
            "SELECT a FROM t WHERE b = ? AND a = 1",
            "SELECT a FROM t WHERE 1 = a AND b = ?",
        );
        // a name is its binding identity: reordering and merging equal names is sound
        same(
            "SELECT a FROM t WHERE b = @q AND a = @p",
            "SELECT a FROM t WHERE a = @p AND b = @q",
        );
        same(
            "SELECT a FROM t WHERE a = @p AND a = @p",
            "SELECT a FROM t WHERE a = @p",
        );
        differ(
            "SELECT a FROM t WHERE a = @p AND b = @q",
            "SELECT a FROM t WHERE a = @q AND b = @p",
        );
    }

    // N-07: an ordinal counts output columns, and a star expands to several of them.
    #[test]
    fn ordinals_after_a_star_are_refused() {
        // minimal witness: the second output column of `SELECT *, c` is the star's second
        // column, but the ordinal read the second select item, c
        for sql in [
            "SELECT *, c FROM t ORDER BY 2 LIMIT 1",
            "SELECT t.*, c FROM t ORDER BY 2 LIMIT 1",
            "SELECT * EXCEPT (a), c FROM t ORDER BY 2 LIMIT 1",
            "SELECT * REPLACE (1 AS a), c FROM t ORDER BY 2 LIMIT 1",
            "SELECT x, *, c FROM t ORDER BY 3 LIMIT 1",
            "SELECT *, c FROM t GROUP BY 2",
            "SELECT x, *, c, COUNT(*) FROM t GROUP BY ROLLUP (3)",
        ] {
            let opts = CanonOptions {
                ignore_row_order: false,
                ..CanonOptions::default()
            };
            match canonicalize_sql(sql, &opts) {
                Err(CanonError::Unsupported(why)) => {
                    assert!(why.contains("star"), "{sql}: refused for {why:?}")
                }
                other => panic!("{sql}: expected a refusal, got {other:?}"),
            }
        }
    }

    #[test]
    fn ordinals_before_a_star_and_over_explicit_columns_stay_supported() {
        // the ordinal names a select expression no star precedes: its position is exact
        assert_eq!(
            ordered("SELECT c, * FROM t ORDER BY 1 LIMIT 1").unwrap(),
            ordered("SELECT c, * FROM t ORDER BY c LIMIT 1").unwrap()
        );
        assert_eq!(
            ordered("SELECT x, c, * FROM t ORDER BY 2 DESC LIMIT 1").unwrap(),
            ordered("SELECT x, c, * FROM t ORDER BY c DESC LIMIT 1").unwrap()
        );
        assert_eq!(
            ordered("SELECT a, b, c FROM t ORDER BY 2 LIMIT 1").unwrap(),
            ordered("SELECT a, b, c FROM t ORDER BY b LIMIT 1").unwrap()
        );
        assert_eq!(
            ordered("SELECT a, b, COUNT(*) AS n FROM t GROUP BY 1, 2").unwrap(),
            ordered("SELECT a, b, COUNT(*) AS n FROM t GROUP BY a, b").unwrap()
        );
        // a name after a star is not an ordinal
        assert!(ordered("SELECT *, c FROM t ORDER BY c LIMIT 1").is_ok());
        // an ordinal that a star hides is still refused with the star alone
        assert!(ordered("SELECT * FROM t ORDER BY 1 LIMIT 1").is_err());
        // a root ORDER BY dropped for a bag comparison never reads the ordinal's column
        assert!(
            canonicalize_sql("SELECT *, c FROM t ORDER BY 2", &CanonOptions::default()).is_ok()
        );
    }

    #[test]
    fn non_equivalent_stays_apart() {
        differ("SELECT COUNT(*) AS n FROM t", "SELECT COUNT(a) AS n FROM t");
        differ("SELECT a FROM t LIMIT 5", "SELECT a FROM t LIMIT 10");
        differ(
            "SELECT a FROM t WHERE a NOT IN (SELECT b FROM u)",
            "SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.b = t.a)",
        );
        differ(
            "SELECT SUM(a + b) AS s FROM t",
            "SELECT SUM(a) + SUM(b) AS s FROM t",
        );
    }

    #[test]
    fn declared_facts() {
        use crate::schema::TableSchema;
        let schema = ProverSchema::new()
            .with_table(
                "orders",
                TableSchema::new(["id", "customer_id", "amount"])
                    .with_types([("id", "INT64"), ("customer_id", "INT64")])
                    .with_not_null(["id", "customer_id"])
                    .with_unique_key(["id"])
                    .with_foreign_key(["customer_id"], "customers", ["id"]),
            )
            .with_table(
                "customers",
                TableSchema::new(["id", "name"])
                    .with_types([("id", "INT64")])
                    .with_not_null(["id"])
                    .with_unique_key(["id"]),
            );
        let opts = CanonOptions {
            schema: Some(&schema),
            ..CanonOptions::default()
        };
        let a = canonicalize_sql("SELECT COUNT(customer_id) AS n FROM orders", &opts).unwrap();
        let b = canonicalize_sql("SELECT COUNT(*) AS n FROM orders", &opts).unwrap();
        assert_eq!(a.text, b.text);
        assert!(a.assumptions.iter().any(|x| x.contains("NOT NULL")));
        let a = canonicalize_sql(
            "SELECT o.id FROM orders o LEFT JOIN customers c ON o.customer_id = c.id",
            &opts,
        )
        .unwrap();
        let b = canonicalize_sql("SELECT id FROM orders", &opts).unwrap();
        assert_eq!(a.text, b.text);
        let a = canonicalize_sql(
            "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id",
            &opts,
        )
        .unwrap();
        assert_eq!(a.text, b.text);
        assert!(a.assumptions.iter().any(|x| x.contains("foreign key")));
        let a = canonicalize_sql("SELECT DISTINCT id, amount FROM orders", &opts).unwrap();
        let b = canonicalize_sql("SELECT id, amount FROM orders", &opts).unwrap();
        assert_eq!(a.text, b.text);
    }

    #[test]
    fn distinct_over_a_declared_key_needs_an_exact_comparison() {
        use crate::schema::TableSchema;
        // DISTINCT groups a key under its collation ('A' and 'a' merge under und:ci) or its float
        // classes (0.0 and -0.0). Exact types prove, an untyped key proves under a disclosed
        // premise, and a known inexact one keeps DISTINCT (F-01).
        for (ty, premise) in [
            (
                Some("INT64"),
                Some("t.k holds INT64 values (declared type)"),
            ),
            (Some("DATE"), Some("t.k holds DATE values (declared type)")),
            (
                Some("STRING"),
                Some("t.k holds STRING values compared by binary collation"),
            ),
            (
                Some("STRING COLLATE ''"),
                Some("t.k holds STRING values compared by binary collation"),
            ),
            (
                None,
                Some("t.k compares by exact value: binary collation, no FLOAT64"),
            ),
            (Some("JSON"), Some("t.k compares by exact value")),
            (Some("STRING COLLATE 'und:ci'"), None),
            (Some("FLOAT64"), None),
            (Some("INTERVAL"), None),
        ] {
            let mut table = TableSchema::new(["k", "v"]).with_unique_key(["k"]);
            if let Some(ty) = ty {
                table = table.with_types([("k", ty)]);
            }
            let schema = ProverSchema::new().with_table("t", table);
            let opts = CanonOptions {
                schema: Some(&schema),
                ..CanonOptions::default()
            };
            let a = canonicalize_sql("SELECT DISTINCT k, v FROM t", &opts).unwrap();
            let b = canonicalize_sql("SELECT k, v FROM t", &opts).unwrap();
            assert_eq!(a.text == b.text, premise.is_some(), "{ty:?}");
            assert_eq!(
                a.assumptions.iter().any(|x| x.contains("is unique in")),
                premise.is_some(),
                "{ty:?}"
            );
            if let Some(premise) = premise {
                assert!(
                    a.assumptions.iter().any(|x| x.starts_with(premise)),
                    "{ty:?}: {:?}",
                    a.assumptions
                );
            }
        }
    }

    #[test]
    fn an_exact_key_is_preferred_over_an_untyped_one() {
        use crate::schema::TableSchema;
        let table = TableSchema::new(["k", "j", "v"])
            .with_unique_key(["k"])
            .with_unique_key(["j"])
            .with_types([("j", "INT64")]);
        let schema = ProverSchema::new().with_table("t", table);
        let opts = CanonOptions {
            schema: Some(&schema),
            ..CanonOptions::default()
        };
        let a = canonicalize_sql("SELECT DISTINCT k, j FROM t", &opts).unwrap();
        assert!(a
            .assumptions
            .iter()
            .any(|x| x == "(j) is unique in t (declared key)"));
        assert!(
            !a.assumptions.iter().any(|x| x.contains("exact value")),
            "{:?}",
            a.assumptions
        );
    }

    #[test]
    fn refuses_unmodeled_constructs() {
        for sql in [
            "SELECT x FROM UNNEST([1]) AS x WITH OFFSET AS x",
            "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
            "FROM t |> WHERE a > 1",
            "SELECT t FROM t",
        ] {
            assert!(canonicalize_sql(sql, &CanonOptions::default()).is_err(), "{sql}");
        }
    }

    #[test]
    fn null_rejection_analysis() {
        let p = kumosql_sql::parse_expr("b.y = 1").unwrap();
        assert!(rejects_null_row(&p, "b"));
        let p = kumosql_sql::parse_expr("b.y IS NULL OR a.x = 1").unwrap();
        assert!(!rejects_null_row(&p, "b"));
        let p = kumosql_sql::parse_expr("COALESCE(b.y, 0) = 0").unwrap();
        assert!(!rejects_null_row(&p, "b"));
        let p = kumosql_sql::parse_expr("NOT (b.y IS NULL)").unwrap();
        assert!(rejects_null_row(&p, "b"));
    }

    #[test]
    fn select_star_expands_case_insensitively_when_unambiguous() {
        use crate::schema::TableSchema;
        let lower =
            ProverSchema::new().with_table("proj.ds.orders", TableSchema::new(["c0", "c1"]));
        let upper =
            ProverSchema::new().with_table("PROJ.DS.ORDERS", TableSchema::new(["c0", "c1"]));
        for schema in [&lower, &upper] {
            let result = crate::prove_equivalent(
                "SELECT * FROM `PROJ.DS.ORDERS`",
                "SELECT c0, c1 FROM `PROJ.DS.ORDERS`",
                &crate::ProveOptions::default().with_schema(schema.clone()),
            );
            assert_eq!(
                result.status,
                crate::EquivalenceStatus::Proven,
                "{result:?}"
            );
        }
        // Ambiguous differing-case registrations refuse SELECT * expansion.
        let ambiguous = ProverSchema::new()
            .with_table("proj.ds.Orders", TableSchema::new(["c0", "c1"]))
            .with_table("proj.ds.orders", TableSchema::new(["c0", "c1"]));
        let result = crate::prove_equivalent(
            "SELECT * FROM `PROJ.DS.ORDERS`",
            "SELECT c0, c1 FROM `PROJ.DS.ORDERS`",
            &crate::ProveOptions::default().with_schema(ambiguous),
        );
        assert_ne!(
            result.status,
            crate::EquivalenceStatus::Proven,
            "{result:?}"
        );
    }
}
