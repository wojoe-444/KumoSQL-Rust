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

use std::collections::{HashMap, HashSet};

use kumosql_sql::ast::*;
use kumosql_sql::printer::expr_to_sql;
use serde::Serialize;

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

/// Analyse a query (SQLX interpolations are masked first).
///
/// Include every table in `unique_keys`, using an empty list for tables without known
/// keys. Use [`crate::ProverSchema::unique_key_map`] to preserve the full namespace.
pub fn check_tie_determinism(
    sql: &str,
    unique_keys: &HashMap<String, Vec<Vec<String>>>,
) -> TieReport {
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
        Ok(q) => check_query_ties(&q, unique_keys),
        Err(e) => TieReport {
            unsupported: Some(format!("parse error: {e}")),
            ..TieReport::default()
        },
    }
}

/// Analyse a parsed query with the same complete table map as [`check_tie_determinism`].
pub fn check_query_ties(q: &Query, unique_keys: &HashMap<String, Vec<Vec<String>>>) -> TieReport {
    let mut a = Analyzer {
        keys: unique_keys
            .iter()
            .map(|(k, v)| {
                (
                    crate::schema::normalize_table_key(k),
                    v.iter()
                        .map(|key| key.iter().map(|c| c.to_lowercase()).collect())
                        .collect(),
                )
            })
            .collect(),
        report: TieReport::default(),
        ctes: Vec::new(),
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
}

struct Analyzer {
    keys: Vec<(String, Vec<Vec<String>>)>,
    report: TieReport,
    /// CTE name -> output keys (column names) per scope.
    ctes: Vec<Vec<(String, Vec<Key>)>>,
}

impl Analyzer {
    fn table_keys(&self, name: &TableName) -> Vec<Vec<String>> {
        // the same identity rule as the schema: exact (case-sensitive), else the one longer key
        // this spelling ends; a key declared for a shorter name is not this table's
        let found =
            crate::schema::resolve_among(self.keys.iter().map(|(n, _)| n.as_str()), &name.dotted());
        match found.and_then(|f| self.keys.iter().find(|(n, _)| n == f)) {
            Some((_, k)) => k.clone(),
            None => Vec::new(),
        }
    }

    fn cte_keys(&self, name: &str) -> Option<Vec<Key>> {
        for scope in self.ctes.iter().rev() {
            if let Some((_, k)) = scope.iter().find(|(n, _)| n == name) {
                return Some(k.clone());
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
                self.ctes.last_mut().expect("scope").push((name, keys));
            }
            true
        } else {
            false
        };
        let (keys, scope) = self.set_expr(&q.body, location);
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
                match keys.iter().find(|k| k.elements.is_subset(&names)) {
                    Some(k) => self.report.judged_assuming.push(k.basis.clone()),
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
                let keys = if parts.len() == 1 {
                    if let Some(k) = self.cte_keys(&parts[0].to_lowercase()) {
                        k.into_iter()
                            .map(|k| Key {
                                elements: k.elements.iter().map(|e| format!("{a}.{e}")).collect(),
                                basis: k.basis,
                            })
                            .collect()
                    } else {
                        self.base_keys(name, &a)
                    }
                } else {
                    self.base_keys(name, &a)
                };
                out.push(Source { alias: a, keys });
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
                out.push(Source {
                    alias: a.clone(),
                    keys: keys
                        .into_iter()
                        .map(|k| Key {
                            elements: k.elements.iter().map(|e| format!("{a}.{e}")).collect(),
                            basis: k.basis,
                        })
                        .collect(),
                });
            }
            TableFactor::NestedJoin { table, .. } => {
                self.factor(&table.relation, out, location);
                for j in &table.joins {
                    self.factor(&j.relation, out, location);
                }
            }
            TableFactor::Unnest { alias, .. } | TableFactor::TableFunction { alias, .. } => out
                .push(Source {
                    alias: alias
                        .as_ref()
                        .map(|x| x.value.to_lowercase())
                        .unwrap_or_default(),
                    keys: Vec::new(),
                }),
            TableFactor::Pivot { alias, .. }
            | TableFactor::Unpivot { alias, .. }
            | TableFactor::MatchRecognize { alias, .. }
            | TableFactor::Align { alias, .. } => out.push(Source {
                alias: alias
                    .as_ref()
                    .map(|x| x.value.to_lowercase())
                    .unwrap_or_default(),
                keys: Vec::new(),
            }),
        }
    }

    fn base_keys(&self, name: &ObjectName, alias: &str) -> Vec<Key> {
        self.table_keys(&name.table_name())
            .into_iter()
            .map(|k| Key {
                basis: format!(
                    "({}) is unique in {} (declared key)",
                    k.join(", "),
                    name.dotted()
                ),
                elements: k.iter().map(|c| format!("{alias}.{c}")).collect(),
            })
            .collect()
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
                    GroupByItem::Expr(e) => Some(element(&resolve_ordinal(e, s), &sources)),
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
        for e in exprs.clone() {
            self.calls(
                e,
                &sources,
                &window_keys,
                &group,
                one_row_per_group.as_ref(),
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
        location: &str,
    ) {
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
                let rows_frame = spec
                    .frame
                    .as_ref()
                    .is_some_and(|fr| fr.units == FrameUnits::Rows)
                    && !spec.order_by.is_empty();
                let positional = POSITIONAL_WINDOWS.contains(&base.as_str());
                if PEER_STABLE_WINDOWS.contains(&base.as_str()) || (!positional && !rows_frame) {
                    continue;
                }
                let mut covered: HashSet<String> = spec
                    .partition_by
                    .iter()
                    .map(|p| element(p, sources))
                    .collect();
                covered.extend(spec.order_by.iter().map(|o| element(&o.expr, sources)));
                match window_keys.iter().find(|k| k.elements.is_subset(&covered)) {
                    Some(k) => self.report.judged_assuming.push(k.basis.clone()),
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
                    let arg = f.args.iter().find_map(|a| match a {
                        FunctionArg::Expr(x) => Some(element(x, sources)),
                        _ => None,
                    });
                    match base.as_str() {
                        "ANY_VALUE" => {
                            if arg.as_ref().is_some_and(|a| group_elements.contains(a)) {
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
                            match window_keys_input(sources).iter().find(|k| k.elements.is_subset(&covered)) {
                                Some(k) => self.report.judged_assuming.push(k.basis.clone()),
                                None => self.finding(TieKind::Aggregate, &base, location, &format!("{text}: values tied on its ORDER BY may be collected in either order"), "extend the aggregate's ORDER BY with a unique key"),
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

fn resolve_ordinal(e: &Expr, s: &Select) -> Expr {
    if let Expr::Literal(Literal::Int(t)) = e.unnested() {
        if let Ok(n) = t.parse::<usize>() {
            if let Some(SelectItem::Expr { expr, .. }) = s.projection.get(n.wrapping_sub(1)) {
                return expr.clone();
            }
        }
    }
    e.clone()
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
}
