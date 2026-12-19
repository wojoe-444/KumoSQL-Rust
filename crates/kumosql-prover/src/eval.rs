//! A small, strict evaluator for a subset of BigQuery queries over in-memory tables.
//!
//! It exists to check counterexamples: a database on which two queries return different bags is
//! a refutation only if both results are right, so the evaluator refuses ([`EvalError::Unsupported`])
//! everything it does not model exactly rather than guessing: `LIMIT`, window functions,
//! `QUALIFY`, struct paths, nondeterministic and unknown functions, a non-grouped column
//! in an aggregate query, an ambiguous column. Runtime failures BigQuery would raise (division by
//! zero, overflow, a scalar subquery with two rows) are [`EvalError::Runtime`].
//!
//! Supported: `WITH` (non-recursive), `SELECT [DISTINCT]`, `*`/`t.*` (with `EXCEPT`), comma,
//! `[INNER|LEFT|RIGHT|FULL|CROSS] JOIN` with `ON`/`USING`, `WHERE`, `GROUP BY` (expressions,
//! ordinals, aliases), `HAVING`, `COUNT`/`SUM`/`AVG`/`MIN`/`MAX`/`COUNTIF`/`LOGICAL_AND`/
//! `LOGICAL_OR` (with `DISTINCT`), `UNION`/`INTERSECT`/`EXCEPT` (`ALL`/`DISTINCT`), scalar,
//! `IN` and `EXISTS` subqueries (correlated too), three-valued logic, `CASE`, `IF`, `COALESCE`,
//! `IFNULL`, `NULLIF`, `LIKE`, `BETWEEN`, `IS [NOT] DISTINCT FROM`, casts between INT64, FLOAT64,
//! NUMERIC, STRING and BOOL, and common scalar functions. Results are bags: `ORDER BY` without
//! `LIMIT` is ignored. Scalar arrays support lateral `UNNEST`, `WITH OFFSET` and `IN UNNEST`.
//! `PIVOT` and `UNPIVOT` reshape named input columns.

mod reshape;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::str::FromStr;

use indexmap::IndexMap;
use kumosql_sql::ast::*;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use crate::value::{parse_date, Value};
use crate::volatile::is_aggregate_call;

/// An in-memory table.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

/// Tables by case-sensitive dotted name.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct Database {
    pub tables: IndexMap<String, Table>,
}

impl Database {
    pub fn new() -> Self {
        Database::default()
    }

    pub fn insert(&mut self, name: &str, table: Table) {
        self.tables
            .insert(crate::schema::normalize_table_key(name), table);
    }

    /// The table a name refers to: the exact key, or the one key it is a suffix of.
    pub fn lookup(&self, name: &TableName) -> Option<&Table> {
        crate::schema::resolve_table(&self.tables, &name.dotted()).map(|(_, table)| table)
    }
}

/// A query result.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
pub struct Relation {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EvalError {
    #[error("unsupported by the evaluator: {0}")]
    Unsupported(String),
    #[error("runtime error: {0}")]
    Runtime(String),
}

type R<T> = Result<T, EvalError>;

fn unsupported<T>(m: impl Into<String>) -> R<T> {
    Err(EvalError::Unsupported(m.into()))
}

fn runtime<T>(m: impl Into<String>) -> R<T> {
    Err(EvalError::Runtime(m.into()))
}

/// Evaluate one query given as SQL.
pub fn evaluate_sql(sql: &str, db: &Database) -> R<Relation> {
    let input = crate::sqlx::Input::new(sql).map_err(EvalError::Unsupported)?;
    let sql = input
        .concrete(|t| db.tables.contains_key(t))
        .map_err(EvalError::Unsupported)?;
    let q = kumosql_sql::parse_query(&sql)
        .map_err(|e| EvalError::Unsupported(format!("parse error: {e}")))?;
    evaluate_query(&q, db)
}

/// Evaluate one query.
pub fn evaluate_query(q: &Query, db: &Database) -> R<Relation> {
    let ev = Evaluator {
        db,
        ctes: RefCell::new(Vec::new()),
        budget: Cell::new(400_000),
    };
    let result = ev.query(q, &Vec::new())?;
    // NULL elements are legal inside the query (including UNNEST inputs),
    // but BigQuery rejects arrays containing them in the final result.
    if result
        .rows
        .iter()
        .flatten()
        .any(|v| matches!(v, Value::Array(a) if a.iter().any(Value::is_null)))
    {
        return runtime("NULL array element in the query result");
    }
    Ok(result)
}

/// The key of a row for bag comparison.
pub fn row_key(row: &[Value]) -> String {
    row.iter()
        .map(Value::group_key)
        .collect::<Vec<_>>()
        .join("\u{1f}")
}

/// Row multiplicities.
pub fn bag(rows: &[Vec<Value>]) -> HashMap<String, usize> {
    let mut out = HashMap::new();
    for r in rows {
        *out.entry(row_key(r)).or_insert(0) += 1;
    }
    out
}

/// Whether two results hold the same rows the same number of times (and as many columns).
pub fn same_bag(a: &Relation, b: &Relation) -> bool {
    if a.columns.len() != b.columns.len() {
        return false;
    }
    bag(&a.rows) == bag(&b.rows)
}

/// The rows of `a` beyond those of `b` (as bags), and the other way round.
pub fn bag_difference(a: &Relation, b: &Relation) -> (Vec<Vec<Value>>, Vec<Vec<Value>>) {
    let mut cb = bag(&b.rows);
    let mut only_a = Vec::new();
    for r in &a.rows {
        let k = row_key(r);
        match cb.get_mut(&k) {
            Some(n) if *n > 0 => *n -= 1,
            _ => only_a.push(r.clone()),
        }
    }
    let mut ca = bag(&a.rows);
    let mut only_b = Vec::new();
    for r in &b.rows {
        let k = row_key(r);
        match ca.get_mut(&k) {
            Some(n) if *n > 0 => *n -= 1,
            _ => only_b.push(r.clone()),
        }
    }
    (only_a, only_b)
}

// ------------------------------------------------------------------ internals

#[derive(Debug, Clone)]
struct Src {
    alias: Option<String>,
    columns: Vec<String>,
    offset: usize,
}

#[derive(Debug, Clone)]
struct Group {
    keys: Vec<Expr>,
    key_values: Vec<Value>,
    key_columns: Vec<Option<usize>>,
    rows: Vec<Rc<Vec<Value>>>,
}

#[derive(Debug, Clone)]
struct Frame {
    sources: Rc<Vec<Src>>,
    using: Rc<Vec<(String, usize)>>,
    row: Rc<Vec<Value>>,
    group: Option<Rc<Group>>,
}

type Env = Vec<Frame>;
type FromRows = (Vec<Src>, Vec<Vec<Value>>, Vec<(String, usize)>);

struct Evaluator<'d> {
    db: &'d Database,
    ctes: RefCell<Vec<(String, Rc<Relation>)>>,
    budget: Cell<usize>,
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

impl Evaluator<'_> {
    fn spend(&self, n: usize) -> R<()> {
        if crate::deadline::tick() {
            return unsupported("the time limit was reached");
        }
        let left = self.budget.get();
        if n > left {
            return unsupported("the evaluation budget ran out");
        }
        self.budget.set(left - n);
        Ok(())
    }

    fn query(&self, q: &Query, env: &Env) -> R<Relation> {
        if !q.pipes.is_empty() {
            return unsupported("pipe syntax");
        }
        if q.limit.is_some() {
            return unsupported("LIMIT");
        }
        let pushed = match &q.with {
            Some(with) => {
                if with.recursive {
                    return unsupported("recursive WITH");
                }
                for cte in &with.ctes {
                    let rel = self.query(&cte.query, env)?;
                    self.ctes
                        .borrow_mut()
                        .push((lower(&cte.name.value), Rc::new(rel)));
                }
                with.ctes.len()
            }
            None => 0,
        };
        let result = self.set_expr(&q.body, env);
        let mut ctes = self.ctes.borrow_mut();
        let keep = ctes.len() - pushed;
        ctes.truncate(keep);
        result
    }

    fn set_expr(&self, body: &SetExpr, env: &Env) -> R<Relation> {
        match body {
            SetExpr::Select(s) => self.select(s, env),
            SetExpr::Query(q) => self.query(q, env),
            SetExpr::SetOperation {
                op,
                quantifier,
                mode,
                corresponding,
                left,
                right,
            } => {
                if mode.is_some() || corresponding.is_some() {
                    return unsupported("set operation column matching modes");
                }
                if *quantifier == SetQuantifier::None {
                    return unsupported("a set operation without ALL or DISTINCT");
                }
                let mut l = self.set_expr(left, env)?;
                let mut r = self.set_expr(right, env)?;
                if l.columns.len() != r.columns.len() {
                    return unsupported("set operation branches with different column counts");
                }
                coerce_columns(&mut l.rows, &mut r.rows, l.columns.len());
                let all = *quantifier == SetQuantifier::All;
                let rows = match op {
                    SetOperator::Union => {
                        let mut rows = l.rows;
                        rows.extend(r.rows);
                        if all {
                            rows
                        } else {
                            dedup(rows)
                        }
                    }
                    SetOperator::Intersect => {
                        let mut counts = bag(&r.rows);
                        let mut out = Vec::new();
                        for row in if all { l.rows } else { dedup(l.rows) } {
                            let k = row_key(&row);
                            if let Some(n) = counts.get_mut(&k) {
                                if *n > 0 {
                                    if all {
                                        *n -= 1;
                                    }
                                    out.push(row);
                                }
                            }
                        }
                        out
                    }
                    SetOperator::Except => {
                        let mut counts = bag(&r.rows);
                        let mut out = Vec::new();
                        for row in if all { l.rows } else { dedup(l.rows) } {
                            let k = row_key(&row);
                            match counts.get_mut(&k) {
                                Some(n) if *n > 0 => {
                                    if all {
                                        *n -= 1;
                                    }
                                }
                                _ => out.push(row),
                            }
                        }
                        out
                    }
                };
                Ok(Relation {
                    columns: l.columns,
                    rows,
                })
            }
            SetExpr::From(_) => unsupported("pipe syntax"),
        }
    }

    fn select(&self, s: &Select, env: &Env) -> R<Relation> {
        if s.select_as.is_some() || !s.window.is_empty() || s.qualify.is_some() {
            return unsupported("SELECT AS, named windows or QUALIFY");
        }
        let (sources, rows, using) = if s.from.is_empty() {
            (Vec::new(), vec![Vec::new()], Vec::new())
        } else {
            self.from(&s.from, env)?
        };
        let sources = Rc::new(sources);
        let using = Rc::new(using);
        let frame_for = |row: Rc<Vec<Value>>| Frame {
            sources: sources.clone(),
            using: using.clone(),
            row,
            group: None,
        };
        let mut kept: Vec<Rc<Vec<Value>>> = Vec::new();
        for row in rows {
            self.spend(1)?;
            let row = Rc::new(row);
            if let Some(w) = &s.where_clause {
                let mut e2 = env.clone();
                e2.push(frame_for(row.clone()));
                if self.truth(w, &e2)? != Some(true) {
                    continue;
                }
            }
            kept.push(row);
        }
        let aggregated = s.group_by.is_some()
            || s.projection.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if crate::util::contains_aggregate(expr)))
            || s.having.as_ref().is_some_and(crate::util::contains_aggregate);
        let names = self.output_names(s, &sources, &using)?;
        let mut out_rows = Vec::new();
        if aggregated {
            let keys = self.group_keys(s, &sources)?;
            let key_columns: Vec<Option<usize>> = keys
                .iter()
                .map(|k| match crate::util::column_parts(k.unnested()) {
                    Some(parts) => self.column_index(&parts, &sources, &using).ok().flatten(),
                    None => None,
                })
                .collect();
            let mut groups: IndexMap<String, Group> = IndexMap::new();
            if keys.is_empty() {
                groups.insert(
                    String::new(),
                    Group {
                        keys: Vec::new(),
                        key_values: Vec::new(),
                        key_columns: Vec::new(),
                        rows: kept.clone(),
                    },
                );
            } else {
                for row in &kept {
                    let mut e2 = env.clone();
                    e2.push(frame_for(row.clone()));
                    let mut values = Vec::new();
                    for k in &keys {
                        values.push(self.eval(k, &e2)?);
                    }
                    let key = row_key(&values);
                    groups
                        .entry(key)
                        .or_insert_with(|| Group {
                            keys: keys.clone(),
                            key_values: values,
                            key_columns: key_columns.clone(),
                            rows: Vec::new(),
                        })
                        .rows
                        .push(row.clone());
                }
            }
            for (_, group) in groups {
                let group = Rc::new(group);
                let first = group
                    .rows
                    .first()
                    .cloned()
                    .unwrap_or_else(|| Rc::new(vec![Value::Null; width(&sources)]));
                let mut e2 = env.clone();
                e2.push(Frame {
                    sources: sources.clone(),
                    using: using.clone(),
                    row: first,
                    group: Some(group.clone()),
                });
                if let Some(h) = &s.having {
                    if names_shadowing_alias(s, h) {
                        return unsupported("a HAVING name that is also a select alias");
                    }
                    if self.truth(h, &e2)? != Some(true) {
                        continue;
                    }
                }
                let mut out = Vec::new();
                for item in &s.projection {
                    match item {
                        SelectItem::Expr { expr, .. } => out.push(self.eval(expr, &e2)?),
                        _ => return unsupported("* in an aggregate query"),
                    }
                }
                out_rows.push(out);
            }
        } else {
            if s.having.is_some() {
                return unsupported("HAVING without aggregation");
            }
            for row in kept {
                let mut e2 = env.clone();
                e2.push(frame_for(row.clone()));
                let mut out = Vec::new();
                for item in &s.projection {
                    match item {
                        SelectItem::Expr { expr, .. } => out.push(self.eval(expr, &e2)?),
                        SelectItem::Wildcard(o) => {
                            for idx in star_indices(&sources, &using, None, o)? {
                                out.push(row[idx].clone());
                            }
                        }
                        SelectItem::QualifiedWildcard { qualifier, options } => {
                            let Some(parts) = crate::util::column_parts(qualifier) else {
                                return unsupported("(expr).*");
                            };
                            if parts.len() != 1 {
                                return unsupported("path.*");
                            }
                            for idx in star_indices(&sources, &using, Some(&parts[0]), options)? {
                                out.push(row[idx].clone());
                            }
                        }
                    }
                }
                out_rows.push(out);
            }
        }
        if s.distinct {
            out_rows = dedup(out_rows);
        }
        Ok(Relation {
            columns: names,
            rows: out_rows,
        })
    }

    fn output_names(
        &self,
        s: &Select,
        sources: &[Src],
        using: &[(String, usize)],
    ) -> R<Vec<String>> {
        let mut names = Vec::new();
        for item in &s.projection {
            match item {
                SelectItem::Expr { .. } => {
                    names.push(item.output_name().map(|n| lower(&n)).unwrap_or_default())
                }
                SelectItem::Wildcard(o) => {
                    for idx in star_indices(sources, using, None, o)? {
                        names.push(column_name(sources, idx));
                    }
                }
                SelectItem::QualifiedWildcard { qualifier, options } => {
                    let Some(parts) = crate::util::column_parts(qualifier) else {
                        return unsupported("(expr).*");
                    };
                    for idx in star_indices(sources, using, Some(&parts[0]), options)? {
                        names.push(column_name(sources, idx));
                    }
                }
            }
        }
        Ok(names)
    }

    fn group_keys(&self, s: &Select, sources: &[Src]) -> R<Vec<Expr>> {
        let Some(group_by) = &s.group_by else {
            return Ok(Vec::new());
        };
        let GroupBy::Items(items) = group_by else {
            return unsupported("GROUP BY ALL");
        };
        let mut keys = Vec::new();
        for item in items {
            let GroupByItem::Expr(e) = item else {
                return unsupported("ROLLUP, CUBE and GROUPING SETS");
            };
            if let Expr::Literal(Literal::Int(t)) = e.unnested() {
                let n: usize = t
                    .parse()
                    .map_err(|_| EvalError::Unsupported("ordinal".into()))?;
                match s.projection.get(n.wrapping_sub(1)) {
                    Some(SelectItem::Expr { expr, .. }) => {
                        keys.push(expr.clone());
                        continue;
                    }
                    _ => return unsupported("an ordinal that names no expression"),
                }
            }
            if let Expr::Identifier(id) = e.unnested() {
                let name = lower(&id.value);
                let is_column = sources.iter().any(|src| src.columns.contains(&name));
                if is_column && shadowing_alias(s, &name) {
                    return unsupported("a GROUP BY name that is also a select alias");
                }
                if !is_column {
                    if let Some(SelectItem::Expr { expr, .. }) = s
                        .projection
                        .iter()
                        .find(|i| i.output_name().map(|n| lower(&n)) == Some(name.clone()))
                    {
                        keys.push(expr.clone());
                        continue;
                    }
                }
            }
            keys.push(e.clone());
        }
        Ok(keys)
    }

    fn from(&self, from: &[TableWithJoins], env: &Env) -> R<FromRows> {
        let mut sources: Vec<Src> = Vec::new();
        let mut rows: Vec<Vec<Value>> = vec![Vec::new()];
        let mut using: Vec<(String, usize)> = Vec::new();
        for (i, t) in from.iter().enumerate() {
            if i > 0 && matches!(t.relation, TableFactor::Unnest { .. }) {
                // A comma before UNNEST has the same left-to-right scope as CROSS JOIN.
                let cross = Join {
                    kind: JoinKind::Cross,
                    natural: false,
                    relation: t.relation.clone(),
                    constraint: JoinConstraint::None,
                };
                (sources, rows, using) = self.joins(
                    (sources, rows, using),
                    std::iter::once(&cross).chain(&t.joins),
                    env,
                    0,
                )?;
                continue;
            }
            let (s, r, u) = self.twj(t, env, width(&sources))?;
            if i == 0 {
                sources = s;
                rows = r;
                using = u;
            } else {
                let mut out = Vec::new();
                for a in &rows {
                    for b in &r {
                        self.spend(1)?;
                        let mut row = a.clone();
                        row.extend(b.iter().cloned());
                        out.push(row);
                    }
                }
                rows = out;
                sources.extend(s);
                using.extend(u);
            }
        }
        Ok((sources, rows, using))
    }

    fn twj(&self, t: &TableWithJoins, env: &Env, offset: usize) -> R<FromRows> {
        self.joins(
            self.factor(&t.relation, env, offset)?,
            &t.joins,
            env,
            offset,
        )
    }

    fn joins<'a>(
        &self,
        (mut sources, mut rows, mut using): FromRows,
        joins: impl IntoIterator<Item = &'a Join>,
        env: &Env,
        offset: usize,
    ) -> R<FromRows> {
        for join in joins {
            if join.natural {
                return unsupported("NATURAL JOIN");
            }
            let lw = width(&sources) - offset;
            // A lateral right side has a fixed shape even when there are no
            // left rows. Evaluate its array only in the scope of each left row.
            let mut lateral = None;
            let (rs, rrows, ru) = match &join.relation {
                TableFactor::Unnest {
                    array,
                    alias,
                    with_offset,
                } if matches!(
                    join.kind,
                    JoinKind::Inner | JoinKind::Cross | JoinKind::Left
                ) =>
                {
                    lateral = Some((
                        array,
                        with_offset.is_some(),
                        Rc::new(sources.clone()),
                        Rc::new(using.clone()),
                    ));
                    (
                        vec![unnest_source(alias, with_offset, offset + lw)],
                        Vec::new(),
                        Vec::new(),
                    )
                }
                _ => self.factor(&join.relation, env, offset + lw)?,
            };
            let rw = width(&rs) - offset - lw;
            let mut all_sources = sources.clone();
            all_sources.extend(rs.clone());
            let mut merged = using.clone();
            merged.extend(ru);
            // the ON condition, or the USING equalities
            let mut using_pairs: Vec<(usize, usize)> = Vec::new();
            let on: Option<&Expr> = match &join.constraint {
                JoinConstraint::On(e) => Some(e),
                JoinConstraint::None => None,
                JoinConstraint::Using(cols) => {
                    if join.kind == JoinKind::Full {
                        return unsupported("FULL JOIN USING");
                    }
                    for c in cols {
                        let name = lower(&c.value);
                        let l = match using.iter().find(|(n, _)| *n == name) {
                            Some((_, i)) => *i,
                            None => unique_column(&sources, &name)?,
                        };
                        let r = unique_column(&rs, &name)?;
                        using_pairs.push((l, r));
                        merged.retain(|(n, _)| *n != name);
                        merged.push((name, if join.kind == JoinKind::Right { r } else { l }));
                    }
                    None
                }
            };
            let src_rc = Rc::new(all_sources.clone());
            let using_rc = Rc::new(merged.clone());
            let matches = |l: &Vec<Value>, r: &Vec<Value>| -> R<bool> {
                self.spend(1)?;
                let mut row = l.clone();
                row.extend(r.iter().cloned());
                for (a, b) in &using_pairs {
                    let (x, y) = (&row[*a - offset], &row[*b - offset]);
                    if x.is_null() || y.is_null() {
                        return Ok(false);
                    }
                    match x.sql_cmp(y) {
                        Some(std::cmp::Ordering::Equal) => {}
                        Some(_) => return Ok(false),
                        None => return runtime("incomparable USING columns"),
                    }
                }
                match on {
                    None => Ok(true),
                    Some(e) => {
                        let mut padded = vec![Value::Null; offset];
                        padded.extend(row);
                        let mut e2 = env.clone();
                        e2.push(Frame {
                            sources: src_rc.clone(),
                            using: using_rc.clone(),
                            row: Rc::new(padded),
                            group: None,
                        });
                        Ok(self.truth(e, &e2)? == Some(true))
                    }
                }
            };
            let strip = |row: &Vec<Value>| row.clone();
            let mut out = Vec::new();
            match join.kind {
                JoinKind::Inner | JoinKind::Cross | JoinKind::Left | JoinKind::Full => {
                    let mut right_hit = vec![false; rrows.len()];
                    for l in &rows {
                        let expanded;
                        let right = if let Some((array, with_offset, left, left_using)) = &lateral {
                            let mut padded = vec![Value::Null; offset];
                            padded.extend_from_slice(l);
                            let mut e2 = env.clone();
                            e2.push(Frame {
                                sources: left.clone(),
                                using: left_using.clone(),
                                row: Rc::new(padded),
                                group: None,
                            });
                            expanded = self.unnest_rows(array, *with_offset, &e2)?;
                            // Bound the cost of copying an array-valued left row for each element.
                            let weight: usize = l
                                .iter()
                                .map(|v| match v {
                                    Value::Array(a) => a.len(),
                                    _ => 1,
                                })
                                .sum();
                            self.spend(weight.saturating_mul(expanded.len()))?;
                            &expanded
                        } else {
                            &rrows
                        };
                        let mut hit = false;
                        for (j, r) in right.iter().enumerate() {
                            if matches(l, r)? {
                                hit = true;
                                if join.kind == JoinKind::Full {
                                    right_hit[j] = true;
                                }
                                let mut row = strip(l);
                                row.extend(r.iter().cloned());
                                out.push(row);
                            }
                        }
                        if !hit && matches!(join.kind, JoinKind::Left | JoinKind::Full) {
                            let mut row = strip(l);
                            row.extend(std::iter::repeat_n(Value::Null, rw));
                            out.push(row);
                        }
                    }
                    if join.kind == JoinKind::Full {
                        for (j, r) in rrows.iter().enumerate() {
                            if !right_hit[j] {
                                let mut row = vec![Value::Null; lw];
                                row.extend(r.iter().cloned());
                                out.push(row);
                            }
                        }
                    }
                }
                JoinKind::Right => {
                    for r in &rrows {
                        let mut hit = false;
                        for l in &rows {
                            if matches(l, r)? {
                                hit = true;
                                let mut row = strip(l);
                                row.extend(r.iter().cloned());
                                out.push(row);
                            }
                        }
                        if !hit {
                            let mut row = vec![Value::Null; lw];
                            row.extend(r.iter().cloned());
                            out.push(row);
                        }
                    }
                }
            }
            sources = all_sources;
            rows = out;
            using = merged;
        }
        Ok((sources, rows, using))
    }

    fn factor(&self, f: &TableFactor, env: &Env, offset: usize) -> R<FromRows> {
        match f {
            TableFactor::Table {
                name,
                alias,
                system_time: None,
                sample: None,
            } => {
                let parts = name.parts();
                let alias = alias
                    .as_ref()
                    .map(|a| lower(&a.value))
                    .unwrap_or_else(|| lower(&name.base_name()));
                if parts.len() == 1 {
                    let key = lower(&parts[0]);
                    let cte = self
                        .ctes
                        .borrow()
                        .iter()
                        .rev()
                        .find(|(n, _)| *n == key)
                        .map(|(_, r)| r.clone());
                    if let Some(rel) = cte {
                        return Ok((
                            vec![Src {
                                alias: Some(alias),
                                columns: rel.columns.clone(),
                                offset,
                            }],
                            rel.rows.clone(),
                            Vec::new(),
                        ));
                    }
                }
                let Some(table) = self.db.lookup(&name.table_name()) else {
                    return unsupported(format!("unknown table {}", name.dotted()));
                };
                self.spend(table.rows.len())?;
                Ok((
                    vec![Src {
                        alias: Some(alias),
                        columns: table.columns.iter().map(|c| lower(c)).collect(),
                        offset,
                    }],
                    table.rows.clone(),
                    Vec::new(),
                ))
            }
            TableFactor::Derived {
                subquery,
                alias,
                sample: None,
            } => {
                let rel = self.query(subquery, env)?;
                Ok((
                    vec![Src {
                        alias: alias.as_ref().map(|a| lower(&a.value)),
                        columns: rel.columns.clone(),
                        offset,
                    }],
                    rel.rows,
                    Vec::new(),
                ))
            }
            TableFactor::NestedJoin { table, alias: None } => self.twj(table, env, offset),
            TableFactor::Unnest {
                array,
                alias,
                with_offset,
            } => {
                let rows = self.unnest_rows(array, with_offset.is_some(), env)?;
                Ok((
                    vec![unnest_source(alias, with_offset, offset)],
                    rows,
                    Vec::new(),
                ))
            }
            TableFactor::Pivot {
                table,
                aggregates,
                value_column,
                values,
                alias,
            } => {
                let input = self.factor(table, env, 0)?;
                let rel = self.pivot(input, aggregates, value_column, values)?;
                reshape::output(rel, alias, offset)
            }
            TableFactor::Unpivot {
                table,
                include_nulls,
                value_columns,
                name_column,
                columns,
                alias,
            } => {
                let input = self.factor(table, env, 0)?;
                let rel = self.unpivot(
                    input,
                    include_nulls.unwrap_or(false),
                    value_columns,
                    name_column,
                    columns,
                )?;
                reshape::output(rel, alias, offset)
            }
            _ => unsupported("this FROM item"),
        }
    }

    /// The row position of a column reference in one frame's sources, if it is there.
    fn column_index(
        &self,
        parts: &[String],
        sources: &[Src],
        using: &[(String, usize)],
    ) -> R<Option<usize>> {
        let first = lower(&parts[0]);
        if parts.len() >= 2 {
            if let Some(src) = sources
                .iter()
                .find(|s| s.alias.as_deref() == Some(first.as_str()))
            {
                if parts.len() > 2 {
                    return unsupported("struct field paths");
                }
                let col = lower(&parts[1]);
                let hits: Vec<usize> = src
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| **c == col)
                    .map(|(i, _)| i)
                    .collect();
                return match hits.as_slice() {
                    [i] => Ok(Some(src.offset + i)),
                    [] => unsupported(format!("no column {col} in {first}")),
                    _ => unsupported(format!("column {col} repeats in {first}")),
                };
            }
        }
        if parts.len() == 1
            && sources
                .iter()
                .any(|s| s.alias.as_deref() == Some(first.as_str()))
        {
            let col_here = sources.iter().any(|s| s.columns.contains(&first));
            if !col_here {
                return unsupported("a table alias used as a value");
            }
        }
        if let Some((_, i)) = using.iter().find(|(n, _)| *n == first) {
            if parts.len() > 1 {
                return unsupported("struct field paths");
            }
            return Ok(Some(*i));
        }
        let mut hits = Vec::new();
        for s in sources {
            for (i, c) in s.columns.iter().enumerate() {
                if *c == first {
                    hits.push(s.offset + i);
                }
            }
        }
        match hits.as_slice() {
            [] => Ok(None),
            [i] => {
                if parts.len() > 1 {
                    return unsupported("struct field paths");
                }
                Ok(Some(*i))
            }
            _ => unsupported(format!("column {first} is ambiguous")),
        }
    }

    fn column(&self, parts: &[String], env: &Env) -> R<Value> {
        for (depth, frame) in env.iter().enumerate().rev() {
            if let Some(idx) = self.column_index(parts, &frame.sources, &frame.using)? {
                if let Some(group) = &frame.group {
                    // in an aggregate query only grouped columns can be read
                    if let Some(k) = group.key_columns.iter().position(|c| *c == Some(idx)) {
                        return Ok(group.key_values[k].clone());
                    }
                    let _ = depth;
                    return unsupported("a column that is neither grouped nor aggregated");
                }
                return Ok(frame.row[idx].clone());
            }
        }
        unsupported(format!("unknown column {}", parts.join(".")))
    }

    fn truth(&self, e: &Expr, env: &Env) -> R<Option<bool>> {
        match self.eval(e, env)? {
            Value::Null => Ok(None),
            Value::Bool(b) => Ok(Some(b)),
            other => runtime(format!("{} used as a condition", other.type_name())),
        }
    }

    fn eval(&self, e: &Expr, env: &Env) -> R<Value> {
        self.spend(1)?;
        let e = e.unnested();
        if let Some(frame) = env.last() {
            if let Some(group) = &frame.group {
                if let Some(i) = group.keys.iter().position(|k| k.unnested() == e) {
                    return Ok(group.key_values[i].clone());
                }
                if let Expr::Function(f) = e {
                    if is_aggregate_call(f) {
                        return self.aggregate(f, &group.rows, env);
                    }
                }
                if matches!(
                    e,
                    Expr::Subquery(_)
                        | Expr::Exists(_)
                        | Expr::InSubquery { .. }
                        | Expr::ArraySubquery(_)
                ) {
                    return unsupported("subqueries in an aggregate query");
                }
            }
        }
        match e {
            Expr::Literal(lit) => literal(lit),
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                let parts = crate::util::column_parts(e).expect("column");
                self.column(&parts, env)
            }
            Expr::UnaryOp { op, expr } => {
                let v = self.eval(expr, env)?;
                match op {
                    UnaryOperator::Not => match v {
                        Value::Null => Ok(Value::Null),
                        Value::Bool(b) => Ok(Value::Bool(!b)),
                        _ => runtime("NOT of a non-boolean"),
                    },
                    UnaryOperator::Minus => match v {
                        Value::Null => Ok(Value::Null),
                        Value::Int(i) => i
                            .checked_neg()
                            .map(Value::Int)
                            .ok_or_else(|| EvalError::Runtime("overflow".into())),
                        Value::Float(f) => Ok(Value::Float(-f)),
                        Value::Numeric(d) => Ok(Value::Numeric(-d)),
                        _ => runtime("negation of a non-number"),
                    },
                    UnaryOperator::Plus => Ok(v),
                    UnaryOperator::BitNot => match v {
                        Value::Null => Ok(Value::Null),
                        Value::Int(i) => Ok(Value::Int(!i)),
                        _ => runtime("~ of a non-integer"),
                    },
                }
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                let (a, b) = (self.truth(left, env)?, self.truth(right, env)?);
                Ok(match (a, b) {
                    (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                })
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Or,
                right,
            } => {
                let (a, b) = (self.truth(left, env)?, self.truth(right, env)?);
                Ok(match (a, b) {
                    (Some(true), _) | (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                })
            }
            Expr::BinaryOp { left, op, right } => {
                let a = self.eval(left, env)?;
                let b = self.eval(right, env)?;
                binary(&a, *op, &b)
            }
            Expr::IsNull { expr, negated } => {
                let v = self.eval(expr, env)?;
                Ok(Value::Bool(v.is_null() != *negated))
            }
            Expr::IsBool {
                expr,
                value,
                negated,
            } => {
                let t = self.truth(expr, env)?;
                let hit = match value {
                    Some(b) => t == Some(*b),
                    None => t.is_none(),
                };
                Ok(Value::Bool(hit != *negated))
            }
            Expr::IsDistinctFrom {
                left,
                right,
                negated,
            } => {
                let a = self.eval(left, env)?;
                let b = self.eval(right, env)?;
                let same = match (&a, &b) {
                    (Value::Null, Value::Null) => true,
                    (Value::Null, _) | (_, Value::Null) => false,
                    _ => compare(&a, &b)? == std::cmp::Ordering::Equal,
                };
                Ok(Value::Bool(same == *negated))
            }
            Expr::Array {
                elements,
                element_type,
                ..
            } => {
                let mut values = Vec::new();
                let mut ty = None;
                for item in elements {
                    let v = self.eval(item, env)?;
                    if !v.is_null() {
                        if matches!(v, Value::Array(_)) || ty.is_some_and(|t| t != v.type_name()) {
                            return unsupported("nested or mixed-type array");
                        }
                        ty = Some(v.type_name());
                    }
                    values.push(v);
                }
                if let (Some(t), Some(actual)) = (element_type, ty) {
                    if DataType::from_name(actual).as_ref() != Some(t.as_ref()) {
                        return unsupported("array element coercion");
                    }
                }
                Ok(Value::Array(values))
            }
            Expr::InUnnest {
                expr,
                array,
                negated,
            } => {
                let x = self.eval(expr, env)?;
                let values = self.array_values(array, env)?;
                Ok(negate_opt(in_values(&x, &values)?, *negated))
            }
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let x = self.eval(expr, env)?;
                let mut values = Vec::new();
                for item in list {
                    values.push(self.eval(item, env)?);
                }
                Ok(negate_opt(in_values(&x, &values)?, *negated))
            }
            Expr::InSubquery {
                expr,
                subquery,
                negated,
            } => {
                let x = self.eval(expr, env)?;
                let rel = self.query(subquery, env)?;
                if rel.columns.len() != 1 {
                    return unsupported("IN subquery with several columns");
                }
                let values: Vec<Value> = rel.rows.into_iter().map(|mut r| r.remove(0)).collect();
                if values.is_empty() {
                    return Ok(Value::Bool(*negated));
                }
                Ok(negate_opt(in_values(&x, &values)?, *negated))
            }
            Expr::Exists(q) => {
                let rel = self.query(q, env)?;
                Ok(Value::Bool(!rel.rows.is_empty()))
            }
            Expr::Subquery(q) => {
                let rel = self.query(q, env)?;
                if rel.columns.len() != 1 {
                    return unsupported("a scalar subquery with several columns");
                }
                match rel.rows.len() {
                    0 => Ok(Value::Null),
                    1 => Ok(rel.rows[0][0].clone()),
                    _ => runtime("a scalar subquery returned more than one row"),
                }
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                let x = self.eval(expr, env)?;
                let lo = self.eval(low, env)?;
                let hi = self.eval(high, env)?;
                let a = cmp3(&x, &lo, |o| o.is_ge())?;
                let b = cmp3(&x, &hi, |o| o.is_le())?;
                let both = match (a, b) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                };
                Ok(negate_opt(both, *negated))
            }
            Expr::Like {
                expr,
                negated,
                pattern,
            } => {
                let x = self.eval(expr, env)?;
                let p = self.eval(pattern, env)?;
                match (x, p) {
                    (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                    (Value::Str(s), Value::Str(p)) => {
                        Ok(Value::Bool(self.like(&s, &p)? != *negated))
                    }
                    _ => unsupported("LIKE on bytes or non-strings"),
                }
            }
            Expr::Case {
                operand,
                branches,
                else_result,
            } => {
                let base = match operand {
                    Some(o) => Some(self.eval(o, env)?),
                    None => None,
                };
                for b in branches {
                    let hit = match &base {
                        Some(v) => {
                            let w = self.eval(&b.condition, env)?;
                            if v.is_null() || w.is_null() {
                                false
                            } else {
                                shared_domain_eq(v, &w)?
                            }
                        }
                        None => self.truth(&b.condition, env)? == Some(true),
                    };
                    if hit {
                        return self.eval(&b.result, env);
                    }
                }
                match else_result {
                    Some(x) => self.eval(x, env),
                    None => Ok(Value::Null),
                }
            }
            Expr::Cast {
                expr,
                data_type,
                safe,
                format: None,
                time_zone: None,
            } => {
                let v = self.eval(expr, env)?;
                match cast(v, data_type) {
                    Ok(v) => Ok(v),
                    Err(EvalError::Runtime(_)) if *safe => Ok(Value::Null),
                    Err(e) => Err(e),
                }
            }
            Expr::Function(f) => self.function(f, env),
            _ => unsupported("this expression"),
        }
    }

    fn unnest_rows(&self, array: &Expr, with_offset: bool, env: &Env) -> R<Vec<Vec<Value>>> {
        Ok(self
            .array_values(array, env)?
            .into_iter()
            .enumerate()
            .map(|(i, v)| {
                if with_offset {
                    vec![v, Value::Int(i as i64)]
                } else {
                    vec![v]
                }
            })
            .collect())
    }

    fn array_values(&self, array: &Expr, env: &Env) -> R<Vec<Value>> {
        match self.eval(array, env)? {
            Value::Array(values) => {
                self.spend(values.len())?;
                Ok(values)
            }
            Value::Null => Ok(Vec::new()),
            _ => unsupported("UNNEST of a non-array"),
        }
    }

    fn args(&self, f: &Function, env: &Env) -> R<Vec<Value>> {
        let mut out = Vec::new();
        for a in &f.args {
            match a {
                FunctionArg::Expr(e) => out.push(self.eval(e, env)?),
                _ => return unsupported("non-expression arguments"),
            }
        }
        Ok(out)
    }

    fn function(&self, f: &Function, env: &Env) -> R<Value> {
        if f.over.is_some() {
            return unsupported("window functions");
        }
        if is_aggregate_call(f) {
            return unsupported("an aggregate outside an aggregate query");
        }
        let name = f.upper_name();
        let (safe, base) = match name.strip_prefix("SAFE.") {
            Some(b) => (true, b.to_string()),
            None => (false, name.clone()),
        };
        // lazily evaluated forms
        match base.as_str() {
            "IF" => {
                if f.args.len() != 3 {
                    return unsupported("IF arity");
                }
                let FunctionArg::Expr(c) = &f.args[0] else {
                    return unsupported("IF");
                };
                let pick = if self.truth(c, env)? == Some(true) {
                    1
                } else {
                    2
                };
                let FunctionArg::Expr(x) = &f.args[pick] else {
                    return unsupported("IF");
                };
                return self.eval(x, env);
            }
            "COALESCE" | "IFNULL" => {
                for a in &f.args {
                    let FunctionArg::Expr(x) = a else {
                        return unsupported("COALESCE");
                    };
                    let v = self.eval(x, env)?;
                    if !v.is_null() {
                        return Ok(v);
                    }
                }
                return Ok(Value::Null);
            }
            _ => {}
        }
        let args = self.args(f, env)?;
        let result = scalar(&base, &args);
        match result {
            Err(EvalError::Runtime(_)) if safe => Ok(Value::Null),
            other => other,
        }
    }

    fn aggregate(&self, f: &Function, rows: &[Rc<Vec<Value>>], env: &Env) -> R<Value> {
        if f.having.is_some()
            || !f.order_by.is_empty()
            || f.limit.is_some()
            || f.null_treatment.is_some()
        {
            return unsupported("aggregate modifiers");
        }
        let name = f.upper_name();
        let frame = env.last().expect("frame");
        let mut values = Vec::new();
        let star = matches!(f.args.as_slice(), [FunctionArg::Wildcard]);
        if !star {
            let [FunctionArg::Expr(arg)] = f.args.as_slice() else {
                return unsupported("aggregate arity");
            };
            for row in rows {
                let mut e2: Env = env[..env.len() - 1].to_vec();
                e2.push(Frame {
                    sources: frame.sources.clone(),
                    using: frame.using.clone(),
                    row: row.clone(),
                    group: None,
                });
                values.push(self.eval(arg, &e2)?);
            }
        }
        if f.distinct {
            values = dedup(values.into_iter().map(|v| vec![v]).collect())
                .into_iter()
                .map(|mut r| r.remove(0))
                .collect();
        }
        let present: Vec<&Value> = values.iter().filter(|v| !v.is_null()).collect();
        match name.as_str() {
            "COUNT" => Ok(Value::Int(
                if star { rows.len() } else { present.len() } as i64
            )),
            "COUNTIF" => {
                let mut n = 0;
                for v in &values {
                    match v {
                        Value::Bool(true) => n += 1,
                        Value::Bool(false) | Value::Null => {}
                        _ => return runtime("COUNTIF of a non-boolean"),
                    }
                }
                Ok(Value::Int(n))
            }
            "SUM" => {
                if present.is_empty() {
                    return Ok(Value::Null);
                }
                let mut acc = present[0].clone();
                for v in &present[1..] {
                    acc = binary(&acc, BinaryOperator::Plus, v)?;
                }
                if !acc.is_numeric() {
                    return runtime("SUM of a non-number");
                }
                Ok(acc)
            }
            "AVG" => {
                if present.is_empty() {
                    return Ok(Value::Null);
                }
                if present.iter().all(|v| matches!(v, Value::Numeric(_))) {
                    let mut acc = Decimal::ZERO;
                    for v in &present {
                        if let Value::Numeric(d) = v {
                            acc = acc
                                .checked_add(*d)
                                .ok_or_else(|| EvalError::Runtime("overflow".into()))?;
                        }
                    }
                    return Ok(Value::Numeric(acc / Decimal::from(present.len() as i64)));
                }
                let mut acc = 0.0;
                for v in &present {
                    acc += v
                        .as_f64()
                        .ok_or_else(|| EvalError::Runtime("AVG of a non-number".into()))?;
                }
                Ok(Value::Float(acc / present.len() as f64))
            }
            "MIN" | "MAX" => {
                let mut best: Option<&Value> = None;
                for v in present {
                    best = Some(match best {
                        None => v,
                        Some(b) => {
                            let o = compare(v, b)?;
                            if (name == "MIN" && o.is_lt()) || (name == "MAX" && o.is_gt()) {
                                v
                            } else {
                                b
                            }
                        }
                    });
                }
                Ok(best.cloned().unwrap_or(Value::Null))
            }
            "LOGICAL_AND" | "LOGICAL_OR" => {
                if present.is_empty() {
                    return Ok(Value::Null);
                }
                let mut acc = name == "LOGICAL_AND";
                for v in present {
                    let Value::Bool(b) = v else {
                        return runtime("LOGICAL_AND of a non-boolean");
                    };
                    if name == "LOGICAL_AND" {
                        acc &= *b;
                    } else {
                        acc |= *b;
                    }
                }
                Ok(Value::Bool(acc))
            }
            _ => unsupported(format!("the aggregate {name}")),
        }
    }
}

/// Whether a select item is named `name` (lower case) and is not the column of that name. In
/// `GROUP BY`, `HAVING` and `ORDER BY` such an alias overrides a `FROM` column of the same name,
/// even inside an aggregate's arguments. This evaluator resolves names to columns, so it
/// refuses those names rather than read the column.
fn shadowing_alias(s: &Select, name: &str) -> bool {
    s.projection.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => {
            item.output_name().is_some_and(|n| lower(&n) == name)
                && !expr
                    .unnested()
                    .column_parts()
                    .and_then(|parts| parts.last().map(|last| lower(last) == name))
                    .unwrap_or(false)
        }
        _ => false,
    })
}

/// Whether `e` or anything inside it (subqueries included) names a [`shadowing_alias`].
fn names_shadowing_alias(s: &Select, e: &Expr) -> bool {
    struct Names<'a> {
        select: &'a Select,
        found: bool,
    }
    impl Visitor for Names<'_> {
        fn visit_expr(&mut self, expr: &Expr) {
            if let Expr::Identifier(id) = expr {
                self.found |= shadowing_alias(self.select, &lower(&id.value));
            }
        }
    }
    let mut names = Names {
        select: s,
        found: false,
    };
    walk_expr(e, &mut names);
    names.found
}

fn unnest_source(alias: &Option<Ident>, with_offset: &Option<Option<Ident>>, offset: usize) -> Src {
    let mut columns = vec![alias.as_ref().map(|a| lower(&a.value)).unwrap_or_default()];
    if let Some(name) = with_offset {
        columns.push(
            name.as_ref()
                .map(|a| lower(&a.value))
                .unwrap_or_else(|| "offset".into()),
        );
    }
    Src {
        alias: None,
        columns,
        offset,
    }
}

fn width(sources: &[Src]) -> usize {
    sources
        .iter()
        .map(|s| s.offset + s.columns.len())
        .max()
        .unwrap_or(0)
}

fn column_name(sources: &[Src], idx: usize) -> String {
    for s in sources {
        if idx >= s.offset && idx < s.offset + s.columns.len() {
            return s.columns[idx - s.offset].clone();
        }
    }
    String::new()
}

fn unique_column(sources: &[Src], name: &str) -> R<usize> {
    let mut hits = Vec::new();
    for s in sources {
        for (i, c) in s.columns.iter().enumerate() {
            if c == name {
                hits.push(s.offset + i);
            }
        }
    }
    match hits.as_slice() {
        [i] => Ok(*i),
        [] => unsupported(format!("USING column {name} not found")),
        _ => unsupported(format!("USING column {name} is ambiguous")),
    }
}

fn star_indices(
    sources: &[Src],
    using: &[(String, usize)],
    qualifier: Option<&str>,
    options: &WildcardOptions,
) -> R<Vec<usize>> {
    if !options.replace.is_empty() {
        return unsupported("SELECT * REPLACE");
    }
    let except: Vec<String> = options.except.iter().map(|i| lower(&i.value)).collect();
    let mut out = Vec::new();
    match qualifier {
        Some(q) => {
            let q = lower(q);
            let Some(src) = sources
                .iter()
                .find(|s| s.alias.as_deref() == Some(q.as_str()))
            else {
                return unsupported("a qualified * that names no FROM item");
            };
            for (i, c) in src.columns.iter().enumerate() {
                if !except.contains(c) {
                    out.push(src.offset + i);
                }
            }
        }
        None => {
            // USING columns once, first; then every other column
            let merged: Vec<&String> = using.iter().map(|(n, _)| n).collect();
            for (n, i) in using {
                if !except.contains(n) {
                    out.push(*i);
                }
            }
            for s in sources {
                for (i, c) in s.columns.iter().enumerate() {
                    if merged.contains(&c) || except.contains(c) {
                        continue;
                    }
                    out.push(s.offset + i);
                }
            }
        }
    }
    Ok(out)
}

fn dedup(rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut seen = std::collections::HashSet::new();
    rows.into_iter()
        .filter(|r| seen.insert(row_key(r)))
        .collect()
}

/// Set operations coerce a column to the common numeric type.
fn coerce_columns(a: &mut [Vec<Value>], b: &mut [Vec<Value>], n: usize) {
    for c in 0..n {
        let has_float = a
            .iter()
            .chain(b.iter())
            .any(|r| matches!(r[c], Value::Float(_)));
        if has_float {
            for r in a.iter_mut().chain(b.iter_mut()) {
                if let Value::Int(i) = r[c] {
                    r[c] = Value::Float(i as f64);
                }
            }
        }
    }
}

fn negate_opt(v: Option<bool>, negated: bool) -> Value {
    match v {
        None => Value::Null,
        Some(b) => Value::Bool(b != negated),
    }
}

fn in_values(x: &Value, values: &[Value]) -> R<Option<bool>> {
    if values.is_empty() {
        return Ok(Some(false));
    }
    if x.is_null() {
        return Ok(None);
    }
    let mut saw_null = false;
    for v in values {
        if v.is_null() {
            saw_null = true;
            continue;
        }
        if shared_domain_eq(x, v)? {
            return Ok(Some(true));
        }
    }
    Ok(if saw_null { None } else { Some(false) })
}

/// Equality of two non-NULL values of a simple `CASE` or an `IN` list. BigQuery compares the
/// operand and every `WHEN` value (or list item) in one common supertype, which a FLOAT64 among
/// them makes FLOAT64. This evaluator sees values, not types, so two exact numbers (INT64 or
/// NUMERIC) that differ but become the same FLOAT64 are refused: whether they match depends on a
/// type it does not know.
fn shared_domain_eq(a: &Value, b: &Value) -> R<bool> {
    let equal = compare(a, b)? == std::cmp::Ordering::Equal;
    let exact = |v: &Value| matches!(v, Value::Int(_) | Value::Numeric(_));
    if !equal && exact(a) && exact(b) && a.as_f64().is_some() && a.as_f64() == b.as_f64() {
        return unsupported(
            "a simple CASE or IN comparison whose result depends on the common type",
        );
    }
    Ok(equal)
}

fn compare(a: &Value, b: &Value) -> R<std::cmp::Ordering> {
    if let (Value::Float(x), _) | (_, Value::Float(x)) = (a, b) {
        if x.is_nan() {
            return unsupported("NaN comparisons");
        }
    }
    a.sql_cmp(b).ok_or_else(|| {
        EvalError::Unsupported(format!(
            "comparing {} with {}",
            a.type_name(),
            b.type_name()
        ))
    })
}

fn cmp3(a: &Value, b: &Value, f: impl Fn(std::cmp::Ordering) -> bool) -> R<Option<bool>> {
    if a.is_null() || b.is_null() {
        return Ok(None);
    }
    Ok(Some(f(compare(a, b)?)))
}

fn binary(a: &Value, op: BinaryOperator, b: &Value) -> R<Value> {
    use BinaryOperator::*;
    match op {
        Eq | NotEq | Lt | LtEq | Gt | GtEq => {
            if a.is_null() || b.is_null() {
                return Ok(Value::Null);
            }
            let o = compare(a, b)?;
            Ok(Value::Bool(match op {
                Eq => o.is_eq(),
                NotEq => o.is_ne(),
                Lt => o.is_lt(),
                LtEq => o.is_le(),
                Gt => o.is_gt(),
                _ => o.is_ge(),
            }))
        }
        Concat => match (a, b) {
            (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
            (Value::Str(x), Value::Str(y)) => Ok(Value::Str(format!("{x}{y}"))),
            _ => unsupported("|| of non-strings"),
        },
        Plus | Minus | Multiply | Divide => {
            if a.is_null() || b.is_null() {
                return Ok(Value::Null);
            }
            arith(a, op, b)
        }
        _ => unsupported("bitwise operators"),
    }
}

fn arith(a: &Value, op: BinaryOperator, b: &Value) -> R<Value> {
    use BinaryOperator::*;
    let overflow = || EvalError::Runtime("arithmetic overflow".into());
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => match op {
            Plus => x.checked_add(*y).map(Value::Int).ok_or_else(overflow),
            Minus => x.checked_sub(*y).map(Value::Int).ok_or_else(overflow),
            Multiply => x.checked_mul(*y).map(Value::Int).ok_or_else(overflow),
            _ => {
                if *y == 0 {
                    return runtime("division by zero");
                }
                Ok(Value::Float(*x as f64 / *y as f64))
            }
        },
        (Value::Numeric(_), _) | (_, Value::Numeric(_))
            if !matches!(a, Value::Float(_)) && !matches!(b, Value::Float(_)) =>
        {
            let x = to_decimal(a)?;
            let y = to_decimal(b)?;
            let r = match op {
                Plus => x.checked_add(y),
                Minus => x.checked_sub(y),
                Multiply => x.checked_mul(y),
                _ => {
                    if y.is_zero() {
                        return runtime("division by zero");
                    }
                    x.checked_div(y)
                }
            };
            r.map(Value::Numeric).ok_or_else(overflow)
        }
        _ => {
            let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) else {
                return unsupported("arithmetic on non-numbers");
            };
            let r = match op {
                Plus => x + y,
                Minus => x - y,
                Multiply => x * y,
                _ => {
                    if y == 0.0 {
                        return runtime("division by zero");
                    }
                    x / y
                }
            };
            if !r.is_finite() {
                return runtime("floating point overflow");
            }
            Ok(Value::Float(r))
        }
    }
}

fn to_decimal(v: &Value) -> R<Decimal> {
    match v {
        Value::Int(i) => Ok(Decimal::from(*i)),
        Value::Numeric(d) => Ok(*d),
        _ => unsupported("NUMERIC arithmetic with this type"),
    }
}

fn literal(lit: &Literal) -> R<Value> {
    Ok(match lit {
        Literal::Null => Value::Null,
        Literal::Bool(b) => Value::Bool(*b),
        Literal::Int(t) => {
            let v = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                i64::from_str_radix(h, 16).ok()
            } else {
                t.parse().ok()
            };
            Value::Int(
                v.ok_or_else(|| EvalError::Unsupported("an integer literal out of range".into()))?,
            )
        }
        Literal::Float(t) => Value::Float(
            t.parse()
                .map_err(|_| EvalError::Unsupported("float literal".into()))?,
        ),
        Literal::Numeric(t) => Value::Numeric(
            Decimal::from_str(t.trim())
                .map_err(|_| EvalError::Unsupported("NUMERIC literal".into()))?,
        ),
        Literal::String(s) => Value::Str(s.value.clone()),
        Literal::Date(t) => Value::Date(
            parse_date(t).ok_or_else(|| EvalError::Runtime("invalid DATE literal".into()))?,
        ),
        _ => return unsupported("this literal"),
    })
}

impl Evaluator<'_> {
    fn like(&self, s: &str, p: &str) -> R<bool> {
        let s: Vec<char> = s.chars().collect();
        let mut pat: Vec<(char, bool)> = Vec::new(); // (char, literal)
        let mut chars = p.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                let Some(n) = chars.next() else {
                    return runtime("LIKE pattern ends with a backslash");
                };
                pat.push((n, true));
            } else {
                pat.push((c, false));
            }
        }
        let mut si = 0usize;
        let mut pi = 0usize;
        let mut star: Option<usize> = None;
        let mut match_si = 0usize;
        let mut steps = 0usize;
        while si < s.len() {
            steps += 1;
            if steps == 64 {
                self.spend(64)?;
                steps = 0;
            }
            match pat.get(pi) {
                Some(('%', false)) => {
                    star = Some(pi);
                    pi += 1;
                    match_si = si;
                }
                Some(('_', false)) => {
                    si += 1;
                    pi += 1;
                }
                Some((c, _)) if *c == s[si] => {
                    si += 1;
                    pi += 1;
                }
                _ => match star {
                    Some(star_pi) => {
                        match_si += 1;
                        si = match_si;
                        pi = star_pi + 1;
                    }
                    None => {
                        if steps > 0 {
                            self.spend(steps)?;
                        }
                        return Ok(false);
                    }
                },
            }
        }
        while matches!(pat.get(pi), Some(('%', false))) {
            steps += 1;
            if steps == 64 {
                self.spend(64)?;
                steps = 0;
            }
            pi += 1;
        }
        if steps > 0 {
            self.spend(steps)?;
        }
        Ok(pi == pat.len())
    }
}

fn cast(v: Value, t: &DataType) -> R<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    match t {
        DataType::Int64 => match v {
            Value::Int(_) => Ok(v),
            Value::Bool(b) => Ok(Value::Int(b as i64)),
            Value::Float(f) => {
                let r = f.round();
                if !r.is_finite() || r.abs() >= 9.2e18 {
                    return runtime("cast overflow");
                }
                Ok(Value::Int(r as i64))
            }
            Value::Numeric(d) => d
                .round_dp_with_strategy(0, rust_decimal::RoundingStrategy::MidpointAwayFromZero)
                .to_i64()
                .map(Value::Int)
                .ok_or_else(|| EvalError::Runtime("cast overflow".into())),
            Value::Str(s) => s
                .trim()
                .parse()
                .map(Value::Int)
                .map_err(|_| EvalError::Runtime("bad INT64".into())),
            Value::Date(_) => unsupported("DATE to INT64"),
            Value::Array(_) => unsupported("ARRAY to INT64"),
            Value::Null => Ok(Value::Null),
        },
        DataType::Float64 => match v {
            Value::Float(_) => Ok(v),
            Value::Int(i) => Ok(Value::Float(i as f64)),
            Value::Numeric(d) => Ok(Value::Float(d.to_f64().unwrap_or(0.0))),
            Value::Str(s) => s
                .trim()
                .parse()
                .map(Value::Float)
                .map_err(|_| EvalError::Runtime("bad FLOAT64".into())),
            _ => unsupported("this cast"),
        },
        DataType::Numeric(_) => match v {
            Value::Numeric(_) => Ok(v),
            Value::Int(i) => Ok(Value::Numeric(Decimal::from(i))),
            Value::Str(s) => Decimal::from_str(s.trim())
                .map(Value::Numeric)
                .map_err(|_| EvalError::Runtime("bad NUMERIC".into())),
            _ => unsupported("this cast"),
        },
        DataType::String(_) => match v {
            Value::Str(_) => Ok(v),
            Value::Int(i) => Ok(Value::Str(i.to_string())),
            Value::Bool(b) => Ok(Value::Str(b.to_string())),
            Value::Numeric(d) => Ok(Value::Str(d.normalize().to_string())),
            Value::Date(d) => Ok(Value::Str(crate::value::format_date(d))),
            _ => unsupported("FLOAT64 to STRING"),
        },
        DataType::Bool => match v {
            Value::Bool(_) => Ok(v),
            Value::Int(i) => Ok(Value::Bool(i != 0)),
            Value::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" => Ok(Value::Bool(true)),
                "false" => Ok(Value::Bool(false)),
                _ => runtime("bad BOOL"),
            },
            _ => unsupported("this cast"),
        },
        DataType::Date => match v {
            Value::Date(_) => Ok(v),
            Value::Str(s) => parse_date(&s)
                .map(Value::Date)
                .ok_or_else(|| EvalError::Runtime("bad DATE".into())),
            _ => unsupported("this cast"),
        },
        _ => unsupported("this cast"),
    }
}

const SCALARS: &[&str] = &[
    "NULLIF",
    "CONCAT",
    "ABS",
    "SIGN",
    "UPPER",
    "LOWER",
    "LENGTH",
    "CHAR_LENGTH",
    "CHARACTER_LENGTH",
    "TRIM",
    "LTRIM",
    "RTRIM",
    "STARTS_WITH",
    "ENDS_WITH",
    "MOD",
    "DIV",
    "SAFE_DIVIDE",
    "GREATEST",
    "LEAST",
    "ROUND",
    "FLOOR",
    "CEIL",
    "CEILING",
];

fn scalar(name: &str, args: &[Value]) -> R<Value> {
    if let ("ARRAY_LENGTH", [value]) = (name, args) {
        return match value {
            Value::Null => Ok(Value::Null),
            Value::Array(a) => Ok(Value::Int(a.len() as i64)),
            _ => unsupported("ARRAY_LENGTH of a non-array"),
        };
    }
    if !SCALARS.contains(&name) {
        return unsupported(format!("the function {name}"));
    }
    let any_null = args.iter().any(Value::is_null);
    match (name, args) {
        ("NULLIF", [a, b]) => {
            if a.is_null() {
                return Ok(Value::Null);
            }
            if b.is_null() {
                return Ok(a.clone());
            }
            Ok(if compare(a, b)?.is_eq() {
                Value::Null
            } else {
                a.clone()
            })
        }
        _ if any_null && name != "CONCAT" => Ok(Value::Null),
        ("CONCAT", _) => {
            if any_null {
                return Ok(Value::Null);
            }
            let mut out = String::new();
            for a in args {
                match a {
                    Value::Str(s) => out.push_str(s),
                    _ => return unsupported("CONCAT of non-strings"),
                }
            }
            Ok(Value::Str(out))
        }
        ("ABS", [Value::Int(i)]) => i
            .checked_abs()
            .map(Value::Int)
            .ok_or_else(|| EvalError::Runtime("overflow".into())),
        ("ABS", [Value::Float(f)]) => Ok(Value::Float(f.abs())),
        ("ABS", [Value::Numeric(d)]) => Ok(Value::Numeric(d.abs())),
        ("SIGN", [Value::Int(i)]) => Ok(Value::Int(i.signum())),
        ("UPPER", [Value::Str(s)]) => Ok(Value::Str(s.to_uppercase())),
        ("LOWER", [Value::Str(s)]) => Ok(Value::Str(s.to_lowercase())),
        ("LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH", [Value::Str(s)]) => {
            Ok(Value::Int(s.chars().count() as i64))
        }
        ("TRIM", [Value::Str(s)]) => Ok(Value::Str(s.trim_matches(' ').to_string())),
        ("LTRIM", [Value::Str(s)]) => Ok(Value::Str(s.trim_start_matches(' ').to_string())),
        ("RTRIM", [Value::Str(s)]) => Ok(Value::Str(s.trim_end_matches(' ').to_string())),
        ("STARTS_WITH", [Value::Str(s), Value::Str(p)]) => {
            Ok(Value::Bool(s.starts_with(p.as_str())))
        }
        ("ENDS_WITH", [Value::Str(s), Value::Str(p)]) => Ok(Value::Bool(s.ends_with(p.as_str()))),
        ("MOD", [Value::Int(a), Value::Int(b)]) => {
            if *b == 0 {
                return runtime("division by zero");
            }
            a.checked_rem(*b)
                .map(Value::Int)
                .ok_or_else(|| EvalError::Runtime("overflow".into()))
        }
        ("DIV", [Value::Int(a), Value::Int(b)]) => {
            if *b == 0 {
                return runtime("division by zero");
            }
            a.checked_div(*b)
                .map(Value::Int)
                .ok_or_else(|| EvalError::Runtime("overflow".into()))
        }
        ("SAFE_DIVIDE", [a, b]) => match arith(a, BinaryOperator::Divide, b) {
            Err(EvalError::Runtime(_)) => Ok(Value::Null),
            other => other,
        },
        ("GREATEST" | "LEAST", _) if !args.is_empty() => {
            let mut best = &args[0];
            for v in &args[1..] {
                let o = compare(v, best)?;
                if (name == "GREATEST" && o.is_gt()) || (name == "LEAST" && o.is_lt()) {
                    best = v;
                }
            }
            Ok(best.clone())
        }
        ("ROUND", [Value::Float(f)]) => Ok(Value::Float(f.round())),
        ("ROUND", [Value::Int(i)]) => Ok(Value::Float(*i as f64)),
        ("FLOOR", [Value::Float(f)]) => Ok(Value::Float(f.floor())),
        ("CEIL" | "CEILING", [Value::Float(f)]) => Ok(Value::Float(f.ceil())),
        _ => unsupported(format!("the function {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Database {
        let mut db = Database::new();
        db.insert(
            "t",
            Table {
                columns: vec!["a".into(), "b".into()],
                rows: vec![
                    vec![Value::Int(1), Value::Int(10)],
                    vec![Value::Int(1), Value::Null],
                    vec![Value::Int(2), Value::Int(5)],
                ],
            },
        );
        db.insert(
            "u",
            Table {
                columns: vec!["a".into(), "c".into()],
                rows: vec![
                    vec![Value::Int(1), Value::Str("x".into())],
                    vec![Value::Null, Value::Str("y".into())],
                ],
            },
        );
        db
    }

    fn run(sql: &str) -> Relation {
        evaluate_sql(sql, &db()).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    #[test]
    fn filters_and_three_valued_logic() {
        assert_eq!(run("SELECT a FROM t WHERE b > 6").rows.len(), 1);
        assert_eq!(run("SELECT a FROM t WHERE NOT (b > 6)").rows.len(), 1);
        assert_eq!(run("SELECT a FROM t WHERE b IS NULL").rows.len(), 1);
    }

    #[test]
    fn aggregates() {
        let r = run("SELECT a, COUNT(*) AS n, COUNT(b) AS m, SUM(b) AS s FROM t GROUP BY a");
        assert_eq!(r.columns, vec!["a", "n", "m", "s"]);
        assert!(r.rows.contains(&vec![
            Value::Int(1),
            Value::Int(2),
            Value::Int(1),
            Value::Int(10)
        ]));
        let r = run("SELECT COUNT(*) AS n FROM t WHERE a > 100");
        assert_eq!(r.rows, vec![vec![Value::Int(0)]]);
        let r = run("SELECT SUM(b) AS s FROM t WHERE a > 100");
        assert_eq!(r.rows, vec![vec![Value::Null]]);
        assert!(matches!(
            evaluate_sql("SELECT a, b FROM t GROUP BY a", &db()),
            Err(EvalError::Unsupported(_))
        ));
    }

    #[test]
    fn joins() {
        assert_eq!(run("SELECT t.a FROM t JOIN u ON t.a = u.a").rows.len(), 2);
        assert_eq!(
            run("SELECT t.a FROM t LEFT JOIN u ON t.a = u.a").rows.len(),
            3
        );
        assert_eq!(
            run("SELECT u.c FROM t RIGHT JOIN u ON t.a = u.a")
                .rows
                .len(),
            3
        );
        assert_eq!(
            run("SELECT t.a FROM t FULL JOIN u ON t.a = u.a").rows.len(),
            4
        );
        assert_eq!(
            run("SELECT * FROM t JOIN u USING (a)").columns,
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn subqueries_and_null_traps() {
        // NOT IN over a set holding NULL is never TRUE
        assert_eq!(
            run("SELECT a FROM t WHERE a NOT IN (SELECT a FROM u)")
                .rows
                .len(),
            0
        );
        assert_eq!(
            run("SELECT a FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE u.a = t.a)")
                .rows
                .len(),
            1
        );
        assert_eq!(
            run("SELECT (SELECT MAX(b) FROM t) AS m").rows,
            vec![vec![Value::Int(10)]]
        );
    }

    #[test]
    fn set_operations() {
        assert_eq!(
            run("SELECT a FROM t UNION ALL SELECT a FROM u").rows.len(),
            5
        );
        assert_eq!(
            run("SELECT a FROM t UNION DISTINCT SELECT a FROM u")
                .rows
                .len(),
            3
        );
        assert_eq!(
            run("SELECT a FROM t INTERSECT DISTINCT SELECT a FROM u")
                .rows
                .len(),
            1
        );
        assert_eq!(
            run("SELECT a FROM t EXCEPT DISTINCT SELECT a FROM u")
                .rows
                .len(),
            1
        );
    }

    #[test]
    fn refuses_what_it_does_not_model() {
        for sql in [
            "SELECT a FROM t LIMIT 1",
            "SELECT RAND() AS r",
            "SELECT ROW_NUMBER() OVER () AS n FROM t",
        ] {
            assert!(
                matches!(evaluate_sql(sql, &db()), Err(EvalError::Unsupported(_))),
                "{sql}"
            );
        }
        assert!(matches!(
            evaluate_sql("SELECT 1 / 0 AS x", &db()),
            Err(EvalError::Runtime(_))
        ));
    }

    #[test]
    fn like_patterns() {
        let db = db();
        let ev = |budget| Evaluator {
            db: &db,
            ctes: RefCell::new(Vec::new()),
            budget: Cell::new(budget),
        };
        let e = ev(400_000);
        assert_eq!(e.like("abc", "a%"), Ok(true));
        assert_eq!(e.like("abc", "_b_"), Ok(true));
        assert_eq!(e.like("abc", "b%"), Ok(false));
        assert_eq!(e.like("a%c", "a\\%c"), Ok(true));
        assert_eq!(e.like("a_c", "a\\_c"), Ok(true));
        assert_eq!(e.like("axc", "a\\_c"), Ok(false));
        assert_eq!(e.like("a\\c", "a\\\\c"), Ok(true));
        assert_eq!(e.like("", "%%%"), Ok(true));
        assert_eq!(e.like("abcbc", "%bc"), Ok(true));

        // Trailing unescaped backslash is a runtime error.
        assert!(matches!(e.like("abc", "abc\\"), Err(EvalError::Runtime(_))));
        assert!(matches!(
            e.like("abc", "abc\\\\\\"),
            Err(EvalError::Runtime(_))
        ));

        // Pathological multi-% mismatch finishes quickly without exponential blowup.
        let s = format!("{}b", "a".repeat(80));
        let p = format!("{}c", "a%".repeat(25));
        assert_eq!(e.like(&s, &p), Ok(false));

        // Exhausted step budget aborts LIKE.
        let tiny = ev(10);
        assert!(matches!(tiny.like(&s, &p), Err(EvalError::Unsupported(_))));
        let zero = ev(0);
        assert!(matches!(
            zero.like("abc", "a%"),
            Err(EvalError::Unsupported(_))
        ));
    }

    #[test]
    fn bags() {
        let a = Relation {
            columns: vec!["x".into()],
            rows: vec![vec![Value::Int(1)], vec![Value::Int(1)]],
        };
        let b = Relation {
            columns: vec!["x".into()],
            rows: vec![vec![Value::Int(1)]],
        };
        assert!(!same_bag(&a, &b));
        let (only_a, only_b) = bag_difference(&a, &b);
        assert_eq!(only_a.len(), 1);
        assert!(only_b.is_empty());
    }
}
