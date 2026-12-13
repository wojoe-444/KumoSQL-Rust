//! A small, independent bag model of the operators the sampled identities use.
//!
//! Written for this experiment. It shares no code with KumoSQL. Values are nullable
//! `INT64`. Predicates are three-valued. A query returns a bag of rows, a runtime error, or
//! [`Eval::Unmodelled`] when the model does not decide BigQuery's answer for that input.
//!
//! The error model is deliberately simple. An expression that fails anywhere it is
//! evaluated fails the whole query, and every operator evaluates its expressions on every
//! input row or pair. BigQuery does not promise an evaluation order, so this is one
//! admissible reading, not BigQuery's plan. See the README.

use std::collections::BTreeSet;

/// A nullable `INT64`. `None` is NULL.
pub type V = Option<i64>;
/// A three-valued truth value. `None` is UNKNOWN.
pub type T = Option<bool>;
pub type Row = Vec<V>;
pub type Bag = Vec<Row>;

/// A runtime error, such as `INT64` overflow or division by zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure(pub &'static str);

pub type R<X> = Result<X, Failure>;

/// What one query returns on one database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Eval {
    /// The rows, sorted, so that equal bags compare equal.
    Rows(Bag),
    /// Every bag the query may return when BigQuery leaves a choice open, such as which
    /// rows `LIMIT` keeps without `ORDER BY`. Each bag is sorted.
    Outcomes(BTreeSet<Bag>),
    /// A runtime error.
    Error(&'static str),
    /// The model does not decide this input. Such databases are skipped and counted.
    Unmodelled(&'static str),
}

impl Eval {
    pub fn rows(mut rows: Bag) -> Eval {
        rows.sort();
        Eval::Rows(rows)
    }

    pub fn of(result: R<Bag>) -> Eval {
        match result {
            Ok(rows) => Eval::rows(rows),
            Err(Failure(why)) => Eval::Error(why),
        }
    }
}

// ---------------------------------------------------------------- expressions

/// `a = b`: UNKNOWN when either side is NULL.
pub fn eq(a: V, b: V) -> T {
    Some(a? == b?)
}

/// `a > b`: UNKNOWN when either side is NULL.
pub fn gt(a: V, b: V) -> T {
    Some(a? > b?)
}

pub fn and(a: T, b: T) -> T {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// `a / b` as an integer-valued test operand. Division by zero fails, as in BigQuery.
/// Only used where the quotient is exact in the chosen domains.
pub fn div(a: V, b: V) -> R<V> {
    match (a, b) {
        (Some(_), Some(0)) => Err(Failure("division by zero")),
        (Some(a), Some(b)) => Ok(Some(a / b)),
        _ => Ok(None),
    }
}

/// WHERE, HAVING and ON keep a row only when the predicate is TRUE.
pub fn holds(t: T) -> bool {
    t == Some(true)
}

// ---------------------------------------------------------------- aggregates

/// `SUM` over `INT64`: NULLs ignored, NULL over no non-NULL input. The exact sum must fit
/// `INT64`, otherwise the query fails. (Whether BigQuery fails on an intermediate overflow
/// whose final sum fits is not documented. This model never does.)
pub fn sum(values: impl IntoIterator<Item = V>) -> R<V> {
    let mut total: Option<i128> = None;
    for v in values.into_iter().flatten() {
        total = Some(total.unwrap_or(0) + i128::from(v));
    }
    match total {
        None => Ok(None),
        Some(t) => i64::try_from(t)
            .map(Some)
            .map_err(|_| Failure("INT64 overflow in SUM")),
    }
}

pub fn count_star(rows: &[Row]) -> V {
    Some(rows.len() as i64)
}

pub fn count(values: impl IntoIterator<Item = V>) -> V {
    Some(values.into_iter().flatten().count() as i64)
}

pub fn count_distinct(values: impl IntoIterator<Item = V>) -> V {
    Some(values.into_iter().flatten().collect::<BTreeSet<_>>().len() as i64)
}

pub fn min(values: impl IntoIterator<Item = V>) -> V {
    values.into_iter().flatten().min()
}

pub fn max(values: impl IntoIterator<Item = V>) -> V {
    values.into_iter().flatten().max()
}

// ---------------------------------------------------------------- relational operators

/// Rows of `rows` grouped by `key`, in first-occurrence order. Grouping equality is plain
/// equality: all NULL keys form one group.
pub fn groups<K: PartialEq + Clone>(rows: &[Row], key: impl Fn(&Row) -> K) -> Vec<(K, Bag)> {
    let mut out: Vec<(K, Bag)> = Vec::new();
    for row in rows {
        let k = key(row);
        match out.iter_mut().find(|(g, _)| *g == k) {
            Some((_, members)) => members.push(row.clone()),
            None => out.push((k, vec![row.clone()])),
        }
    }
    out
}

/// `GROUP BY key` with output row `key ++ agg(group)`.
pub fn group_by(rows: &[Row], key: impl Fn(&Row) -> Row, agg: impl Fn(&[Row]) -> R<Row>) -> R<Bag> {
    groups(rows, key)
        .into_iter()
        .map(|(mut k, members)| {
            k.extend(agg(&members)?);
            Ok(k)
        })
        .collect()
}

/// A joined row: the left row and the matching right row, or `None` for NULL padding.
pub type Joined = (Row, Option<Row>);

fn matches(left: &Row, right: &[Row], on: &impl Fn(&Row, &Row) -> R<T>) -> R<Vec<Row>> {
    let mut hits = Vec::new();
    for r in right {
        if holds(on(left, r)?) {
            hits.push(r.clone());
        }
    }
    Ok(hits)
}

/// `left INNER JOIN right ON on`. `on` is evaluated on every pair.
pub fn inner_join(left: &[Row], right: &[Row], on: impl Fn(&Row, &Row) -> R<T>) -> R<Vec<Joined>> {
    let mut out = Vec::new();
    for l in left {
        for r in matches(l, right, &on)? {
            out.push((l.clone(), Some(r)));
        }
    }
    Ok(out)
}

/// `left LEFT JOIN right ON on`. `on` is evaluated on every pair.
pub fn left_join(left: &[Row], right: &[Row], on: impl Fn(&Row, &Row) -> R<T>) -> R<Vec<Joined>> {
    let mut out = Vec::new();
    for l in left {
        let hits = matches(l, right, &on)?;
        if hits.is_empty() {
            out.push((l.clone(), None));
        }
        for r in hits {
            out.push((l.clone(), Some(r)));
        }
    }
    Ok(out)
}

/// The value of right column `i` in a joined row: NULL on a padded row.
pub fn right_col(j: &Joined, i: usize) -> V {
    j.1.as_ref().and_then(|r| r[i])
}

/// A joined row flattened to `left ++ right`, with `width` NULLs for padding.
pub fn flatten(j: &Joined, width: usize) -> Row {
    let mut row = j.0.clone();
    match &j.1 {
        Some(r) => row.extend(r.iter().copied()),
        None => row.extend(std::iter::repeat_n(None, width)),
    }
    row
}

/// Every sorted sub-bag of `rows` with exactly `size` rows.
pub fn sub_bags(rows: &[Row], size: usize) -> BTreeSet<Bag> {
    let mut sorted = rows.to_vec();
    sorted.sort();
    let mut out = BTreeSet::new();
    let n = sorted.len();
    if size > n {
        return out;
    }
    for mask in 0u32..(1 << n) {
        if mask.count_ones() as usize == size {
            let pick = (0..n)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| sorted[i].clone())
                .collect();
            out.insert(pick);
        }
    }
    out
}

/// What `rows LIMIT limit OFFSET offset` may return without `ORDER BY`: any sub-bag of the
/// size the clause keeps, since any row order is admissible.
pub fn limit_offset(rows: &[Row], limit: usize, offset: usize) -> BTreeSet<Bag> {
    sub_bags(rows, rows.len().saturating_sub(offset).min(limit))
}

/// WHERE over rows with a fallible predicate.
pub fn filter<X: Clone>(rows: &[X], p: impl Fn(&X) -> R<T>) -> R<Vec<X>> {
    let mut out = Vec::new();
    for row in rows {
        if holds(p(row)?) {
            out.push(row.clone());
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- bounded databases

/// The values each column of one table may take.
#[derive(Clone, Debug)]
pub struct TableDomain {
    pub name: &'static str,
    pub columns: Vec<(&'static str, Vec<V>)>,
    pub max_rows: usize,
}

/// Every bag of at most `max_rows` rows over the domain, smallest first. Bags are
/// generated as non-decreasing sequences of tuple indices, so each bag appears once.
pub fn bags(domain: &TableDomain) -> Vec<Bag> {
    let mut tuples: Vec<Row> = vec![vec![]];
    for (_, values) in &domain.columns {
        tuples = tuples
            .iter()
            .flat_map(|t| {
                values.iter().map(move |v| {
                    let mut t = t.clone();
                    t.push(*v);
                    t
                })
            })
            .collect();
    }
    let mut out: Vec<Vec<usize>> = vec![vec![]];
    let mut frontier: Vec<Vec<usize>> = vec![vec![]];
    for _ in 0..domain.max_rows {
        let mut next = Vec::new();
        for seq in &frontier {
            let start = seq.last().copied().unwrap_or(0);
            for i in start..tuples.len() {
                let mut s = seq.clone();
                s.push(i);
                next.push(s);
            }
        }
        out.extend(next.iter().cloned());
        frontier = next;
    }
    out.into_iter()
        .map(|seq| seq.into_iter().map(|i| tuples[i].clone()).collect())
        .collect()
}

/// Every database over the table domains, ordered by total row count (stable within a
/// count), so the first difference found is a smallest one.
pub fn databases(tables: &[TableDomain]) -> Vec<Vec<Bag>> {
    let mut dbs: Vec<Vec<Bag>> = vec![vec![]];
    for table in tables {
        let choices = bags(table);
        dbs = dbs
            .iter()
            .flat_map(|db| {
                choices.iter().map(move |b| {
                    let mut db = db.clone();
                    db.push(b.clone());
                    db
                })
            })
            .collect();
    }
    dbs.sort_by_key(|db| db.iter().map(Vec::len).sum::<usize>());
    dbs
}
