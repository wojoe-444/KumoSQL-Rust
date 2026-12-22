//! Whether a query's result can depend on how ties are broken.
//!
//! BigQuery leaves the order of tied rows unspecified. Functions that give every peer the same
//! value (`RANK`, `DENSE_RANK`, `PERCENT_RANK`, `CUME_DIST`, aggregates over a whole partition or
//! a `RANGE` frame) are safe; positional ones (`ROW_NUMBER`, `NTILE`, `LAG`, `LEAD`,
//! `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`, aggregates over a `ROWS` frame) hand out values by
//! physical position. So do `LIMIT` without a total `ORDER BY`, `ANY_VALUE`, `MAX_BY`/`MIN_BY`,
//! `ARRAY_AGG`/`STRING_AGG` without a deciding `ORDER BY`, `ARRAY(SELECT ...)` without
//! `ORDER BY`, and approximate aggregates (`APPROX_*`).
//!
//! A site is deterministic when the rows cannot tie: its `PARTITION BY` and `ORDER BY` columns
//! cover a unique key of its input (a declared table key, the `GROUP BY` keys of a CTE or
//! subquery, the columns of a `DISTINCT`, or the partition that survives
//! `QUALIFY ROW_NUMBER() OVER (...) = 1`). A global aggregate has an empty key. Every such
//! judgement lists the key it rests on in
//! [`TieReport::judged_assuming`]. Everything else is reported as a [`TieFinding`] with a fix.
//!
//! # Functional dependencies
//!
//! With [`TieFacts`] the analysis also reads **functional dependencies** (declared, or derived from
//! keys, equi-joins to unique keys, constant filters and equality filters; see [`crate::fd`]):
//!
//! * a key counts as covered when it lies in the **closure** of the covered columns, so
//!   `ORDER BY customer_id` is total when `customer_id` determines the table's key;
//! * rows may still tie, but a tie is harmless when the tied rows are **indistinguishable**: every
//!   column the `SELECT` reads (its projection, window arguments and `QUALIFY`) lies in the closure
//!   of the `PARTITION BY` and `ORDER BY` columns. `ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY
//!   updated_at DESC) = 1` is then deterministic when `(order_id, updated_at) -> customer_id`, whichever
//!   tied row is numbered first. Excluded for multiple positional windows,
//!   aggregated selects and `SELECT *`;
//! * `ANY_VALUE(x)` is deterministic when the group's columns determine `x`, and an order-free
//!   `ARRAY_AGG`/`STRING_AGG` too (every element is the same value);
//! * `ORDER BY ... LIMIT` is deterministic when the ordering columns determine every output column.
//!
//! A functional dependency is **never** read as uniqueness: tied rows that are identical duplicates are
//! exactly the case the second rule covers, and it holds on them. A dependency with a scope applies
//! only when the query filters the table by the same conjuncts; SQL-matching determinants only when
//! the determinant is known non-`NULL`; the null-supplying side of an outer join only when the
//! determinant is `NOT NULL`. Float columns are not special-cased: values that compare equal but are
//! distinguishable (`0.0` and `-0.0`) are treated as equal, as `GROUP BY` does.

use std::collections::{HashMap, HashSet};

use kumosql_sql::ast::*;
use kumosql_sql::printer::{expr_to_sql, query_to_sql};
use kumosql_sql::sqlx::{parse_sqlx_config, SqlxSectionKind};
use serde::Serialize;

use crate::fd::{self, FdSet, FunctionalDependency, NamedRule, SourceFacts};

use crate::volatile::{
    base_name, classify, is_aggregate_call, Volatility, PEER_STABLE_WINDOWS, POSITIONAL_WINDOWS,
};

/// What kind of tie dependence a finding is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TieKind {
    Window,
    Limit,
    Aggregate,
    Approximate,
    Array,
}

/// One place whose result may change from run to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TieFinding {
    pub kind: TieKind,
    /// `ROW_NUMBER`, `LIMIT`, `ANY_VALUE`, ...
    pub function: String,
    /// `query`, `WITH name` or `subquery name`.
    pub location: String,
    pub detail: String,
    pub fix: String,
}

const UNORDERED_LIMIT: &str = "LIMIT without ORDER BY returns an arbitrary subset of the rows";
const UNORDERED_COLLECT: &str = "collects values in an unspecified order";

impl TieFinding {
    /// Whether the site's choice is between rows that tie on an ordering, which is what a same
    /// tie-breaking assumption speaks of. `ANY_VALUE`, an aggregate collecting without
    /// `ORDER BY` and a `LIMIT` without one choose with no ordering at all.
    pub(crate) fn breaks_ties(&self) -> bool {
        // arbitrary by definition, as a window function too
        if self.function == "ANY_VALUE" {
            return false;
        }
        match self.kind {
            TieKind::Window => true,
            TieKind::Limit => self.detail != UNORDERED_LIMIT,
            TieKind::Aggregate => !self.detail.ends_with(UNORDERED_COLLECT),
            TieKind::Approximate | TieKind::Array => false,
        }
    }
}

/// Every tie-dependent site of one query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TieReport {
    pub findings: Vec<TieFinding>,
    /// Sites examined (deterministic ones included).
    pub sites_checked: usize,
    /// Declared or derived keys deterministic verdicts rest on.
    pub judged_assuming: Vec<String>,
    /// Why the query could not be read.
    pub unsupported: Option<String>,
}

impl TieReport {
    /// No site depends on ties (and the query could be read).
    pub fn deterministic(&self) -> bool {
        self.unsupported.is_none() && self.findings.is_empty()
    }
}

/// What the analysis may assume about base tables. Names are looked up the way the prover looks up
/// tables (exact normalized name, else the one table that has the spelling as a suffix).
#[derive(Debug, Clone, Default)]
pub struct TieFacts {
    /// Unique keys (null-safe: no two rows agree on the key, `NULL` equal to `NULL`).
    pub unique_keys: HashMap<String, Vec<Vec<String>>>,
    /// `NOT NULL` columns. Needed to use a key or a dependency on the null-supplying side of an
    /// outer join.
    pub not_null: HashMap<String, Vec<String>>,
    /// Column types by table. Include tables without facts to disambiguate short names.
    pub types: HashMap<String, HashMap<String, String>>,
    /// Declared functional dependencies.
    pub functional_dependencies: HashMap<String, Vec<FunctionalDependency>>,
}

impl TieFacts {
    /// Unique keys only (what [`check_query_ties`] takes).
    pub fn with_unique_keys(unique_keys: &HashMap<String, Vec<Vec<String>>>) -> Self {
        TieFacts {
            unique_keys: unique_keys.clone(),
            ..TieFacts::default()
        }
    }
}

/// A literal SQLX output key. This is a premise, never an inferred base-table constraint.
pub(crate) struct SqlxKey {
    columns: Vec<String>,
    origin: &'static str,
}

pub(crate) fn sqlx_keys(sections: &[(SqlxSectionKind, String)]) -> Vec<SqlxKey> {
    let mut configs = sections
        .iter()
        .filter(|(kind, _)| *kind == SqlxSectionKind::Config);
    let (Some((_, text)), None) = (configs.next(), configs.next()) else {
        return Vec::new();
    };
    let Ok(config) = parse_sqlx_config(text) else {
        return Vec::new();
    };
    let mut keys = Vec::new();
    let mut add = |columns: Vec<String>, origin| {
        if !columns.is_empty() && columns.iter().all(|c| !c.trim().is_empty()) {
            keys.push(SqlxKey { columns, origin });
        }
    };
    add(config.assertions.unique_key, "assertions.uniqueKey");
    for columns in config.assertions.unique_keys {
        add(columns, "assertions.uniqueKeys");
    }
    add(config.unique_key, "uniqueKey (unchecked merge key)");
    keys
}

/// Analyse a query (SQLX interpolations are masked first).
pub fn check_tie_determinism(
    sql: &str,
    unique_keys: &HashMap<String, Vec<Vec<String>>>,
) -> TieReport {
    check_tie_determinism_with(sql, &TieFacts::with_unique_keys(unique_keys))
}

/// [`check_tie_determinism`] with declared functional dependencies and `NOT NULL` columns.
pub fn check_tie_determinism_with(sql: &str, facts: &TieFacts) -> TieReport {
    let parsed = crate::sqlx::Input::new(sql).and_then(|input| {
        let q = kumosql_sql::parse_query(&input.sql).map_err(|e| format!("parse error: {e}"))?;
        let mut report = check_query_ties_with_keys(&q, facts, &input.output_keys());
        if input.dynamic_for_ties() {
            report.unsupported = Some(crate::sqlx::DYNAMIC.into());
        }
        Ok(report)
    });
    parsed.unwrap_or_else(|e| TieReport {
        unsupported: Some(e),
        ..TieReport::default()
    })
}

/// Analyse a parsed query.
pub fn check_query_ties(q: &Query, unique_keys: &HashMap<String, Vec<Vec<String>>>) -> TieReport {
    check_query_ties_with(q, &TieFacts::with_unique_keys(unique_keys))
}

/// For each window of `query` whose result can depend on tied rows: a read-only query that counts
/// the groups of rows tying on its `PARTITION BY` and `ORDER BY` (`tied_groups`, 0 when none tie,
/// so the data leaves that window no choice). Windows in `WITH` entries, set operation branches and
/// derived tables are included. Empty when the analysis finds no tie dependence, or for a window
/// whose rows are groups.
pub fn tie_check_sql(query: &Query) -> Vec<String> {
    if check_query_ties(query, &Default::default()).deterministic() {
        return Vec::new();
    }
    let mut out = Vec::new();
    tie_checks_of(query, &[], false, &mut out);
    out
}

fn tie_checks_of(query: &Query, outer: &[Cte], recursive: bool, out: &mut Vec<String>) {
    let mut ctes = outer.to_vec();
    let mut recursive = recursive;
    if let Some(with) = &query.with {
        recursive |= with.recursive;
        for cte in &with.ctes {
            tie_checks_of(&cte.query, &ctes, recursive, out);
            ctes.push(cte.clone());
        }
    }
    tie_checks_in(&query.body, &ctes, recursive, out);
}

fn tie_checks_in(body: &SetExpr, ctes: &[Cte], recursive: bool, out: &mut Vec<String>) {
    match body {
        SetExpr::Select(select) => {
            for from in &select.from {
                let relations =
                    std::iter::once(&from.relation).chain(from.joins.iter().map(|j| &j.relation));
                for relation in relations {
                    if let TableFactor::Derived { subquery, .. } = relation {
                        tie_checks_of(subquery, ctes, recursive, out);
                    }
                }
            }
            tie_checks_of_select(select, ctes, recursive, out);
        }
        SetExpr::Query(query) => tie_checks_of(query, ctes, recursive, out),
        SetExpr::SetOperation { left, right, .. } => {
            tie_checks_in(left, ctes, recursive, out);
            tie_checks_in(right, ctes, recursive, out);
        }
        _ => {}
    }
}

fn tie_checks_of_select(select: &Select, ctes: &[Cte], recursive: bool, out: &mut Vec<String>) {
    // a grouped query's windows read the groups, not the rows of FROM
    if select.from.is_empty() || select.group_by.is_some() || select.having.is_some() {
        return;
    }
    let mut windows: Vec<Vec<Expr>> = Vec::new();
    let items = select.projection.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    });
    for expr in items.chain(&select.qualify) {
        expr.walk_shallow(&mut |e| {
            if let Expr::Function(f) = e {
                let name = f
                    .name
                    .0
                    .last()
                    .map_or(String::new(), |p| p.value.to_uppercase());
                let spec = match &f.over {
                    Some(WindowType::Spec(spec)) => Some(spec),
                    Some(WindowType::Named(name)) => select
                        .window
                        .iter()
                        .find(|w| w.name.value.eq_ignore_ascii_case(&name.value))
                        .map(|w| &w.spec),
                    None => None,
                };
                if let Some(spec) = spec.filter(|s| {
                    let by_position = matches!(
                        name.as_str(),
                        "ROW_NUMBER"
                            | "NTILE"
                            | "LAG"
                            | "LEAD"
                            | "FIRST_VALUE"
                            | "LAST_VALUE"
                            | "NTH_VALUE"
                            | "ARRAY_AGG"
                            | "STRING_AGG"
                    );
                    let by_rows = s
                        .frame
                        .as_ref()
                        .is_some_and(|f| f.units == FrameUnits::Rows);
                    s.base.is_none() && (by_position || by_rows)
                }) {
                    let keys: Vec<Expr> = spec
                        .partition_by
                        .iter()
                        .chain(spec.order_by.iter().map(|o| &o.expr))
                        .cloned()
                        .collect();
                    if !windows.contains(&keys) {
                        windows.push(keys);
                    }
                }
            }
            true
        });
    }
    for keys in windows {
        let Ok(mut grouped) =
            kumosql_sql::parse_query("SELECT COUNT(*) AS tied_rows FROM t HAVING COUNT(*) > 1")
        else {
            continue;
        };
        let Ok(mut count) =
            kumosql_sql::parse_query("SELECT COUNT(*) AS tied_groups FROM (SELECT 1) AS ties")
        else {
            continue;
        };
        let SetExpr::Select(inner) = &mut grouped.body else {
            continue;
        };
        inner.from = select.from.clone();
        inner.where_clause = select.where_clause.clone();
        if !keys.is_empty() {
            inner.group_by = Some(GroupBy::Items(
                (1..=keys.len())
                    .map(|i| GroupByItem::Expr(Expr::Literal(Literal::int(i as i64))))
                    .collect(),
            ));
            for (i, key) in keys.into_iter().enumerate() {
                inner.projection.insert(
                    i,
                    SelectItem::expr(key, Some(&format!("tie_key_{}", i + 1))),
                );
            }
        }
        let SetExpr::Select(outer) = &mut count.body else {
            continue;
        };
        let Some(TableFactor::Derived { subquery, .. }) =
            outer.from.first_mut().map(|f| &mut f.relation)
        else {
            continue;
        };
        **subquery = grouped;
        if !ctes.is_empty() {
            count.with = Some(With {
                recursive,
                ctes: ctes.to_vec(),
            });
        }
        let sql = query_to_sql(&count);
        if !out.contains(&sql) {
            out.push(sql);
        }
    }
}

/// [`check_query_ties`] with declared functional dependencies and `NOT NULL` columns.
pub fn check_query_ties_with(q: &Query, facts: &TieFacts) -> TieReport {
    check_query_ties_with_keys(q, facts, &[])
}

pub(crate) fn check_query_ties_with_keys(
    q: &Query,
    facts: &TieFacts,
    keys: &[SqlxKey],
) -> TieReport {
    // Resolve a single table across all kinds of evidence, including tables without keys.
    let mut schema = crate::schema::ProverSchema::new();
    for (name, keys) in &facts.unique_keys {
        let mut table = crate::schema::TableSchema::default();
        for key in keys {
            table = table.with_unique_key(key);
        }
        schema.add_table(name, table);
    }
    for (name, cols) in &facts.not_null {
        schema.add_table(
            name,
            crate::schema::TableSchema::default().with_not_null(cols),
        );
    }
    for (name, deps) in &facts.functional_dependencies {
        let mut table = crate::schema::TableSchema::default();
        for dep in deps {
            table = table.with_functional_dependency(dep.clone());
        }
        schema.add_table(name, table);
    }
    for (name, types) in &facts.types {
        schema.add_table(
            name,
            crate::schema::TableSchema::default().with_types(types),
        );
    }
    let mut a = Analyzer {
        schema,
        report: TieReport::default(),
        ctes: Vec::new(),
        last_out: None,
    };
    a.query(q, "query", keys);
    a.report.judged_assuming = crate::util::dedup(a.report.judged_assuming);
    a.report
}

/// A key: a set of elements (`alias.column` or expression text), with what it rests on.
#[derive(Debug, Clone)]
struct Key {
    elements: HashSet<String>,
    basis: String,
}

impl SqlxKey {
    pub(crate) fn premise(&self) -> String {
        format!(
            "SQLX {} assumes output ({}) is unique, including NULLs",
            self.origin,
            self.columns.join(", ")
        )
    }

    fn window_key(&self, s: &Select, sources: &[Source]) -> Option<Key> {
        if s.select_as.is_some() {
            return None;
        }
        let aliases: Vec<_> = sources.iter().map(|src| src.alias.clone()).collect();
        let star = passthrough_star(s, sources);
        let mut elements = HashSet::new();
        for name in &self.columns {
            let column = if let Some(expr) = output_expr(s, name) {
                fd::column_element(expr, &aliases)?
            } else {
                let (prefix, options) = star.as_ref()?;
                if !passes_column(options, name)
                    || s.projection.iter().any(|i| {
                        i.output_name()
                            .is_some_and(|n| n.eq_ignore_ascii_case(name))
                    })
                {
                    return None;
                }
                format!("{prefix}{}", name.to_lowercase())
            };
            elements.insert(column);
        }
        Some(Key {
            elements,
            basis: self.premise(),
        })
    }
}

#[derive(Debug, Clone)]
struct Source {
    alias: String,
    keys: Vec<Key>,
    /// What the dependency analysis may use about this source.
    facts: SourceFacts,
}

/// What a query's output offers the query that reads it.
#[derive(Debug, Clone, Default)]
struct OutInfo {
    /// Dependencies between output columns (names lower-case).
    rules: Vec<NamedRule>,
    /// Every output column name, when they are all known.
    names: Option<Vec<String>>,
}

/// A CTE's name, output keys and output dependencies.
type CteEntry = (String, Vec<Key>, Vec<NamedRule>);

struct Analyzer {
    schema: crate::schema::ProverSchema,
    report: TieReport,
    /// CTE name -> output keys (column names) and dependencies per scope.
    ctes: Vec<Vec<CteEntry>>,
    /// The output of the query analysed last.
    last_out: Option<OutInfo>,
}

impl Analyzer {
    fn cte_info(&self, name: &str) -> Option<(Vec<Key>, Vec<NamedRule>)> {
        for scope in self.ctes.iter().rev() {
            if let Some((_, k, r)) = scope.iter().find(|(n, _, _)| n == name) {
                return Some((k.clone(), r.clone()));
            }
        }
        None
    }

    /// Analyse a query; returns its output keys (as output column names).
    fn query(&mut self, q: &Query, location: &str, output_keys: &[SqlxKey]) -> Vec<Key> {
        if !q.pipes.is_empty() {
            self.report.unsupported = Some("pipe syntax".into());
            return Vec::new();
        }
        let pushed = if let Some(with) = &q.with {
            self.ctes.push(Vec::new());
            for cte in &with.ctes {
                let name = cte.name.value.to_lowercase();
                let keys = self.query(&cte.query, &format!("WITH {}", cte.name.value), &[]);
                let out = self.last_out.take().unwrap_or_default();
                self.ctes
                    .last_mut()
                    .expect("scope")
                    .push((name, keys, out.rules));
            }
            true
        } else {
            false
        };
        let (keys, scope) = match &q.body {
            SetExpr::Select(s) if q.limit.is_none() && !s.distinct && s.qualify.is_none() => {
                self.select(s, location, output_keys)
            }
            _ => self.set_expr(&q.body, location),
        };
        let out = self.last_out.take().unwrap_or_default();
        if let Some(limit) = &q.limit {
            let _ = limit;
            self.report.sites_checked += 1;
            if q.order_by.is_empty() {
                let one_row = matches!(&q.body, SetExpr::Select(s) if is_global_aggregate(s));
                if !one_row {
                    self.finding(
                        TieKind::Limit,
                        "LIMIT",
                        location,
                        UNORDERED_LIMIT,
                        "add an ORDER BY over a unique key of the result",
                    );
                }
            } else {
                let names: HashSet<String> = q
                    .order_by
                    .iter()
                    .filter_map(|o| order_output_name(&o.expr, &q.body))
                    .collect();
                let mut out_fds = FdSet::new();
                for r in &out.rules {
                    out_fds.add(
                        r.determinant.iter().cloned(),
                        r.dependent.iter().cloned(),
                        r.premise.clone(),
                    );
                }
                let closure = out_fds.closure(names.iter().cloned());
                match keys
                    .iter()
                    .find(|k| k.elements.iter().all(|e| closure.contains(e)))
                {
                    Some(k) => {
                        self.report.judged_assuming.push(k.basis.clone());
                        let goals: Vec<String> = k.elements.iter().cloned().collect();
                        self.report.judged_assuming.extend(closure.explain(&goals));
                    }
                    // For a nested LIMIT a consumer can observe the chosen
                    // representative (e.g. collated strings). Ordering by all
                    // names alone supplies no key or dependency evidence.
                    None if out.names.as_ref().is_some_and(|n| {
                        !n.is_empty()
                            && n.iter().all(|c| closure.contains(c))
                            && (location == "query" || !closure.explain(n).is_empty())
                    }) =>
                    {
                        self.report.judged_assuming.push(
                            "rows tied on the ORDER BY are identical in every output column"
                                .to_string(),
                        );
                        let goals = out.names.clone().unwrap_or_default();
                        self.report.judged_assuming.extend(closure.explain(&goals));
                    }
                    None => {
                        let order: Vec<String> =
                            q.order_by.iter().map(|o| expr_to_sql(&o.expr)).collect();
                        self.finding(
                            TieKind::Limit,
                            "LIMIT",
                            location,
                            &format!(
                                "rows tied on ORDER BY {} may fall on either side of the LIMIT",
                                order.join(", ")
                            ),
                            "extend the ORDER BY with columns that are unique in the result",
                        );
                    }
                }
            }
        }
        let _ = scope;
        if pushed {
            self.ctes.pop();
        }
        self.last_out = Some(out);
        keys
    }

    fn set_expr(&mut self, b: &SetExpr, location: &str) -> (Vec<Key>, Vec<Source>) {
        match b {
            SetExpr::Select(s) => self.select(s, location, &[]),
            SetExpr::Query(q) => (self.query(q, location, &[]), Vec::new()),
            SetExpr::SetOperation {
                op,
                quantifier,
                left,
                right,
                ..
            } => {
                let (_, _) = self.set_expr(left, location);
                let (_, _) = self.set_expr(right, location);
                self.last_out = None;
                let distinct = *quantifier == SetQuantifier::Distinct || *op != SetOperator::Union;
                let cols = crate::canonical::output_columns(&Query::from_body(b.clone()));
                let keys = match cols {
                    Some(c) if distinct && c.iter().all(|x| !x.is_empty()) => vec![Key {
                        elements: c.into_iter().collect(),
                        basis: format!("{} DISTINCT rows are unique", op.keyword()),
                    }],
                    _ => Vec::new(),
                };
                (keys, Vec::new())
            }
            SetExpr::From(_) => {
                self.report.unsupported = Some("pipe syntax".into());
                (Vec::new(), Vec::new())
            }
        }
    }

    fn factor(&mut self, f: &TableFactor, out: &mut Vec<Source>, location: &str) {
        match f {
            TableFactor::Table {
                name,
                alias,
                system_time,
                ..
            } => {
                let a = alias
                    .as_ref()
                    .map(|x| x.value.to_lowercase())
                    .unwrap_or_else(|| name.base_name().to_lowercase());
                let parts = name.parts();
                let cte = if parts.len() == 1 {
                    self.cte_info(&parts[0].to_lowercase())
                } else {
                    None
                };
                let (keys, facts) = match cte {
                    Some((k, rules)) => {
                        let facts = derived_facts(&a, format!("WITH {}", parts[0]), &k, &rules);
                        let keys = k
                            .into_iter()
                            .map(|k| Key {
                                elements: k.elements.iter().map(|e| format!("{a}.{e}")).collect(),
                                basis: k.basis,
                            })
                            .collect();
                        (keys, facts)
                    }
                    None => {
                        let label = name.dotted();
                        // A snapshot need not meet the declarations about the current table.
                        let table = if system_time.is_some() {
                            None
                        } else {
                            self.schema.table(&label)
                        };
                        // Without keys or dependencies through a FLOAT64, INTERVAL or collated
                        // column: ties compare values the way BigQuery does, which makes distinct
                        // values of those types peers. Nor are such columns dependents here: tied
                        // rows that agree on one ('A' and 'a') can still show different values.
                        let mut facts = SourceFacts::base(a.clone(), label, table);
                        let types = facts.types.clone();
                        for d in &mut facts.declared {
                            d.dependent.retain(|c| {
                                types.get(&c.to_lowercase()).is_none_or(|t| {
                                    crate::schema::key_comparison(c, Some(t))
                                        != crate::schema::KeyComparison::Inexact
                                })
                            });
                        }
                        facts.declared.retain(|d| !d.dependent.is_empty());
                        let keys = facts
                            .keys
                            .iter()
                            .map(|(cols, basis)| Key {
                                elements: cols.iter().map(|c| format!("{a}.{c}")).collect(),
                                basis: basis.clone(),
                            })
                            .collect();
                        (keys, facts)
                    }
                };
                out.push(Source {
                    alias: a,
                    keys,
                    facts,
                });
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let a = alias
                    .as_ref()
                    .map(|x| x.value.to_lowercase())
                    .unwrap_or_default();
                let label = if a.is_empty() {
                    "subquery".to_string()
                } else {
                    format!("subquery {a}")
                };
                let _ = location;
                let keys = self.query(subquery, &label, &[]);
                let rules = self.last_out.take().unwrap_or_default().rules;
                let facts = derived_facts(&a, label.clone(), &keys, &rules);
                out.push(Source {
                    alias: a.clone(),
                    keys: keys
                        .into_iter()
                        .map(|k| Key {
                            elements: k.elements.iter().map(|e| format!("{a}.{e}")).collect(),
                            basis: k.basis,
                        })
                        .collect(),
                    facts,
                });
            }
            TableFactor::NestedJoin { table, .. } => {
                self.factor(&table.relation, out, location);
                for j in &table.joins {
                    self.factor(&j.relation, out, location);
                }
            }
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                // A direct expansion without positions observes only the bag.
                // Still inspect the subquery for LIMIT, windows and nested ties.
                if let (None, Expr::ArraySubquery(q)) = (with_offset, array.unnested()) {
                    self.query(q, "subquery", &[]);
                } else {
                    self.subqueries(array);
                }
                out.push(opaque_source(
                    alias
                        .as_ref()
                        .map(|x| x.value.to_lowercase())
                        .unwrap_or_default(),
                ));
            }
            TableFactor::TableFunction { alias, .. } => out.push(opaque_source(
                alias
                    .as_ref()
                    .map(|x| x.value.to_lowercase())
                    .unwrap_or_default(),
            )),
            TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. }
            | TableFactor::Align { alias, .. } => out.push(opaque_source(
                alias
                    .as_ref()
                    .map(|x| x.value.to_lowercase())
                    .unwrap_or_default(),
            )),
        }
    }

    fn select(
        &mut self,
        s: &Select,
        location: &str,
        output_keys: &[SqlxKey],
    ) -> (Vec<Key>, Vec<Source>) {
        let mut sources = Vec::new();
        for t in &s.from {
            self.factor(&t.relation, &mut sources, location);
            for j in &t.joins {
                self.factor(&j.relation, &mut sources, location);
            }
        }
        if !s.window.is_empty() {
            self.report.unsupported = Some("named windows".into());
        }
        // dependencies of the joined input
        let layout = fd::from_layout(s);
        let facts: Vec<SourceFacts> = sources
            .iter()
            .enumerate()
            .map(|(i, src)| {
                let mut f = src.facts.clone();
                match layout.get(i) {
                    Some((kind, on, null_supplied, opaque)) if layout.len() == sources.len() => {
                        f.join_kind = *kind;
                        f.on = on.clone();
                        f.null_supplied = *null_supplied;
                        f.opaque = f.opaque || *opaque;
                    }
                    _ => f.opaque = true,
                }
                f
            })
            .collect();
        let fds = fd::select_rules(s, &facts);
        // keys of the joined input: one key per source, combined
        let mut input: Vec<Key> = vec![Key {
            elements: HashSet::new(),
            basis: String::new(),
        }];
        for src in &sources {
            let mut next = Vec::new();
            for k in &input {
                for sk in &src.keys {
                    let mut elements = k.elements.clone();
                    elements.extend(sk.elements.iter().cloned());
                    let basis = if k.basis.is_empty() {
                        sk.basis.clone()
                    } else {
                        format!("{}; {}", k.basis, sk.basis)
                    };
                    next.push(Key { elements, basis });
                }
            }
            input = next.into_iter().take(16).collect();
        }
        if sources.is_empty() {
            input = vec![Key {
                elements: HashSet::new(),
                basis: "a SELECT without FROM returns one row".into(),
            }];
        }
        let group = grouping_elements(s, &sources);
        let aggregated = s.group_by.is_some()
            || s.projection.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)));
        // rows windows see: grouped rows when the select aggregates
        let mut window_keys: Vec<Key> = if aggregated {
            match &group {
                Some(g) => vec![Key {
                    elements: g.iter().cloned().collect(),
                    basis: "GROUP BY keys are unique per group".into(),
                }],
                None if s.group_by.is_none() => vec![Key {
                    elements: HashSet::new(),
                    basis: "a global aggregate returns at most one row".into(),
                }],
                None => Vec::new(),
            }
        } else {
            input.clone()
        };
        // Unlike a schema key, an output claim only constrains the rows of this
        // final SELECT. It cannot justify choices inside a CTE or subquery.
        window_keys.extend(output_keys.iter().filter_map(|k| k.window_key(s, &sources)));
        let one_row_per_group = match &group {
            Some(g) => {
                let set: HashSet<String> = g.iter().cloned().collect();
                input.iter().find(|k| k.elements.is_subset(&set)).cloned()
            }
            None => None,
        };
        let mut exprs: Vec<&Expr> = Vec::new();
        for item in &s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                exprs.push(expr);
            }
        }
        exprs.extend(s.having.iter());
        exprs.extend(s.qualify.iter());
        // every column the select reads after the rows are ordered (a plain select only)
        let reads: Option<Vec<Expr>> = {
            let plain = !aggregated
                && s.projection
                    .iter()
                    .all(|i| matches!(i, SelectItem::Expr { .. }));
            let mut cols = Vec::new();
            let mut ok = plain;
            let mut positional_windows = 0;
            for e in s
                .projection
                .iter()
                .filter_map(|i| match i {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                })
                .chain(s.qualify.iter())
            {
                // a volatile or unknown call makes tied rows distinguishable
                let scan = crate::volatile::scan_expr(e);
                if crate::util::contains_subquery(e)
                    || !scan.per_row.is_empty()
                    || !scan.routines.is_empty()
                    || !scan.approximate.is_empty()
                {
                    ok = false;
                }
                crate::util::visit_shallow(e, &mut |x| {
                    if let Expr::Function(f) = x {
                        if let Some(WindowType::Spec(spec)) = &f.over {
                            if position_sensitive(base_name(&f.upper_name()), spec) {
                                positional_windows += 1;
                            }
                        }
                    }
                    if matches!(x, Expr::Identifier(_) | Expr::CompoundIdentifier(_)) {
                        cols.push(x.clone());
                    }
                });
            }
            // Independent tie permutations can change the pairing of positions.
            (ok && positional_windows <= 1).then_some(cols)
        };
        for e in exprs.clone() {
            self.calls(
                e,
                &sources,
                &window_keys,
                &group,
                one_row_per_group.as_ref(),
                &fds,
                reads.as_deref(),
                location,
            );
        }
        if let Some(w) = &s.where_clause {
            self.subqueries(w);
        }
        for t in &s.from {
            for j in &t.joins {
                if let JoinConstraint::On(e) = &j.constraint {
                    self.subqueries(e);
                }
            }
        }
        // output keys
        let names: Vec<Option<String>> = s
            .projection
            .iter()
            .map(|i| i.output_name().map(|n| n.to_lowercase()))
            .collect();
        let mut out_keys = Vec::new();
        let unambiguous = |name: &str| names.iter().flatten().filter(|n| *n == name).count() == 1;
        if s.distinct && names.iter().all(|n| n.as_deref().is_some_and(unambiguous)) {
            out_keys.push(Key {
                elements: names.iter().flatten().cloned().collect(),
                basis: "SELECT DISTINCT rows are unique".into(),
            });
        }
        let projected: Vec<(String, String)> = s
            .projection
            .iter()
            .filter_map(|i| match i {
                SelectItem::Expr { expr, .. } => {
                    Some((element(expr, &sources), i.output_name()?.to_lowercase()))
                }
                _ => None,
            })
            .collect();
        // `SELECT *` over one source passes its columns through under their names
        let star_source = passthrough_star(s, &sources);
        let map_key = |k: &Key| -> Option<Key> {
            let mut elements = HashSet::new();
            for e in &k.elements {
                if let Some((_, name)) = projected.iter().find(|(x, _)| x == e) {
                    if !unambiguous(name) {
                        return None;
                    }
                    elements.insert(name.clone());
                } else {
                    let (prefix, options) = star_source.as_ref()?;
                    let name = e.strip_prefix(prefix)?;
                    if !passes_column(options, name) || names.iter().flatten().any(|n| n == name) {
                        return None;
                    }
                    elements.insert(name.to_string());
                }
            }
            Some(Key {
                elements,
                basis: k.basis.clone(),
            })
        };
        out_keys.extend(window_keys.iter().filter_map(map_key));
        // QUALIFY runs after *all* windows in this select. It can supply a key to a
        // consumer, never to itself or to a sibling window.
        if let Some(qualify) = &s.qualify {
            for conjunct in crate::util::split_conjuncts(qualify) {
                if let Some(key) = row_number_key(&conjunct, s, &sources)
                    .as_ref()
                    .and_then(map_key)
                {
                    out_keys.push(key);
                }
            }
        }
        // what the output exposes to a query that reads it
        let all_named = s
            .projection
            .iter()
            .all(|i| matches!(i, SelectItem::Expr { .. }) && i.output_name().is_some());
        let exposed: Vec<(String, String)> = projected.clone();
        self.last_out = Some(OutInfo {
            rules: fds.project(&exposed),
            names: all_named.then(|| projected.iter().map(|(_, n)| n.clone()).collect()),
        });
        (out_keys, sources)
    }

    #[allow(clippy::too_many_arguments)]
    fn calls(
        &mut self,
        e: &Expr,
        sources: &[Source],
        window_keys: &[Key],
        group: &Option<Vec<String>>,
        one_row: Option<&Key>,
        fds: &FdSet,
        reads: Option<&[Expr]>,
        location: &str,
    ) {
        let aliases: Vec<String> = sources.iter().map(|s| s.alias.clone()).collect();
        let column_of = |c: &Expr| fd::column_element(c, &aliases);
        // an expression is determined by the closure: a determined element, or a deterministic
        // function of determined columns
        let determined = |closure: &fd::Closure, x: &Expr| -> bool {
            closure.contains(&element(x, sources)) || closure.determines_expr(x, &column_of)
        };
        // the elements a judgement about `x` rests on, for the premise path
        let goals_of = |x: &Expr| -> Vec<String> {
            let mut goals = vec![element(x, sources)];
            crate::util::visit_shallow(x, &mut |c| {
                if let Some(el) = column_of(c) {
                    goals.push(el);
                }
            });
            goals
        };
        let mut found: Vec<Function> = Vec::new();
        crate::util::visit_shallow(e, &mut |x| {
            if let Expr::Function(f) = x {
                found.push((**f).clone());
            }
        });
        self.subqueries(e);
        for f in found {
            let name = f.upper_name();
            let base = base_name(&name).to_string();
            let text = expr_to_sql(&Expr::Function(Box::new(f.clone())));
            if let Some(over) = &f.over {
                self.report.sites_checked += 1;
                let WindowType::Spec(spec) = over else {
                    self.report.unsupported = Some("named windows".into());
                    continue;
                };
                if !position_sensitive(&base, spec) {
                    continue;
                }
                let mut covered: HashSet<String> = spec
                    .partition_by
                    .iter()
                    .map(|p| element(p, sources))
                    .collect();
                // A collation can make distinct values peers.
                covered.extend(
                    spec.order_by
                        .iter()
                        .filter(|o| o.collate.is_none())
                        .map(|o| element(&o.expr, sources)),
                );
                // So can a declared FLOAT64, INTERVAL or collated type.
                covered.retain(|el| !compares_inexactly(el, sources));
                let closure = fds.closure(covered.iter().cloned());
                // Tied rows are interchangeable when every column the query reads is determined by
                // the PARTITION BY / ORDER BY columns. A query that reads nothing beyond those
                // columns themselves is still reported, as before: this relaxation is for
                // dependencies, so it applies only when at least one read column needs a rule.
                let tied_rows_identical = reads.is_some_and(|cols| {
                    cols.iter()
                        .all(|c| column_of(c).is_some_and(|el| closure.contains(&el)))
                        && cols
                            .iter()
                            .any(|c| column_of(c).is_some_and(|el| !covered.contains(&el)))
                });
                match window_keys
                    .iter()
                    .find(|k| k.elements.iter().all(|x| closure.contains(x)))
                {
                    Some(k) => {
                        self.report.judged_assuming.push(k.basis.clone());
                        let goals: Vec<String> = k.elements.iter().cloned().collect();
                        self.report.judged_assuming.extend(closure.explain(&goals));
                    }
                    None if tied_rows_identical => {
                        self.report.judged_assuming.push(format!(
                            "rows tied on {base}'s PARTITION BY and ORDER BY are identical in every column the query reads, so which of them is numbered first does not change the result"
                        ));
                        let goals: Vec<String> = reads
                            .unwrap_or_default()
                            .iter()
                            .filter_map(&column_of)
                            .collect();
                        self.report.judged_assuming.extend(closure.explain(&goals));
                    }
                    None => {
                        let order: Vec<String> =
                            spec.order_by.iter().map(|o| expr_to_sql(&o.expr)).collect();
                        let detail = if order.is_empty() {
                            format!("{text}: without ORDER BY every row of a partition is a tie")
                        } else {
                            format!("{text}: rows tied on ORDER BY {} get positions in an unspecified order", order.join(", "))
                        };
                        self.finding(TieKind::Window, &base, location, &detail, "add a unique key of the rows to the window's ORDER BY (or PARTITION BY)");
                    }
                }
                continue;
            }
            if !is_aggregate_call(&f) && classify(&name) != Volatility::Approximate {
                continue;
            }
            let group_elements: HashSet<String> =
                group.clone().unwrap_or_default().into_iter().collect();
            match classify(&name) {
                Volatility::Approximate => {
                    self.report.sites_checked += 1;
                    self.finding(TieKind::Approximate, &base, location, &format!("{text} is approximate and may vary between runs"), "use the exact aggregate (COUNT(DISTINCT ...), PERCENTILE_CONT, ...) when the result must be stable");
                }
                Volatility::OrderDependent => {
                    self.report.sites_checked += 1;
                    if let Some(k) = one_row {
                        self.report.judged_assuming.push(k.basis.clone());
                        continue;
                    }
                    let arg_expr: Option<&Expr> = f.args.iter().find_map(|a| match a {
                        FunctionArg::Expr(x) => Some(x),
                        _ => None,
                    });
                    let arg = arg_expr.map(|x| element(x, sources));
                    let group_closure = fds.closure(group_elements.iter().cloned());
                    match base.as_str() {
                        "ANY_VALUE" => {
                            if arg.as_ref().is_some_and(|a| group_elements.contains(a)) {
                                continue;
                            }
                            if let Some(x) = arg_expr.filter(|x| determined(&group_closure, x)) {
                                self.report
                                    .judged_assuming
                                    .extend(group_closure.explain(&goals_of(x)));
                                continue;
                            }
                            self.finding(
                                TieKind::Aggregate,
                                &base,
                                location,
                                &format!("{text} may return a different row's value on each run"),
                                "use MIN or MAX, or GROUP BY the column",
                            );
                        }
                        "ARRAY_AGG" | "STRING_AGG" | "ARRAY_CONCAT_AGG" => {
                            if f.order_by.is_empty() {
                                // every collected value is the same when the group determines it
                                if let Some(x) = arg_expr.filter(|x| determined(&group_closure, x))
                                {
                                    self.report
                                        .judged_assuming
                                        .extend(group_closure.explain(&goals_of(x)));
                                    continue;
                                }
                                self.finding(TieKind::Aggregate, &base, location, &format!("{text} {UNORDERED_COLLECT}"), "add ORDER BY inside the aggregate over a unique key of the group's rows");
                                continue;
                            }
                            let order: HashSet<String> = f
                                .order_by
                                .iter()
                                .map(|o| element(&o.expr, sources))
                                .collect();
                            if arg.as_ref().is_some_and(|a| order.contains(a)) {
                                continue;
                            }
                            let mut covered = order.clone();
                            covered.extend(group_elements.iter().cloned());
                            let closure = fds.closure(covered.iter().cloned());
                            if let Some(k) = window_keys_input(sources)
                                .iter()
                                .find(|k| k.elements.iter().all(|x| closure.contains(x)))
                            {
                                self.report.judged_assuming.push(k.basis.clone());
                                let goals: Vec<String> = k.elements.iter().cloned().collect();
                                self.report.judged_assuming.extend(closure.explain(&goals));
                            } else if let Some(x) = arg_expr.filter(|x| determined(&closure, x)) {
                                // tied rows collect the same value: the sequence of values is fixed
                                self.report
                                    .judged_assuming
                                    .extend(closure.explain(&goals_of(x)));
                            } else {
                                self.finding(TieKind::Aggregate, &base, location, &format!("{text}: values tied on its ORDER BY may be collected in either order"), "extend the aggregate's ORDER BY with a unique key");
                            }
                        }
                        _ => self.finding(
                            TieKind::Aggregate,
                            &base,
                            location,
                            &format!("{text} picks a row among ties"),
                            "break ties with a unique key, or aggregate with MIN/MAX",
                        ),
                    }
                }
                _ => {}
            }
        }
    }

    fn subqueries(&mut self, e: &Expr) {
        let mut queries: Vec<(Query, bool)> = Vec::new();
        crate::util::visit_shallow(e, &mut |x| match x {
            Expr::Subquery(q) | Expr::Exists(q) => queries.push(((**q).clone(), false)),
            Expr::ArraySubquery(q) => queries.push(((**q).clone(), true)),
            Expr::InSubquery { subquery, .. } => queries.push(((**subquery).clone(), false)),
            _ => {}
        });
        for (q, array) in queries {
            let keys = self.query(&q, "subquery", &[]);
            if array {
                self.report.sites_checked += 1;
                if q.order_by.is_empty() {
                    self.finding(TieKind::Array, "ARRAY", "subquery", "ARRAY(SELECT ...) without ORDER BY builds its elements in an unspecified order", "add ORDER BY to the subquery");
                } else {
                    let names: HashSet<String> = q
                        .order_by
                        .iter()
                        .filter_map(|o| order_output_name(&o.expr, &q.body))
                        .collect();
                    match keys.iter().find(|k| k.elements.is_subset(&names)) {
                        Some(k) => self.report.judged_assuming.push(k.basis.clone()),
                        None => self.finding(
                            TieKind::Array,
                            "ARRAY",
                            "subquery",
                            "ARRAY(SELECT ... ORDER BY ...) with ties on the ordering",
                            "order by a unique key of the subquery's rows",
                        ),
                    }
                }
            }
        }
    }

    fn finding(&mut self, kind: TieKind, function: &str, location: &str, detail: &str, fix: &str) {
        let f = TieFinding {
            kind,
            function: function.to_string(),
            location: location.to_string(),
            detail: detail.to_string(),
            fix: fix.to_string(),
        };
        if !self.report.findings.contains(&f) {
            self.report.findings.push(f);
        }
    }
}

/// Resolve one unambiguous output name. A star could introduce another column
/// with that name, so do not guess which one an alias reference denotes.
fn output_expr<'a>(s: &'a Select, name: &str) -> Option<&'a Expr> {
    if s.projection.iter().any(SelectItem::is_star) {
        return None;
    }
    let mut matches = s.projection.iter().filter(|i| {
        i.output_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    });
    match (matches.next()?, matches.next()) {
        (SelectItem::Expr { expr, .. }, None) => Some(expr),
        _ => None,
    }
}

fn grouping_elements(s: &Select, sources: &[Source]) -> Option<Vec<String>> {
    match s.group_by.as_ref()? {
        GroupBy::Items(items) => items
            .iter()
            .map(|item| {
                let GroupByItem::Expr(e) = item else {
                    return None;
                };
                // A bare grouping alias denotes the projected expression. An ordinal
                // already indexes the projection and must not be resolved twice.
                let expr = match e.unnested() {
                    Expr::Identifier(id) if fd::shadows_input(e, s) => output_expr(s, &id.value)?,
                    _ => fd::grouping_expr(e, s)?,
                };
                Some(element(expr, sources))
            })
            .collect(),
        GroupBy::All => {
            // Only infer the simple column case. In particular, an unexpanded
            // star might add a grouping column we cannot see.
            let mut group = Vec::new();
            for item in &s.projection {
                let SelectItem::Expr { expr, .. } = item else {
                    return None;
                };
                if crate::util::contains_aggregate(expr)
                    || crate::util::contains_window(expr)
                    || crate::util::is_constant(expr)
                {
                    continue;
                }
                crate::util::column_parts(expr.unnested())?;
                group.push(element(expr, sources));
            }
            Some(group)
        }
    }
}

fn row_number_key(predicate: &Expr, s: &Select, sources: &[Source]) -> Option<Key> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = predicate.unnested()
    else {
        return None;
    };
    let is_one = |e: &Expr| matches!(e.unnested(), Expr::Literal(Literal::Int(n)) if n == "1");
    let target = if is_one(right) {
        left
    } else if is_one(left) {
        right
    } else {
        return None;
    };
    let (call, alias) = match target.unnested() {
        Expr::Identifier(id) => (output_expr(s, &id.value)?.unnested(), true),
        expr => (expr, false),
    };
    let Expr::Function(f) = call else { return None };
    if f.upper_name() != "ROW_NUMBER" || !f.args.is_empty() {
        return None;
    }
    let WindowType::Spec(spec) = f.over.as_ref()? else {
        return None;
    };
    if spec.base.is_some() {
        return None;
    }
    let mut elements = HashSet::new();
    for expr in &spec.partition_by {
        // A QUALIFY path shadowed by a projection alias may not denote the
        // underlying input column. A window defined in SELECT uses input names.
        if !alias && fd::shadows_input(expr, s) {
            return None;
        }
        crate::util::column_parts(expr.unnested())?;
        elements.insert(element(expr, sources));
    }
    Some(Key {
        elements,
        basis: "QUALIFY ROW_NUMBER() = 1 leaves at most one row per partition".into(),
    })
}

fn passthrough_star<'a>(
    s: &'a Select,
    sources: &[Source],
) -> Option<(String, &'a WildcardOptions)> {
    let [source] = sources else { return None };
    let mut stars = s.projection.iter().filter(|item| item.is_star());
    let options = match (stars.next()?, stars.next()) {
        (SelectItem::Wildcard(options), None) => options,
        (SelectItem::QualifiedWildcard { qualifier, options }, None) if matches!(qualifier.unnested(), Expr::Identifier(id) if id.value.eq_ignore_ascii_case(&source.alias)) => {
            options
        }
        _ => return None,
    };
    Some((format!("{}.", source.alias), options))
}

fn passes_column(options: &WildcardOptions, name: &str) -> bool {
    !options
        .except
        .iter()
        .any(|id| id.value.eq_ignore_ascii_case(name))
        && options.replace.iter().all(|r| {
            r.alias
                .as_ref()
                .is_some_and(|id| !id.value.eq_ignore_ascii_case(name))
        })
}

fn position_sensitive(base: &str, spec: &WindowSpec) -> bool {
    !PEER_STABLE_WINDOWS.contains(&base)
        && (POSITIONAL_WINDOWS.contains(&base)
            || (!spec.order_by.is_empty()
                && spec
                    .frame
                    .as_ref()
                    .is_some_and(|fr| fr.units == FrameUnits::Rows)))
}

fn opaque_source(alias: String) -> Source {
    Source {
        facts: SourceFacts {
            alias: alias.clone(),
            opaque: true,
            ..SourceFacts::default()
        },
        alias,
        keys: Vec::new(),
    }
}

/// Facts of a subquery or CTE source: its output keys and dependencies, columns unqualified.
fn derived_facts(alias: &str, label: String, keys: &[Key], rules: &[NamedRule]) -> SourceFacts {
    SourceFacts {
        alias: alias.to_string(),
        label,
        keys: keys
            .iter()
            .map(|k| {
                let mut cols: Vec<String> = k.elements.iter().cloned().collect();
                cols.sort();
                (cols, k.basis.clone())
            })
            .collect(),
        derived: rules.to_vec(),
        ..SourceFacts::default()
    }
}

fn window_keys_input(sources: &[Source]) -> Vec<Key> {
    let mut input: Vec<Key> = vec![Key {
        elements: HashSet::new(),
        basis: String::new(),
    }];
    for src in sources {
        let mut next = Vec::new();
        for k in &input {
            for sk in &src.keys {
                let mut elements = k.elements.clone();
                elements.extend(sk.elements.iter().cloned());
                next.push(Key {
                    elements,
                    basis: if k.basis.is_empty() {
                        sk.basis.clone()
                    } else {
                        format!("{}; {}", k.basis, sk.basis)
                    },
                });
            }
        }
        input = next.into_iter().take(16).collect();
    }
    input
}

fn is_global_aggregate(s: &Select) -> bool {
    s.group_by.is_none()
        && !s.projection.is_empty()
        && s.projection.iter().all(
            |i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)),
        )
}

/// Whether `el` is a column of a base table whose declared type makes distinct values compare
/// equal (FLOAT64, INTERVAL, a non-binary collation): rows tied on it need not hold its value.
fn compares_inexactly(el: &str, sources: &[Source]) -> bool {
    let Some((alias, column)) = el.split_once('.') else {
        return false;
    };
    sources.iter().any(|s| {
        s.alias == alias
            && s.facts.types.get(column).is_some_and(|t| {
                crate::schema::key_comparison(el, Some(t)) == crate::schema::KeyComparison::Inexact
            })
    })
}

/// An expression as a key element: columns as `alias.column`.
fn element(e: &Expr, sources: &[Source]) -> String {
    let mut e = e.unnested().clone();
    walk_expr_mut(&mut e, false, &mut |x| {
        let parts = match x {
            Expr::Identifier(i) => vec![i.value.to_lowercase()],
            Expr::CompoundIdentifier(p) => p.iter().map(|i| i.value.to_lowercase()).collect(),
            _ => return,
        };
        let new = if parts.len() == 2 && sources.iter().any(|s| s.alias == parts[0]) {
            format!("{}.{}", parts[0], parts[1])
        } else if parts.len() == 1 && sources.len() == 1 {
            format!("{}.{}", sources[0].alias, parts[0])
        } else {
            parts.join(".")
        };
        *x = Expr::Identifier(Ident::new(new));
    });
    match &e {
        Expr::Identifier(i) => i.value.clone(),
        other => expr_to_sql(other),
    }
}

/// The output column an ORDER BY item names (an alias, an ordinal, or a projected expression).
fn order_output_name(e: &Expr, body: &SetExpr) -> Option<String> {
    let s = match body {
        SetExpr::Select(s) => s,
        other => {
            let cols = crate::canonical::output_columns(&Query::from_body(other.clone()))?;
            return match e.unnested() {
                Expr::Identifier(i) => Some(i.value.to_lowercase()),
                Expr::Literal(Literal::Int(t)) => {
                    cols.get(t.parse::<usize>().ok()?.wrapping_sub(1)).cloned()
                }
                _ => None,
            };
        }
    };
    if let Expr::Literal(Literal::Int(t)) = e.unnested() {
        return s
            .projection
            .get(t.parse::<usize>().ok()?.wrapping_sub(1))?
            .output_name()
            .map(|n| n.to_lowercase());
    }
    for item in &s.projection {
        if let SelectItem::Expr { expr, .. } = item {
            let name = item.output_name().map(|n| n.to_lowercase());
            if expr.unnested() == e.unnested() {
                return name;
            }
            if let (Expr::Identifier(i), Some(n)) = (e.unnested(), &name) {
                if i.value.eq_ignore_ascii_case(n) {
                    return name;
                }
            }
            // t.a ordered while a is projected
            if let (Some(a), Some(b)) = (
                crate::util::column_parts(e.unnested()),
                crate::util::column_parts(expr.unnested()),
            ) {
                if a.last().map(|x| x.to_lowercase()) == b.last().map(|x| x.to_lowercase())
                    && (a.len() == 1 || b.len() == 1 || a == b)
                {
                    return name;
                }
            }
        }
    }
    // `SELECT *` over one source: a column of it is an output column of the same name
    let plain_star = s.projection.iter().any(
        |i| matches!(i, SelectItem::Wildcard(o) if o.except.is_empty() && o.replace.is_empty()),
    );
    if plain_star && s.from.len() == 1 && s.from[0].joins.is_empty() {
        let own = crate::canonical::factor_aliases(&s.from[0].relation);
        if let Some(parts) = crate::util::column_parts(e.unnested()) {
            let qualifier_ok = match parts.len() {
                1 => true,
                2 => own.iter().any(|a| a.eq_ignore_ascii_case(&parts[0])),
                _ => false,
            };
            if qualifier_ok {
                return parts.last().map(|x| x.to_lowercase());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(pairs: &[(&str, &[&str])]) -> HashMap<String, Vec<Vec<String>>> {
        pairs
            .iter()
            .map(|(t, k)| {
                (
                    t.to_string(),
                    vec![k.iter().map(|c| c.to_string()).collect()],
                )
            })
            .collect()
    }

    #[test]
    fn row_number_needs_a_unique_order() {
        let r = check_tie_determinism(
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY customer ORDER BY ts DESC) AS rn FROM orders",
            &HashMap::new(),
        );
        assert_eq!(r.findings.len(), 1, "{r:?}");
        assert_eq!(r.findings[0].kind, TieKind::Window);
        assert!(!r.deterministic());
        let r = check_tie_determinism(
            "SELECT id, ROW_NUMBER() OVER (PARTITION BY customer ORDER BY ts DESC, id) AS rn FROM orders",
            &keys(&[("orders", &["id"])]),
        );
        assert!(r.deterministic(), "{r:?}");
        assert!(r
            .judged_assuming
            .iter()
            .any(|j| j.contains("(id) is unique in orders")));
    }

    #[test]
    fn rank_is_peer_stable() {
        let r = check_tie_determinism(
            "SELECT RANK() OVER (ORDER BY score) AS r FROM t",
            &HashMap::new(),
        );
        assert!(r.deterministic(), "{r:?}");
        assert_eq!(r.sites_checked, 1);
    }

    #[test]
    fn limit_and_aggregates() {
        let r = check_tie_determinism("SELECT a FROM t LIMIT 10", &HashMap::new());
        assert_eq!(r.findings[0].kind, TieKind::Limit);
        let r = check_tie_determinism(
            "SELECT a FROM t ORDER BY a LIMIT 10",
            &keys(&[("t", &["a"])]),
        );
        assert!(r.deterministic(), "{r:?}");
        let r = check_tie_determinism(
            "SELECT a, ANY_VALUE(b) AS b, ARRAY_AGG(c) AS cs FROM t GROUP BY a",
            &HashMap::new(),
        );
        assert_eq!(r.findings.len(), 2, "{r:?}");
        let r = check_tie_determinism(
            "SELECT a, ANY_VALUE(b) AS b FROM t GROUP BY a",
            &keys(&[("t", &["a"])]),
        );
        assert!(r.deterministic(), "{r:?}");
        let r = check_tie_determinism(
            "SELECT APPROX_COUNT_DISTINCT(a) AS n FROM t",
            &HashMap::new(),
        );
        assert_eq!(r.findings[0].kind, TieKind::Approximate);
        let r = check_tie_determinism(
            "SELECT STRING_AGG(name, ',' ORDER BY name) AS names FROM t",
            &HashMap::new(),
        );
        assert!(r.deterministic(), "{r:?}");
    }

    #[test]
    fn grain_of_a_grouped_cte() {
        let r = check_tie_determinism(
            "WITH d AS (SELECT day, SUM(x) AS total FROM t GROUP BY day) SELECT day, LAG(total) OVER (ORDER BY day) AS prev FROM d",
            &HashMap::new(),
        );
        assert!(r.deterministic(), "{r:?}");
        assert!(r.judged_assuming.iter().any(|j| j.contains("GROUP BY")));
    }

    #[test]
    fn derived_window_keys_are_reported_without_coordinating_ties() {
        use crate::equivalence::{prove_equivalent, ProveOptions};
        for (sql, basis) in [
            ("WITH g AS (SELECT region AS r, day AS d, COUNT(*) AS n FROM t GROUP BY region, day)
              SELECT LAG(n) OVER(PARTITION BY r ORDER BY d) AS prev FROM g", "GROUP BY"),
            ("SELECT FIRST_VALUE(d) OVER(PARTITION BY r ORDER BY d) AS first_d FROM
              (SELECT DISTINCT region AS r, day AS d FROM t) AS g", "DISTINCT"),
            ("SELECT ROW_NUMBER() OVER() AS rn FROM
              (SELECT COUNT(*) AS n FROM t HAVING COUNT(*) > 0) AS counts", "global aggregate"),
            ("WITH g AS (SELECT k, d, COUNT(*) AS n FROM t GROUP BY 1, 2),
              latest AS (SELECT k AS id, n FROM g QUALIFY ROW_NUMBER() OVER(PARTITION BY k ORDER BY d DESC) = 1)
              SELECT LAG(n) OVER(ORDER BY id) AS prev FROM latest", "QUALIFY"),
            ("SELECT ROW_NUMBER() OVER() AS pos FROM
              (SELECT k FROM (SELECT DISTINCT k FROM t) q QUALIFY ROW_NUMBER() OVER(ORDER BY k) = 1) x", "QUALIFY"),
        ] {
            let report = check_tie_determinism(sql, &HashMap::new());
            assert!(report.deterministic(), "{sql}: {report:?}");
            let r = prove_equivalent(sql, &format!("{sql} "), &ProveOptions::default());
            assert!(r.proven(), "{sql}: {r:?}");
            assert!(r.assumptions.iter().any(|a| a.contains(basis)), "{sql}: {r:?}");
            assert!(!r.assumptions.iter().any(|a| a.starts_with(crate::smt::SAME_TIE_BREAKING_ASSUMPTION)));
        }
    }

    #[test]
    fn tie_analysis_follows_group_aliases_ordinals_and_qualified_stars() {
        // The separate normalizer may require a schema to disambiguate aliases.
        for sql in [
            "WITH g AS (SELECT region AS r, day AS d, COUNT(*) AS n FROM t GROUP BY r, d)
             SELECT LAG(n) OVER(PARTITION BY r ORDER BY d) AS prev FROM g",
            "SELECT LEAD(n) OVER(ORDER BY k) AS next_n FROM
             (SELECT t.id AS k, COUNT(*) AS n FROM t GROUP BY ALL) AS g",
            "WITH g AS (SELECT DISTINCT k, d FROM t),
             latest AS (SELECT k, d, ROW_NUMBER() OVER(PARTITION BY k ORDER BY d) AS rn FROM g
               QUALIFY d > 0 AND 1 = (rn))
             SELECT ROW_NUMBER() OVER(ORDER BY k) AS pos FROM (SELECT latest.* EXCEPT(rn) FROM latest) q",
        ] {
            let report = check_tie_determinism(sql, &HashMap::new());
            assert!(report.deterministic(), "{sql}: {report:?}");
            assert!(!report.judged_assuming.is_empty());
        }
    }

    #[test]
    fn qualify_only_supplies_a_key_to_later_windows() {
        use crate::equivalence::{prove_equivalent, ProveOptions};
        let sql = "WITH latest AS (SELECT k, payload FROM t
          QUALIFY ROW_NUMBER() OVER(PARTITION BY k ORDER BY ts) = 1)
          SELECT LAG(payload) OVER(ORDER BY k) AS prev FROM latest";
        let r = check_tie_determinism(sql, &HashMap::new());
        assert_eq!(r.findings.len(), 1, "{r:?}");
        assert_eq!(r.findings[0].function, "ROW_NUMBER");
        assert!(r.judged_assuming.iter().any(|a| a.contains("QUALIFY")));
        assert!(!prove_equivalent(sql, &format!("{sql} "), &ProveOptions::default()).proven());
        let opts = ProveOptions {
            same_tie_breaking: true,
            ..ProveOptions::default()
        };
        let result = prove_equivalent(sql, sql, &opts);
        assert!(result.proven(), "{result:?}");
        let coordinated: Vec<_> = result
            .assumptions
            .iter()
            .filter(|a| a.starts_with(crate::smt::SAME_TIE_BREAKING_ASSUMPTION))
            .collect();
        assert_eq!(coordinated.len(), 1, "{result:?}");
        assert!(coordinated[0].contains("ROW_NUMBER"));
        assert!(result.assumptions.iter().any(|a| a.contains("QUALIFY")));
    }

    #[test]
    fn partial_or_destroyed_keys_never_decide_a_window() {
        for body in [
            "SELECT k, d FROM t GROUP BY k, d",
            "SELECT DISTINCT k, d FROM t",
            "SELECT k, COUNT(*) OVER() AS n FROM t",
            "SELECT k, d FROM t QUALIFY RANK() OVER(PARTITION BY k ORDER BY d) = 1",
            "SELECT k, d FROM t QUALIFY ROW_NUMBER() OVER(PARTITION BY k ORDER BY d) = 1 OR d = 0",
            "SELECT k, d FROM t QUALIFY ROW_NUMBER() OVER(PARTITION BY k ORDER BY d) <= 2",
            "SELECT k, d FROM t QUALIFY ROW_NUMBER() OVER(PARTITION BY k, x ORDER BY d) = 1",
            "SELECT k, d FROM t QUALIFY ROW_NUMBER() OVER(PARTITION BY x ORDER BY d) = 1",
            "SELECT k, d FROM t QUALIFY ROW_NUMBER() OVER(PARTITION BY k ORDER BY d) = 1 UNION ALL SELECT k, d FROM u",
            "SELECT q.* REPLACE(0 AS k) FROM (SELECT DISTINCT k FROM t) AS q",
            "SELECT k, COUNT(*) AS n FROM t GROUP BY ROLLUP(k)",
        ] {
            let sql = format!("SELECT ROW_NUMBER() OVER(ORDER BY k) AS pos FROM ({body}) x");
            let r = check_tie_determinism(&sql, &HashMap::new());
            assert!(r.findings.iter().any(|f| f.location == "query" && f.kind == TieKind::Window), "{sql}: {r:?}");
        }
    }

    #[test]
    fn sqlx_key_is_an_explicit_output_premise() {
        use crate::equivalence::{prove_equivalent, prove_statements, ProveOptions};
        for (config, origin) in [
            (
                r#"type: "incremental", uniqueKey: ["tenant", "id"]"#,
                "unchecked merge key",
            ),
            (
                r#"type: "table", assertions: { uniqueKey: ["tenant", "id"] }"#,
                "assertions.uniqueKey",
            ),
        ] {
            let sql = format!("config {{ {config} }}\nSELECT tenant, item AS id, LAG(v) OVER(PARTITION BY tenant ORDER BY item) AS prev FROM ${{ref(\"items\")}} WHERE x > 1 AND y = 2");
            let reordered = sql.replace("x > 1 AND y = 2", "y = 2 AND x > 1");
            let report = check_tie_determinism(&sql, &HashMap::new());
            assert!(report.deterministic(), "{report:?}");
            for prove in [prove_equivalent, prove_statements] {
                let result = prove(&sql, &reordered, &ProveOptions::default());
                assert!(result.proven(), "{result:?}");
                assert!(
                    result.assumptions.iter().any(|a| a.contains(origin)
                        && a.contains("(tenant, id)")
                        && a.contains("NULL")),
                    "{result:?}"
                );
                assert!(!result
                    .assumptions
                    .iter()
                    .any(|a| a.starts_with(crate::smt::SAME_TIE_BREAKING_ASSUMPTION)));
            }
        }
    }

    #[test]
    fn sqlx_keys_do_not_leak_to_inputs_or_survive_row_removal() {
        use crate::equivalence::{prove_equivalent, ProveOptions};
        let config = "config { assertions: { uniqueKey: [\"id\"] } }\n";
        for body in [
            "SELECT DISTINCT id, ROW_NUMBER() OVER(ORDER BY id) AS rn FROM t",
            "SELECT id, ROW_NUMBER() OVER(ORDER BY id) AS rn FROM t QUALIFY rn = 1",
            "SELECT id, ROW_NUMBER() OVER(ORDER BY id) AS rn FROM t ORDER BY id LIMIT 1",
            "SELECT x AS id, ROW_NUMBER() OVER(ORDER BY id) AS rn FROM t",
            "SELECT ROW_NUMBER() OVER(ORDER BY id) AS id FROM t",
            "WITH q AS (SELECT id, ROW_NUMBER() OVER(ORDER BY id) AS rn FROM t) SELECT id FROM q WHERE rn = 1",
            "SELECT id, ROW_NUMBER() OVER(ORDER BY id) AS rn FROM t UNION ALL SELECT id, 0 AS rn FROM u",
        ] {
            let sql = format!("{config}{body}");
            let r = check_tie_determinism(&sql, &HashMap::new());
            assert!(r.findings.iter().any(|f| f.kind == TieKind::Window), "{sql}: {r:?}");
            assert!(!prove_equivalent(&sql, &format!("{sql} "), &ProveOptions::default()).proven(), "{sql}");
        }
        let sql = format!("{config}SELECT id, ROW_NUMBER() OVER(ORDER BY id) AS rn FROM t");
        for other in [
            sql.replace("[\"id\"]", "vars.key"),
            sql.replace("[\"id\"]", "[\"id\", \"tenant\"]"),
        ] {
            assert!(
                !prove_equivalent(&other, &format!("{other} "), &ProveOptions::default()).proven()
            );
            assert!(!prove_equivalent(&sql, &other, &ProveOptions::default()).proven());
        }
    }

    #[test]
    fn array_subquery_order() {
        let r = check_tie_determinism(
            "SELECT ARRAY(SELECT x FROM u) AS xs FROM t",
            &HashMap::new(),
        );
        assert_eq!(r.findings[0].kind, TieKind::Array);
    }
    // ------------------------------------------------------------ functional dependencies

    fn fd_facts(table: &str, fds: Vec<FunctionalDependency>) -> TieFacts {
        TieFacts {
            functional_dependencies: [(table.to_string(), fds)].into_iter().collect(),
            ..TieFacts::default()
        }
    }

    const LATEST_ROW: &str = "SELECT order_id, customer_id FROM (SELECT order_id, customer_id, ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY updated_at DESC) AS rn FROM events) AS ranked WHERE rn = 1";

    #[test]
    fn row_number_is_deterministic_when_the_partition_determines_the_projection() {
        let none = check_tie_determinism_with(LATEST_ROW, &TieFacts::default());
        assert!(!none.deterministic(), "{none:?}");
        let facts = fd_facts(
            "events",
            vec![FunctionalDependency::new(["order_id"], ["customer_id"])],
        );
        let r = check_tie_determinism_with(LATEST_ROW, &facts);
        assert!(r.deterministic(), "{r:?}");
        assert!(
            r.judged_assuming
                .iter()
                .any(|j| j.contains("(order_id) -> (customer_id) in events")),
            "{:?}",
            r.judged_assuming
        );
        assert!(r
            .judged_assuming
            .iter()
            .any(|j| j.contains("identical in every column")));
    }

    #[test]
    fn a_partial_determinant_does_not_determine() {
        let facts = fd_facts(
            "events",
            vec![FunctionalDependency::new(
                ["order_id", "region"],
                ["customer_id"],
            )],
        );
        let r = check_tie_determinism_with(LATEST_ROW, &facts);
        assert!(!r.deterministic(), "{r:?}");
    }

    #[test]
    fn a_dependency_on_another_table_is_not_used() {
        let facts = fd_facts(
            "other",
            vec![FunctionalDependency::new(["order_id"], ["customer_id"])],
        );
        assert!(!check_tie_determinism_with(LATEST_ROW, &facts).deterministic());
    }

    #[test]
    fn a_scoped_dependency_needs_the_same_filter() {
        let scoped =
            FunctionalDependency::new(["order_id"], ["customer_id"]).scoped("status = 'open'");
        let facts = fd_facts("events", vec![scoped]);
        // the query does not filter the rows the dependency speaks about
        assert!(!check_tie_determinism_with(LATEST_ROW, &facts).deterministic());
        // a different row set
        let other = LATEST_ROW.replace("FROM events)", "FROM events WHERE status = 'closed')");
        assert!(!check_tie_determinism_with(&other, &facts).deterministic());
        // the same conjunct (spelled differently) applies it
        let same = LATEST_ROW.replace("FROM events)", "FROM events AS e WHERE 'open' = e.status)");
        let r = check_tie_determinism_with(&same, &facts);
        assert!(r.deterministic(), "{r:?}");
        assert!(
            r.judged_assuming
                .iter()
                .any(|j| j.contains("within the declared scope")),
            "{:?}",
            r.judged_assuming
        );
    }

    #[test]
    fn a_sql_matching_determinant_needs_a_known_non_null_determinant() {
        let fd = FunctionalDependency::new(["order_id"], ["customer_id"]).sql_matching();
        let facts = fd_facts("events", vec![fd.clone()]);
        assert!(!check_tie_determinism_with(LATEST_ROW, &facts).deterministic());
        let mut with_not_null = facts.clone();
        with_not_null
            .not_null
            .insert("events".into(), vec!["order_id".into()]);
        assert!(check_tie_determinism_with(LATEST_ROW, &with_not_null).deterministic());
        // a filter that rejects NULL determinants works too
        let filtered =
            LATEST_ROW.replace("FROM events)", "FROM events WHERE order_id IS NOT NULL)");
        assert!(check_tie_determinism_with(&filtered, &facts).deterministic());
    }

    #[test]
    fn a_dependency_is_not_a_key_and_columns_it_does_not_determine_still_tie() {
        // rows tied on `a` agree on `b`, so numbering them in any order changes nothing...
        let facts = fd_facts("t", vec![FunctionalDependency::new(["a"], ["b"])]);
        let r = check_tie_determinism_with(
            "SELECT a, b, ROW_NUMBER() OVER (PARTITION BY a ORDER BY a) AS rn FROM t",
            &facts,
        );
        assert!(r.deterministic(), "{r:?}");
        // ...but a column the dependency does not determine does not
        let r = check_tie_determinism_with(
            "SELECT a, b, c, ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) AS rn FROM t",
            &facts,
        );
        assert!(!r.deterministic(), "{r:?}");
        // and `SELECT *` reads columns nothing determines
        let r = check_tie_determinism_with(
            "SELECT *, ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) AS rn FROM t",
            &facts,
        );
        assert!(!r.deterministic(), "{r:?}");
    }

    #[test]
    fn an_unstable_projected_expression_is_never_determined() {
        let facts = fd_facts(
            "events",
            vec![FunctionalDependency::new(["order_id"], ["customer_id"])],
        );
        let sql = "SELECT order_id, customer_id + RAND() AS x FROM (SELECT order_id, customer_id, ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY updated_at DESC) AS rn FROM events) WHERE rn = 1";
        // the RAND() is outside the window select: the select with the window reads only determined columns
        assert!(check_tie_determinism_with(sql, &facts).deterministic());
        let inside = "SELECT order_id, customer_id + RAND() AS x, ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY updated_at DESC) AS rn FROM events";
        // RAND() is volatile: an expression with it is not a function of the key
        let r = check_tie_determinism_with(inside, &facts);
        assert!(!r.deterministic(), "RAND() tells tied rows apart: {r:?}");
        let r = check_tie_determinism_with(
            "SELECT order_id, a, ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY updated_at DESC) AS rn FROM events",
            &facts,
        );
        assert!(!r.deterministic(), "{r:?}");
    }

    #[test]
    fn any_value_follows_the_group_closure() {
        let facts = fd_facts("t", vec![FunctionalDependency::new(["a"], ["b"])]);
        let sql = "SELECT a, ANY_VALUE(b) AS b FROM t GROUP BY a";
        assert!(check_tie_determinism_with(sql, &facts).deterministic());
        assert!(!check_tie_determinism_with(sql, &TieFacts::default()).deterministic());
        // a deterministic function of the determined column
        assert!(check_tie_determinism_with(
            "SELECT a, ANY_VALUE(UPPER(b)) AS b FROM t GROUP BY a",
            &facts
        )
        .deterministic());
        // another column of the table is not determined
        assert!(!check_tie_determinism_with(
            "SELECT a, ANY_VALUE(c) AS c FROM t GROUP BY a",
            &facts
        )
        .deterministic());
        // a composite determinant needs both columns grouped
        let composite = fd_facts("t", vec![FunctionalDependency::new(["a", "k"], ["b"])]);
        assert!(!check_tie_determinism_with(sql, &composite).deterministic());
        assert!(check_tie_determinism_with(
            "SELECT a, k, ANY_VALUE(b) AS b FROM t GROUP BY a, k",
            &composite
        )
        .deterministic());
        // a volatile expression is not a function of its columns
        assert!(!check_tie_determinism_with(
            "SELECT a, ANY_VALUE(b + RAND()) AS b FROM t GROUP BY a",
            &facts
        )
        .deterministic());
    }

    #[test]
    fn a_constant_filter_determines_a_column() {
        let facts = crate::schema::ProverSchema::new()
            .with_table(
                "t",
                crate::schema::TableSchema::default().with_types([("b", "INT64")]),
            )
            .tie_facts();
        let r = check_tie_determinism_with(
            "SELECT a, ANY_VALUE(b) AS b FROM t WHERE b = 5 GROUP BY a",
            &facts,
        );
        assert!(r.deterministic(), "{r:?}");
        assert!(r.judged_assuming.iter().any(|j| j.contains("fixes t.b")));
        let r = check_tie_determinism_with(
            "SELECT a, ANY_VALUE(b) AS b FROM t WHERE b > 5 GROUP BY a",
            &facts,
        );
        assert!(!r.deterministic());
    }

    #[test]
    fn an_equi_join_to_a_unique_key_determines_the_joined_row() {
        let facts = TieFacts {
            unique_keys: keys(&[("customers", &["id"])]),
            types: [
                ("customers".into(), [("id".into(), "INT64".into())].into()),
                (
                    "orders".into(),
                    [("customer_id".into(), "INT64".into())].into(),
                ),
            ]
            .into(),
            ..TieFacts::default()
        };
        let sql = "SELECT o.customer_id, ANY_VALUE(c.name) AS name FROM orders AS o JOIN customers AS c ON o.customer_id = c.id GROUP BY o.customer_id";
        let r = check_tie_determinism_with(sql, &facts);
        assert!(r.deterministic(), "{r:?}");
        let mut mixed = facts.clone();
        mixed
            .types
            .get_mut("orders")
            .unwrap()
            .insert("customer_id".into(), "FLOAT64".into());
        assert!(!check_tie_determinism_with(sql, &mixed).deterministic());
        mixed.types.clear();
        assert!(!check_tie_determinism_with(sql, &mixed).deterministic());
        // customers.id is not unique: the join can match several rows
        assert!(!check_tie_determinism_with(sql, &TieFacts::default()).deterministic());
        // an INNER JOIN conjunct only discards rows: the matched row is still the unique one
        let inner_extra = sql.replace("= c.id", "= c.id AND o.region = c.region");
        assert!(check_tie_determinism_with(&inner_extra, &facts).deterministic());
        // a LEFT JOIN conjunct that reads the left side decides *whether* a row matches
        let left_extra = inner_extra.replace("JOIN customers", "LEFT JOIN customers");
        assert!(!check_tie_determinism_with(&left_extra, &facts).deterministic());
        // a LEFT JOIN on the key alone is fine: matched rows carry the customer, others NULL
        let left = sql.replace("JOIN customers", "LEFT JOIN customers");
        assert!(check_tie_determinism_with(&left, &facts).deterministic());
        let mut facts = facts;
        facts
            .types
            .get_mut("orders")
            .unwrap()
            .insert("other_id".into(), "INT64".into());
        let repeated = left.replace("= c.id", "= c.id AND c.id = o.other_id");
        assert!(!check_tie_determinism_with(&repeated, &facts).deterministic());
        assert!(
            check_tie_determinism_with(&format!("{repeated}, o.other_id"), &facts).deterministic()
        );
    }

    #[test]
    fn a_key_through_a_column_that_compares_inexactly_does_not_break_ties() {
        // 'a' and 'A' are distinct key values that tie under und:ci, as 0.0 and -0.0 (or two
        // NaNs) do under FLOAT64 ordering: which row is numbered first, or kept by the LIMIT,
        // is up to BigQuery.
        let sqls = [
            "SELECT x, ROW_NUMBER() OVER (ORDER BY k) AS rn FROM w",
            "SELECT x, ROW_NUMBER() OVER (PARTITION BY k ORDER BY g) AS rn FROM w",
            "SELECT k, x FROM w ORDER BY k LIMIT 1",
            "SELECT x, ROW_NUMBER() OVER (ORDER BY k) AS rn FROM (SELECT k, x FROM w)",
        ];
        let facts = |ty: &str| TieFacts {
            unique_keys: keys(&[("w", &["k"])]),
            types: [("w".into(), [("k".into(), ty.into())].into())].into(),
            ..TieFacts::default()
        };
        for sql in sqls {
            assert!(
                check_tie_determinism_with(sql, &facts("STRING")).deterministic(),
                "{sql}"
            );
            for ty in ["STRING COLLATE 'und:ci'", "FLOAT64"] {
                let r = check_tie_determinism_with(sql, &facts(ty));
                assert!(!r.deterministic(), "{ty}: {sql}: {r:?}");
            }
        }
        let fd = TieFacts {
            functional_dependencies: [(
                "w".to_string(),
                vec![crate::fd::FunctionalDependency::new(["k"], ["x"])],
            )]
            .into(),
            ..facts("STRING COLLATE 'und:ci'")
        };
        let sql = "SELECT x, ROW_NUMBER() OVER (ORDER BY k) AS rn FROM w";
        assert!(!check_tie_determinism_with(sql, &fd).deterministic());
        // Rows tied on (g, k) agree on g and so on x, but not on the collated k they show.
        let fd = TieFacts {
            functional_dependencies: [(
                "w".to_string(),
                vec![crate::fd::FunctionalDependency::new(["g"], ["x"])],
            )]
            .into(),
            types: [(
                "w".into(),
                [
                    ("k".into(), "STRING COLLATE 'und:ci'".into()),
                    ("g".into(), "INT64".into()),
                ]
                .into(),
            )]
            .into(),
            ..TieFacts::default()
        };
        let sql = "SELECT g, k, x, ROW_NUMBER() OVER (ORDER BY g, k) AS rn FROM w";
        let plain = TieFacts {
            types: [(
                "w".into(),
                [("k".into(), "STRING".into()), ("g".into(), "INT64".into())].into(),
            )]
            .into(),
            ..fd.clone()
        };
        assert!(check_tie_determinism_with(sql, &plain).deterministic());
        assert!(!check_tie_determinism_with(sql, &fd).deterministic());
    }

    #[test]
    fn the_null_supplying_side_of_an_outer_join_needs_a_not_null_determinant() {
        let mut facts = fd_facts(
            "customers",
            vec![FunctionalDependency::new(["id"], ["name"])],
        );
        let sql = "SELECT o.id AS oid, ANY_VALUE(c.name) AS name FROM orders AS o LEFT JOIN customers AS c ON o.customer_id = c.id GROUP BY c.id, o.id";
        // c is null-supplied and c.id is nullable: real rows with a NULL id may disagree with null-extended rows
        assert!(!check_tie_determinism_with(sql, &facts).deterministic());
        facts.not_null.insert("customers".into(), vec!["id".into()]);
        assert!(check_tie_determinism_with(sql, &facts).deterministic());
    }

    #[test]
    fn limit_is_deterministic_when_the_ordering_determines_every_output() {
        let facts = fd_facts("t", vec![FunctionalDependency::new(["a"], ["b"])]);
        let sql = "SELECT a, b FROM t ORDER BY a LIMIT 3";
        let r = check_tie_determinism_with(sql, &facts);
        assert!(r.deterministic(), "{r:?}");
        assert!(!check_tie_determinism_with(sql, &TieFacts::default()).deterministic());
        assert!(
            !check_tie_determinism_with("SELECT a, b, c FROM t ORDER BY a LIMIT 3", &facts)
                .deterministic()
        );
    }

    #[test]
    fn dependencies_flow_through_a_cte() {
        let facts = fd_facts(
            "events",
            vec![FunctionalDependency::new(["order_id"], ["customer_id"])],
        );
        let sql = "WITH e AS (SELECT order_id, customer_id, updated_at FROM events) SELECT order_id, customer_id, ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY updated_at DESC) AS rn FROM e";
        let r = check_tie_determinism_with(sql, &facts);
        assert!(r.deterministic(), "{r:?}");
        assert!(!check_tie_determinism_with(sql, &TieFacts::default()).deterministic());
    }

    #[test]
    fn regression_table_identity() {
        let mut facts = fd_facts(
            "d1.t",
            vec![FunctionalDependency::new(["a"], ["b"]).sql_matching()],
        );
        facts.not_null.insert("d2.t".into(), vec!["a".into()]);
        let sql = "SELECT a,ANY_VALUE(b) FROM t GROUP BY a";
        assert!(!check_tie_determinism_with(sql, &facts).deterministic());
        facts.not_null.insert("d1.t".into(), vec!["a".into()]);
        assert!(
            check_tie_determinism_with(&sql.replace("FROM t", "FROM d1.t"), &facts).deterministic()
        );
    }

    #[test]
    fn regression_interacting_windows() {
        // Two copies of (1,7) can receive (1,1),(2,2) or (1,2),(2,1).
        let facts = fd_facts("t", vec![FunctionalDependency::new(["a"], ["b"])]);
        let sql =
            "SELECT a,b,ROW_NUMBER() OVER(ORDER BY a),ROW_NUMBER() OVER(ORDER BY a DESC) FROM t";
        assert!(!check_tie_determinism_with(sql, &facts).deterministic());
    }

    #[test]
    fn sqlx_literal_udf_ref_is_analyzed_not_rejected_as_dynamic() {
        let sql = r#"SELECT ${ref("ds", "my_udf")}(col_a), ROW_NUMBER() OVER (ORDER BY col_a) FROM ${ref("ds", "orders")}"#;
        let report = check_tie_determinism_with(sql, &TieFacts::default());
        assert_eq!(report.unsupported, None, "{report:?}");
        assert_eq!(report.findings.len(), 1, "{report:?}");
        assert_eq!(report.findings[0].function, "ROW_NUMBER");

        // Keep `Input::dynamic` conservative for other callers.
        let input = crate::sqlx::Input::new(sql).unwrap();
        assert!(input.dynamic);
        assert!(!input.dynamic_for_ties());

        // Literal table-valued function refs in FROM are also accepted for tie analysis.
        let tvf_sql =
            r#"SELECT col_a, ROW_NUMBER() OVER (ORDER BY col_a) FROM ${ref("ds", "my_tvf")}(1)"#;
        let tvf_report = check_tie_determinism_with(tvf_sql, &TieFacts::default());
        assert_eq!(tvf_report.unsupported, None, "{tvf_report:?}");
        assert_eq!(tvf_report.findings.len(), 1, "{tvf_report:?}");
        assert_eq!(tvf_report.findings[0].function, "ROW_NUMBER");

        // Non-literal refs, embedded refs, and bare value-position refs stay unsupported.
        for bad in [
            r#"SELECT ${ref("ds", "my_" + suffix)}(col_a) FROM ${ref("ds", "orders")}"#,
            r#"SELECT col_a FROM d.${ref("ds", "orders")}"#,
            r#"SELECT col_a FROM ${ref("ds", "orders")} WHERE col_a = ${ref("ds", "users")}"#,
        ] {
            let report = check_tie_determinism_with(bad, &TieFacts::default());
            assert_eq!(
                report.unsupported.as_deref(),
                Some(crate::sqlx::DYNAMIC),
                "{bad}: {report:?}"
            );
        }
    }
}
