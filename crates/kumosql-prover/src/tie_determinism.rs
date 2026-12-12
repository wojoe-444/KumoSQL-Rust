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
//! subquery, the columns of a `DISTINCT`). Every such judgement lists the key it rests on in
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
use kumosql_sql::printer::expr_to_sql;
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

/// Analyse a query (SQLX interpolations are masked first).
pub fn check_tie_determinism(
    sql: &str,
    unique_keys: &HashMap<String, Vec<Vec<String>>>,
) -> TieReport {
    check_tie_determinism_with(sql, &TieFacts::with_unique_keys(unique_keys))
}

/// [`check_tie_determinism`] with declared functional dependencies and `NOT NULL` columns.
pub fn check_tie_determinism_with(sql: &str, facts: &TieFacts) -> TieReport {
    let text = if kumosql_sql::looks_like_sqlx(sql) {
        match kumosql_sql::sqlx::mask_sqlx_by_content(sql) {
            Ok(t) => t,
            Err(e) => {
                return TieReport {
                    unsupported: Some(format!("SQLX: {e}")),
                    ..TieReport::default()
                }
            }
        }
    } else {
        sql.to_string()
    };
    match kumosql_sql::parse_query(&text) {
        Ok(q) => check_query_ties_with(&q, facts),
        Err(e) => TieReport {
            unsupported: Some(format!("parse error: {e}")),
            ..TieReport::default()
        },
    }
}

/// Analyse a parsed query.
pub fn check_query_ties(q: &Query, unique_keys: &HashMap<String, Vec<Vec<String>>>) -> TieReport {
    check_query_ties_with(q, &TieFacts::with_unique_keys(unique_keys))
}

/// [`check_query_ties`] with declared functional dependencies and `NOT NULL` columns.
pub fn check_query_ties_with(q: &Query, facts: &TieFacts) -> TieReport {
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
    a.query(q, "query");
    a.report.judged_assuming = crate::util::dedup(a.report.judged_assuming);
    a.report
}

/// A key: a set of elements (`alias.column` or expression text), with what it rests on.
#[derive(Debug, Clone)]
struct Key {
    elements: HashSet<String>,
    basis: String,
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
    fn query(&mut self, q: &Query, location: &str) -> Vec<Key> {
        if !q.pipes.is_empty() {
            self.report.unsupported = Some("pipe syntax".into());
            return Vec::new();
        }
        let pushed = if let Some(with) = &q.with {
            self.ctes.push(Vec::new());
            for cte in &with.ctes {
                let name = cte.name.value.to_lowercase();
                let keys = self.query(&cte.query, &format!("WITH {}", cte.name.value));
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
        let (keys, scope) = self.set_expr(&q.body, location);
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
                        "LIMIT without ORDER BY returns an arbitrary subset of the rows",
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
            SetExpr::Select(s) => self.select(s, location),
            SetExpr::Query(q) => (self.query(q, location), Vec::new()),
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
            TableFactor::Table { name, alias, .. } => {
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
                        let table = self.schema.table(&label);
                        let facts = SourceFacts::base(a.clone(), label, table);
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
                let keys = self.query(subquery, &label);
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
                    self.query(q, "subquery");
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

    fn select(&mut self, s: &Select, location: &str) -> (Vec<Key>, Vec<Source>) {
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
        let group: Option<Vec<String>> = match &s.group_by {
            Some(GroupBy::Items(items)) => items
                .iter()
                .map(|i| match i {
                    GroupByItem::Expr(e) => fd::grouping_expr(e, s).map(|e| element(e, &sources)),
                    _ => None,
                })
                .collect(),
            Some(GroupBy::All) => None,
            None => None,
        };
        let aggregated = s.group_by.is_some()
            || s.projection.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)));
        // rows windows see: grouped rows when the select aggregates
        let window_keys: Vec<Key> = if aggregated {
            match &group {
                Some(g) => vec![Key {
                    elements: g.iter().cloned().collect(),
                    basis: "GROUP BY keys are unique per group".into(),
                }],
                None if s.group_by.is_none() => vec![Key {
                    elements: HashSet::new(),
                    basis: "a global aggregate returns one row".into(),
                }],
                None => Vec::new(),
            }
        } else {
            input.clone()
        };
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
        if s.distinct && names.iter().all(Option::is_some) {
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
        let star_source: Option<String> = match sources.as_slice() {
            [only]
                if s.projection.iter().any(|i| match i {
                    SelectItem::Wildcard(o) => o.except.is_empty() && o.replace.is_empty(),
                    _ => false,
                }) =>
            {
                Some(format!("{}.", only.alias))
            }
            _ => None,
        };
        let map_key = |k: &Key| -> Option<Key> {
            let mut elements = HashSet::new();
            for e in &k.elements {
                if let Some((_, name)) = projected.iter().find(|(x, _)| x == e) {
                    elements.insert(name.clone());
                } else {
                    let name = star_source.as_deref().and_then(|p| e.strip_prefix(p))?;
                    elements.insert(name.to_string());
                }
            }
            Some(Key {
                elements,
                basis: k.basis.clone(),
            })
        };
        if aggregated {
            for k in &window_keys {
                if let Some(m) = map_key(k) {
                    out_keys.push(m);
                }
            }
        } else {
            for k in &input {
                if let Some(m) = map_key(k) {
                    out_keys.push(m);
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
                covered.extend(spec.order_by.iter().map(|o| element(&o.expr, sources)));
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
                                self.finding(TieKind::Aggregate, &base, location, &format!("{text} collects values in an unspecified order"), "add ORDER BY inside the aggregate over a unique key of the group's rows");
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
            let keys = self.query(&q, "subquery");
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
}
