//! Proof-gated query rewriting: simpler SQL that is proven to return the same rows.
//!
//! [`optimize`] applies relational rewrite rules to one BigQuery query and returns the rewritten
//! SQL only when `kumosql-prover` proves it equivalent to the input (bag semantics, the same
//! columns in the same order, using the catalog's declared keys and NOT NULL columns). Anything
//! the prover cannot establish comes back as "no rewrite": an unproven rewrite is never returned
//! as safe.
//!
//! The rules are general relational identities; rules only propose, the prover decides:
//!
//! * `unused_cte`: drop a CTE nothing reads.
//! * `passthrough`: a CTE or derived table that is only `SELECT * FROM x` is replaced by `x`; a
//!   query that is only `SELECT * FROM (q)` becomes `q`.
//! * `one_row_join`: a cross join with a relation that always has exactly one row (an aggregate
//!   without `GROUP BY`), none of whose columns are used except in conditions that are always
//!   true for it, is removed.
//! * `predicates`: always-true conditions (`x IS NULL OR x IS NOT NULL`, `1 = 1`), repeated
//!   conjuncts and repeated `IN` list items are removed.
//! * `merge_filter`: an inner-joined `(SELECT * FROM t WHERE p) AS a` becomes `t AS a` with `p`
//!   moved to the outer `WHERE`.
//! * `merge_projection`: `SELECT f(x.c) FROM (SELECT e AS c FROM ... WHERE p) AS x` becomes
//!   `SELECT f(e) FROM ... WHERE p`.
//! * `inner_order`: `ORDER BY` without `LIMIT` in a derived table or CTE is dropped.
//! * `shared_sums`: `SUM(x + 1), SUM(x + 2)` share one `SUM(x)` and one `COUNT(x)`.
//! * `constant_group_keys`: a `GROUP BY` ordinal naming a constant select item is dropped.
//! * `inline_cte`: a CTE read once is written in place.
//!
//! A candidate is proven whole; failing that, its steps are proven one after another and the
//! longest proven prefix is kept (equivalence is transitive). Then single deletions (`DISTINCT`,
//! `GROUP BY` keys, joins, predicates) are tried and kept only when proven. Every budget is a
//! count, never a clock, so results are deterministic.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use kumosql_prover::admission::AdmissionPolicy;
use kumosql_prover::{prove_equivalent, ProveOptions, ProverSchema, TableSchema};
use kumosql_sql::ast::*;
use serde::Serialize;

use crate::ast_util::{
    and_all, body_selects_mut, collect_refs, column_parts, conjuncts, expr_is_volatile,
    for_each_query_mut, has_aggregate, has_window, one_part, query_is_volatile, walk_refs_mut,
};
use crate::cleanup::factor_name;
use crate::sqlx::Input;

/// Columns, types, NOT NULL columns and keys of the tables a query may read (lower-case names).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Catalog {
    pub columns: BTreeMap<String, Vec<String>>,
    pub types: BTreeMap<String, BTreeMap<String, String>>,
    pub not_null: BTreeMap<String, BTreeSet<String>>,
    pub keys: BTreeMap<String, Vec<Vec<String>>>,
}

impl Catalog {
    /// A catalog of column lists only.
    pub fn with_columns<I, S, C>(tables: I) -> Self
    where
        I: IntoIterator<Item = (S, Vec<C>)>,
        S: AsRef<str>,
        C: AsRef<str>,
    {
        let mut catalog = Catalog::default();
        for (name, cols) in tables {
            catalog.columns.insert(
                name.as_ref().to_lowercase(),
                cols.iter().map(|c| c.as_ref().to_lowercase()).collect(),
            );
        }
        catalog
    }

    /// Read a SQL-RewriteBench `schema_profile` (already parsed): `tables[]` with `name`,
    /// `primary_key` and `columns[]` (`column_name`, `data_type`, `is_nullable`,
    /// `ordinal_position`).
    pub fn from_schema_profile(profile: &serde_json::Value) -> Self {
        let mut catalog = Catalog::default();
        let tables = profile
            .get("tables")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        for table in tables {
            let Some(name) = table.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            let name = name.to_lowercase();
            let mut cols: Vec<serde_json::Value> = table
                .get("columns")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            cols.sort_by_key(|c| {
                c.get("ordinal_position")
                    .and_then(|p| p.as_i64())
                    .unwrap_or(0)
            });
            let column_name = |c: &serde_json::Value| {
                c.get("column_name")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
                    .to_lowercase()
            };
            catalog
                .columns
                .insert(name.clone(), cols.iter().map(column_name).collect());
            catalog.types.insert(
                name.clone(),
                cols.iter()
                    .map(|c| {
                        (
                            column_name(c),
                            c.get("data_type")
                                .and_then(|t| t.as_str())
                                .unwrap_or("")
                                .to_string(),
                        )
                    })
                    .collect(),
            );
            catalog.not_null.insert(
                name.clone(),
                cols.iter()
                    .filter(|c| {
                        c.get("is_nullable")
                            .and_then(|v| v.as_str())
                            .is_some_and(|v| v.eq_ignore_ascii_case("NO"))
                    })
                    .map(column_name)
                    .collect(),
            );
            let key: Vec<String> = table
                .get("primary_key")
                .and_then(|k| k.as_array())
                .map(|k| {
                    k.iter()
                        .filter_map(|c| c.as_str())
                        .map(str::to_lowercase)
                        .collect()
                })
                .unwrap_or_default();
            catalog.keys.insert(
                name,
                if key.is_empty() {
                    Vec::new()
                } else {
                    vec![key]
                },
            );
        }
        catalog
    }

    /// The catalog as declared facts for the prover.
    pub fn prover_schema(&self) -> ProverSchema {
        let mut schema = ProverSchema::new();
        for (name, cols) in &self.columns {
            let mut table = TableSchema::new(cols);
            if let Some(types) = self.types.get(name) {
                let known: Vec<(String, String)> = types
                    .iter()
                    .filter_map(|(c, t)| bigquery_type(t).map(|t| (c.clone(), t)))
                    .collect();
                table = table.with_types(known);
            }
            if let Some(nn) = self.not_null.get(name) {
                table = table.with_not_null(nn);
            }
            for key in self.keys.get(name).into_iter().flatten() {
                table = table.with_unique_key(key);
            }
            schema.add_table(name, table);
        }
        schema
    }

    /// The columns of a table reference, looked up by its dotted name, then its last part.
    pub fn columns_of(&self, name: &ObjectName) -> Option<&Vec<String>> {
        self.columns
            .get(&name.dotted().to_lowercase())
            .or_else(|| self.columns.get(&name.base_name().to_lowercase()))
    }
}

/// A BigQuery type for a declared (possibly PostgreSQL) type name.
fn bigquery_type(name: &str) -> Option<String> {
    let lower = name.trim().to_lowercase();
    let t = match lower.as_str() {
        "int" | "int64" | "integer" | "bigint" | "smallint" | "tinyint" | "byteint" => "INT64",
        "float64" | "float" | "double" | "double precision" | "real" => "FLOAT64",
        "numeric" | "decimal" => "NUMERIC",
        "bool" | "boolean" => "BOOL",
        "string" | "text" | "varchar" | "character varying" | "character" | "char" => "STRING",
        "date" => "DATE",
        _ => return None,
    };
    Some(t.to_string())
}

/// The result of [`optimize`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    /// The proven rewrite, or `None`.
    pub sql: Option<String>,
    pub reason: String,
    pub steps: Vec<String>,
    /// What the proofs of `steps` rest on: declared facts and modeling assumptions the policy
    /// admitted. Empty when the proofs are unconditional, and when there is no rewrite.
    pub assumptions: Vec<String>,
}

/// A rewritten statement and how it was reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub sql: String,
    pub steps: Vec<String>,
    /// The statement after each step; the last is `sql`.
    pub snapshots: Vec<String>,
}

/// An estimate of a query's cost (`None` when the engine rejects the query).
pub type CostFn = Arc<dyn Fn(&str) -> Option<f64> + Send + Sync>;

/// How hard [`optimize`] tries.
#[derive(Clone)]
pub struct OptimizeOptions {
    /// Try proven single deletions after the rules.
    pub deletions: bool,
    /// Most rule applications per candidate.
    pub max_steps: usize,
    /// Most deletion proofs attempted.
    pub max_deletion_proofs: usize,
    /// When set, a rewrite is kept only if its estimate is at most 2% above the input's.
    pub cost: Option<CostFn>,
    /// What a rewrite may rely on beyond an unconditional proof. The default admits neither the
    /// catalog's keys and NOT NULL columns nor the successful-results scope: set
    /// `authorized_facts` to let declared facts the caller vouches for justify a rewrite.
    pub admission: AdmissionPolicy,
}

impl Default for OptimizeOptions {
    fn default() -> Self {
        OptimizeOptions {
            deletions: true,
            max_steps: 200,
            max_deletion_proofs: 64,
            cost: None,
            admission: AdmissionPolicy::default(),
        }
    }
}

impl std::fmt::Debug for OptimizeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OptimizeOptions")
            .field("deletions", &self.deletions)
            .field("max_steps", &self.max_steps)
            .field("max_deletion_proofs", &self.max_deletion_proofs)
            .field("cost", &self.cost.is_some())
            .field("admission", &self.admission)
            .finish()
    }
}

/// A rewrite rule of the optimizer.
pub type OptimizerRule = fn(&mut Query, &Catalog) -> bool;

// ------------------------------------------------------------------ helpers

/// Lower-case CTE name -> how many `WITH` clauses of the tree define it.
pub(crate) fn cte_name_counts(query: &Query) -> BTreeMap<String, usize> {
    struct Counts(BTreeMap<String, usize>);
    impl Visitor for Counts {
        fn visit_query(&mut self, q: &Query) {
            if let Some(w) = &q.with {
                for c in &w.ctes {
                    *self.0.entry(c.name.value.to_lowercase()).or_default() += 1;
                }
            }
        }
    }
    let mut counts = Counts(BTreeMap::new());
    walk_query(query, &mut counts);
    counts.0
}

/// Lower-case CTE name -> body, for names defined once in the tree.
fn cte_bodies(query: &Query) -> BTreeMap<String, Query> {
    let counts = cte_name_counts(query);
    struct Bodies<'a>(&'a BTreeMap<String, usize>, BTreeMap<String, Query>);
    impl Visitor for Bodies<'_> {
        fn visit_query(&mut self, q: &Query) {
            if let Some(w) = &q.with {
                if w.recursive {
                    return;
                }
                for c in &w.ctes {
                    let name = c.name.value.to_lowercase();
                    if self.0.get(&name) == Some(&1) {
                        self.1.insert(name, (*c.query).clone());
                    }
                }
            }
        }
    }
    let mut bodies = Bodies(&counts, BTreeMap::new());
    walk_query(query, &mut bodies);
    bodies.1
}

fn no_clauses(select: &Select) -> bool {
    !select.distinct
        && select.select_as.is_none()
        && select.where_clause.is_none()
        && select.group_by.is_none()
        && select.having.is_none()
        && select.qualify.is_none()
        && select.window.is_empty()
}

fn single_source(select: &Select) -> Option<&TableFactor> {
    match select.from.as_slice() {
        [t] if t.joins.is_empty() => Some(&t.relation),
        _ => None,
    }
}

/// `SELECT *` (or `SELECT name.*`) with no `EXCEPT`/`REPLACE`.
fn star_only(select: &Select, source: Option<&str>) -> bool {
    match select.projection.as_slice() {
        [SelectItem::Wildcard(o)] => o.except.is_empty() && o.replace.is_empty(),
        [SelectItem::QualifiedWildcard {
            qualifier: Expr::Identifier(q),
            options,
        }] => {
            options.except.is_empty()
                && options.replace.is_empty()
                && source.is_some_and(|s| q.value.eq_ignore_ascii_case(s))
        }
        _ => false,
    }
}

fn plain_relation(factor: &TableFactor) -> bool {
    match factor {
        TableFactor::Table {
            system_time,
            sample,
            ..
        } => system_time.is_none() && sample.is_none(),
        TableFactor::Derived { sample, .. } => sample.is_none(),
        _ => false,
    }
}

/// `x` when `query` is exactly `SELECT * FROM x` (nothing else).
fn passthrough_source(query: &Query) -> Option<TableFactor> {
    let select = query.only_select()?;
    if !no_clauses(select) {
        return None;
    }
    let source = single_source(select)?;
    if !plain_relation(source) {
        return None;
    }
    if !star_only(select, factor_name(source).as_deref()) {
        return None;
    }
    Some(source.clone())
}

fn with_alias(mut factor: TableFactor, alias: Ident) -> TableFactor {
    factor.set_alias(Some(alias));
    factor
}

/// Every column reference of a select's own scope and of the queries nested in it.
fn columns_anywhere(select: &Select) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut probe = Query::from_select(select.clone());
    kumosql_sql::walk_query_exprs_mut(&mut probe, &mut |e| {
        if let Some(p) = column_parts(e) {
            out.push(p);
        }
    });
    out
}

fn printed(expr: &Expr) -> String {
    kumosql_sql::expr_to_sql(expr)
}

// ------------------------------------------------------------------ rules

pub(crate) fn rule_unused_cte(root: &mut Query, _catalog: &Catalog) -> bool {
    let counts = cte_name_counts(root);
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        let Some(with) = &q.with else { return };
        if with.recursive {
            return;
        }
        let refs = collect_refs(q);
        let mut unused = Vec::new();
        for (index, cte) in with.ctes.iter().enumerate() {
            let name = cte.name.value.to_lowercase();
            if counts.get(&name) != Some(&1) || query_is_volatile(&cte.query) {
                continue;
            }
            let used = refs.iter().any(|(n, _, ctx)| {
                ctx.root_cte != Some(index) && one_part(n).is_some_and(|p| p.to_lowercase() == name)
            });
            if !used && !crate::ast_util::named_as_value(q, &cte.name.value, Some(index)) {
                unused.push(index);
            }
        }
        if unused.is_empty() {
            return;
        }
        if let Some(with) = &mut q.with {
            for index in unused.into_iter().rev() {
                with.ctes.remove(index);
            }
            if with.ctes.is_empty() {
                q.with = None;
            }
        }
        changed = true;
    });
    changed
}

fn rule_passthrough(root: &mut Query, catalog: &Catalog) -> bool {
    rule_passthrough_cte(root, catalog) || rule_passthrough_derived(root, catalog)
}

fn rule_passthrough_cte(root: &mut Query, _catalog: &Catalog) -> bool {
    let counts = cte_name_counts(root);
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        let Some(with) = &q.with else { return };
        if with.recursive {
            return;
        }
        let refs = collect_refs(q);
        for (index, cte) in with.ctes.iter().enumerate() {
            let name = cte.name.value.to_lowercase();
            if counts.get(&name) != Some(&1) {
                continue;
            }
            let Some(source) = passthrough_source(&cte.query) else {
                continue;
            };
            if let TableFactor::Table { name: t, .. } = &source {
                if counts
                    .get(&t.base_name().to_lowercase())
                    .is_some_and(|c| *c > 1)
                {
                    continue;
                }
            }
            let mine: Vec<_> = refs
                .iter()
                .filter(|(n, _, ctx)| {
                    ctx.root_cte != Some(index)
                        && one_part(n).is_some_and(|p| p.to_lowercase() == name)
                })
                .collect();
            if mine.iter().any(|(_, _, ctx)| !ctx.plain || ctx.table_arg) {
                continue;
            }
            let ident = cte.name.clone();
            let mut bare = source.clone();
            bare.set_alias(None);
            walk_refs_mut(q, &mut |factor, ctx| {
                if ctx.root_cte == Some(index) {
                    return;
                }
                if let TableFactor::Table { name: n, alias, .. } = factor {
                    if one_part(n).is_some_and(|p| p.to_lowercase() == name) {
                        let alias = alias.clone().unwrap_or_else(|| ident.clone());
                        *factor = with_alias(bare.clone(), alias);
                    }
                }
            });
            if let Some(with) = &mut q.with {
                with.ctes.remove(index);
                if with.ctes.is_empty() {
                    q.with = None;
                }
            }
            changed = true;
            return;
        }
    });
    changed
}

fn rule_passthrough_derived(root: &mut Query, _catalog: &Catalog) -> bool {
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        for select in body_selects_mut(&mut q.body) {
            for twj in &mut select.from {
                let mut factors: Vec<&mut TableFactor> = vec![&mut twj.relation];
                factors.extend(twj.joins.iter_mut().map(|j| &mut j.relation));
                for factor in factors {
                    let TableFactor::Derived {
                        subquery,
                        alias,
                        sample: None,
                    } = factor
                    else {
                        continue;
                    };
                    let Some(source) = passthrough_source(subquery) else {
                        continue;
                    };
                    let Some(alias) = alias
                        .clone()
                        .or_else(|| source.alias().cloned())
                        .or_else(|| factor_name(&source).map(Ident::new))
                    else {
                        continue;
                    };
                    let mut bare = source;
                    bare.set_alias(None);
                    *factor = with_alias(bare, alias);
                    changed = true;
                    return;
                }
            }
        }
    });
    changed
}

fn merge_with(outer: Option<With>, inner: Option<With>) -> Result<Option<With>, ()> {
    match (outer, inner) {
        (None, w) | (w, None) => Ok(w),
        (Some(o), Some(i)) => {
            if o.recursive || i.recursive {
                return Err(());
            }
            let names: BTreeSet<String> =
                o.ctes.iter().map(|c| c.name.value.to_lowercase()).collect();
            if i.ctes
                .iter()
                .any(|c| names.contains(&c.name.value.to_lowercase()))
            {
                return Err(());
            }
            let mut ctes = o.ctes;
            ctes.extend(i.ctes);
            Ok(Some(With {
                recursive: false,
                ctes,
            }))
        }
    }
}

/// The root `SELECT * FROM x` becomes `x`'s query, or `None`.
pub(crate) fn rule_unwrap_root(root: &Query) -> Option<Query> {
    let mut bare = root.clone();
    let outer_with = bare.with.take();
    let source = passthrough_source(&bare)?;
    match source {
        TableFactor::Derived { subquery, .. } => {
            let mut body = *subquery;
            let inner = body.with.take();
            body.with = merge_with(outer_with, inner).ok()?;
            Some(body)
        }
        TableFactor::Table { name, alias, .. } => {
            let outer = outer_with?;
            if outer.recursive || alias.is_some() {
                return None;
            }
            let target = one_part(&name)?;
            let counts = cte_name_counts(root);
            if counts.get(&target.to_lowercase()) != Some(&1) {
                return None;
            }
            let index = outer
                .ctes
                .iter()
                .position(|c| c.name.value.eq_ignore_ascii_case(&target))?;
            let refs = collect_refs(root);
            let uses = refs
                .iter()
                .filter(|(n, _, ctx)| {
                    ctx.root_cte != Some(index)
                        && one_part(n).is_some_and(|p| p.eq_ignore_ascii_case(&target))
                })
                .count();
            if uses != 1 {
                return None;
            }
            let mut ctes = outer.ctes;
            let cte = ctes.remove(index);
            let mut body = *cte.query;
            let rest = if ctes.is_empty() {
                None
            } else {
                Some(With {
                    recursive: false,
                    ctes,
                })
            };
            let inner = body.with.take();
            body.with = merge_with(rest, inner).ok()?;
            Some(body)
        }
        _ => None,
    }
}

/// Column name -> whether it is a `COUNT`, when `factor` always has exactly one row.
fn one_row_relation(
    factor: &TableFactor,
    ctes: &BTreeMap<String, Query>,
) -> Option<BTreeMap<String, bool>> {
    let body = match factor {
        TableFactor::Derived {
            subquery,
            sample: None,
            ..
        } => (**subquery).clone(),
        TableFactor::Table {
            name,
            system_time: None,
            sample: None,
            ..
        } => ctes.get(&one_part(name)?.to_lowercase())?.clone(),
        _ => return None,
    };
    let select = body.only_select()?;
    if select.distinct
        || select.select_as.is_some()
        || select.group_by.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || !select.window.is_empty()
        || select.from.is_empty()
        || query_is_volatile(&body)
    {
        return None;
    }
    let mut columns = BTreeMap::new();
    for item in &select.projection {
        let SelectItem::Expr { expr, alias } = item else {
            return None;
        };
        let Expr::Function(f) = expr.unnested() else {
            return None;
        };
        if f.over.is_some() || !kumosql_prover::volatile::is_aggregate_call(f) {
            return None;
        }
        let name = alias
            .as_ref()
            .map(|a| a.value.to_lowercase())
            .unwrap_or_default();
        columns.insert(name, f.upper_name() == "COUNT");
    }
    Some(columns)
}

fn number(expr: &Expr) -> Option<f64> {
    match expr {
        Expr::Literal(Literal::Int(t)) | Expr::Literal(Literal::Float(t)) => t.parse().ok(),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => number(expr).map(|v| -v),
        Expr::Nested(e) => number(e),
        _ => None,
    }
}

/// `alias.c >= 0` (or `> -k`, `IS NOT NULL`) for a `COUNT` column `c`.
fn always_true_for(conjunct: &Expr, alias: &str, columns: &BTreeMap<String, bool>) -> bool {
    let count_col = |e: &Expr| match e.unnested() {
        Expr::CompoundIdentifier(p) if p.len() == 2 => {
            p[0].value.eq_ignore_ascii_case(alias)
                && columns.get(&p[1].value.to_lowercase()) == Some(&true)
        }
        _ => false,
    };
    match conjunct.unnested() {
        Expr::IsNull {
            expr,
            negated: true,
        } => count_col(expr),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => matches!(expr.unnested(), Expr::IsNull { expr, negated: false } if count_col(expr)),
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::GtEq if count_col(left) => number(right).is_some_and(|v| v <= 0.0),
            BinaryOperator::Gt if count_col(left) => number(right).is_some_and(|v| v < 0.0),
            BinaryOperator::LtEq if count_col(right) => number(left).is_some_and(|v| v <= 0.0),
            BinaryOperator::Lt if count_col(right) => number(left).is_some_and(|v| v < 0.0),
            _ => false,
        },
        _ => false,
    }
}

/// Positions of FROM items: (entry, join) with `None` for the entry's relation.
type ItemPos = (usize, Option<usize>);

fn from_items(select: &Select) -> Vec<(ItemPos, &TableFactor)> {
    let mut out = Vec::new();
    for (i, t) in select.from.iter().enumerate() {
        out.push(((i, None), &t.relation));
        for (j, join) in t.joins.iter().enumerate() {
            out.push(((i, Some(j)), &join.relation));
        }
    }
    out
}

fn cross_only(select: &Select) -> bool {
    select.from.iter().all(|t| {
        t.joins.iter().all(|j| {
            !j.natural
                && matches!(j.kind, JoinKind::Cross | JoinKind::Inner)
                && j.constraint == JoinConstraint::None
        })
    })
}

/// Remove a FROM item, promoting the first join of its entry when it is the entry's relation.
fn remove_item(select: &mut Select, pos: ItemPos) -> bool {
    let (i, j) = pos;
    match j {
        Some(j) => {
            select.from[i].joins.remove(j);
            true
        }
        None if !select.from[i].joins.is_empty() => {
            let first = select.from[i].joins.remove(0);
            select.from[i].relation = first.relation;
            true
        }
        None if select.from.len() > 1 => {
            select.from.remove(i);
            true
        }
        None => false,
    }
}

fn rule_one_row_join(root: &mut Query, _catalog: &Catalog) -> bool {
    let ctes = cte_bodies(root);
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed || !q.pipes.is_empty() {
            return;
        }
        let order: Vec<Expr> = q.order_by.iter().map(|o| o.expr.clone()).collect();
        let SetExpr::Select(select) = &mut q.body else {
            return;
        };
        let items = from_items(select);
        if items.len() < 2 || !cross_only(select) || select.projection.iter().any(|i| i.is_star()) {
            return;
        }
        let names: Vec<Option<String>> = items
            .iter()
            .map(|(_, f)| factor_name(f).map(|n| n.to_lowercase()))
            .collect();
        for (k, (pos, factor)) in items.iter().enumerate() {
            let Some(alias) = &names[k] else { continue };
            if names.iter().filter(|n| n.as_ref() == Some(alias)).count() != 1 {
                continue;
            }
            let Some(columns) = one_row_relation(factor, &ctes) else {
                continue;
            };
            let conjuncts_now = select
                .where_clause
                .as_ref()
                .map(conjuncts)
                .unwrap_or_default();
            let kept: Vec<Expr> = conjuncts_now
                .iter()
                .filter(|c| !always_true_for(c, alias, &columns))
                .cloned()
                .collect();
            let mut probe = (**select).clone();
            probe.where_clause = and_all(kept.clone());
            if !remove_item(&mut probe, *pos) {
                continue;
            }
            let mut cols = columns_anywhere(&probe);
            for e in &order {
                let mut copy = e.clone();
                kumosql_sql::walk_expr_mut(&mut copy, true, &mut |x| {
                    if let Some(p) = column_parts(x) {
                        cols.push(p);
                    }
                });
            }
            let used = cols.iter().any(|p| match p.as_slice() {
                [only] => columns.contains_key(&only.to_lowercase()),
                [first, ..] => first.eq_ignore_ascii_case(alias),
                [] => false,
            });
            if used {
                continue;
            }
            let pos = *pos;
            remove_item(select, pos);
            select.where_clause = and_all(kept);
            changed = true;
            return;
        }
    });
    changed
}

fn is_tautology(expr: &Expr) -> bool {
    match expr.unnested() {
        Expr::Literal(Literal::Bool(true)) => true,
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => match (left.unnested(), right.unnested()) {
            (Expr::Literal(a), Expr::Literal(b)) => {
                matches!(
                    (a, b),
                    (Literal::Int(_), Literal::Int(_))
                        | (Literal::Float(_), Literal::Float(_))
                        | (Literal::String(_), Literal::String(_))
                ) && a == b
            }
            _ => false,
        },
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => {
            let null_test = |e: &Expr| -> Option<(Expr, bool)> {
                match e.unnested() {
                    Expr::IsNull { expr, negated } => Some(((**expr).clone(), *negated)),
                    Expr::UnaryOp {
                        op: UnaryOperator::Not,
                        expr,
                    } => match expr.unnested() {
                        Expr::IsNull {
                            expr,
                            negated: false,
                        } => Some(((**expr).clone(), true)),
                        _ => None,
                    },
                    _ => None,
                }
            };
            if let (Some((a, na)), Some((b, nb))) = (null_test(left), null_test(right)) {
                if na != nb && a == b && !expr_is_volatile(&a) {
                    return true;
                }
            }
            is_tautology(left) || is_tautology(right)
        }
        _ => false,
    }
}

fn filter_conjuncts(condition: &Expr) -> Option<Option<Expr>> {
    let parts = conjuncts(condition);
    let mut kept: Vec<Expr> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for c in &parts {
        let key = printed(c);
        if is_tautology(c) || (seen.contains(&key) && !expr_is_volatile(c)) {
            continue;
        }
        seen.insert(key);
        kept.push(c.clone());
    }
    if kept.len() == parts.len() {
        return None;
    }
    Some(and_all(kept))
}

fn rule_predicates(root: &mut Query, _catalog: &Catalog) -> bool {
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            for clause in [&mut select.where_clause, &mut select.having] {
                if let Some(condition) = clause.as_ref() {
                    if let Some(new) = filter_conjuncts(condition) {
                        *clause = new;
                        changed = true;
                    }
                }
            }
        }
    });
    kumosql_sql::walk_query_exprs_mut(root, &mut |e| {
        if let Expr::InList { list, .. } = e {
            if list.is_empty() || !list.iter().all(|v| matches!(v, Expr::Literal(_))) {
                return;
            }
            let mut seen = BTreeSet::new();
            let before = list.len();
            list.retain(|v| seen.insert(printed(v)));
            if list.len() != before {
                changed = true;
            }
        }
    });
    changed
}

/// A predicate with its columns qualified by `new_alias`, or `None` if a column is not the
/// source's.
fn resolve_into(
    pred: &Expr,
    inner_name: &str,
    new_alias: &str,
    columns: Option<&Vec<String>>,
) -> Option<Expr> {
    if pred.has_subquery() {
        return None;
    }
    let mut out = pred.clone();
    let mut ok = true;
    crate::ast_util::for_each_column_mut(&mut out, &mut |e| {
        let Some(parts) = column_parts(e) else { return };
        let (qualifier, name) = match parts.as_slice() {
            [n] => (None, n.clone()),
            [q, n] => (Some(q.clone()), n.clone()),
            _ => {
                ok = false;
                return;
            }
        };
        if qualifier
            .as_ref()
            .is_some_and(|q| !q.eq_ignore_ascii_case(inner_name))
        {
            ok = false;
            return;
        }
        if columns.is_some_and(|c| !c.contains(&name.to_lowercase())) {
            ok = false;
            return;
        }
        *e = Expr::CompoundIdentifier(vec![Ident::new(new_alias), Ident::new(name)]);
    });
    ok.then_some(out)
}

fn rule_merge_filter(root: &mut Query, catalog: &Catalog) -> bool {
    let counts = cte_name_counts(root);
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        for select in body_selects_mut(&mut q.body) {
            let names: Vec<Option<String>> = from_items(select)
                .iter()
                .map(|(_, f)| factor_name(f).map(|n| n.to_lowercase()))
                .collect();
            let mut target: Option<(ItemPos, TableFactor, Vec<Expr>)> = None;
            for (pos, factor) in from_items(select) {
                if let (_, Some(j)) = pos {
                    let join = &select.from[pos.0].joins[j];
                    if join.natural || !matches!(join.kind, JoinKind::Inner | JoinKind::Cross) {
                        continue;
                    }
                }
                let TableFactor::Derived {
                    subquery,
                    alias: Some(alias),
                    sample: None,
                } = factor
                else {
                    continue;
                };
                let Some(body) = subquery.only_select() else {
                    continue;
                };
                if body.distinct
                    || body.select_as.is_some()
                    || body.group_by.is_some()
                    || body.having.is_some()
                    || body.qualify.is_some()
                    || !body.window.is_empty()
                {
                    continue;
                }
                let Some(source @ TableFactor::Table { .. }) = single_source(body) else {
                    continue;
                };
                if !plain_relation(source) || source.alias().is_some_and(|a| a.value.is_empty()) {
                    continue;
                }
                let source_name = factor_name(source).unwrap_or_default();
                if !star_only(body, Some(&source_name)) || query_is_volatile(subquery) {
                    continue;
                }
                let TableFactor::Table { name, .. } = source else {
                    continue;
                };
                let is_cte = one_part(name).is_some_and(|p| counts.contains_key(&p.to_lowercase()));
                if is_cte
                    && one_part(name).is_some_and(|p| counts.get(&p.to_lowercase()) != Some(&1))
                {
                    continue;
                }
                let columns = if is_cte {
                    None
                } else {
                    match catalog.columns_of(name) {
                        Some(c) => Some(c),
                        None => continue,
                    }
                };
                let alias_lower = alias.value.to_lowercase();
                if names
                    .iter()
                    .filter(|n| n.as_deref() == Some(alias_lower.as_str()))
                    .count()
                    != 1
                {
                    continue;
                }
                let mut moved = Vec::new();
                let mut ok = true;
                for c in body
                    .where_clause
                    .as_ref()
                    .map(conjuncts)
                    .unwrap_or_default()
                {
                    match resolve_into(&c, &source_name, &alias.value, columns) {
                        Some(m) => moved.push(m),
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    continue;
                }
                let mut bare = source.clone();
                bare.set_alias(None);
                target = Some((pos, with_alias(bare, alias.clone()), moved));
                break;
            }
            let Some(((i, j), replacement, moved)) = target else {
                continue;
            };
            match j {
                None => select.from[i].relation = replacement,
                Some(j) => select.from[i].joins[j].relation = replacement,
            }
            if !moved.is_empty() {
                let mut all = select
                    .where_clause
                    .as_ref()
                    .map(conjuncts)
                    .unwrap_or_default();
                all.extend(moved);
                select.where_clause = and_all(all);
            }
            changed = true;
            return;
        }
    });
    changed
}

fn rule_inner_order(root: &mut Query, _catalog: &Catalog) -> bool {
    fn strip(q: &mut Query) -> bool {
        if !q.order_by.is_empty() && q.limit.is_none() && q.pipes.is_empty() {
            q.order_by.clear();
            return true;
        }
        false
    }
    let mut changed = false;
    // CTE bodies and FROM subqueries only: an ORDER BY there orders nothing anyone can see
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        if let Some(with) = &mut q.with {
            for cte in &mut with.ctes {
                if strip(&mut cte.query) {
                    changed = true;
                    return;
                }
            }
        }
        for select in body_selects_mut(&mut q.body) {
            for twj in &mut select.from {
                let mut factors: Vec<&mut TableFactor> = vec![&mut twj.relation];
                factors.extend(twj.joins.iter_mut().map(|j| &mut j.relation));
                for f in factors {
                    if let TableFactor::Derived { subquery, .. } = f {
                        if strip(subquery) {
                            changed = true;
                            return;
                        }
                    }
                }
            }
        }
    });
    changed
}

fn rule_shared_sums(root: &mut Query, _catalog: &Catalog) -> bool {
    fn split(f: &Function) -> Option<(Expr, Expr, bool)> {
        if f.upper_name() != "SUM" || f.distinct || f.over.is_some() || f.args.len() != 1 {
            return None;
        }
        let FunctionArg::Expr(arg) = &f.args[0] else {
            return None;
        };
        match arg.unnested() {
            Expr::BinaryOp {
                left,
                op: op @ (BinaryOperator::Plus | BinaryOperator::Minus),
                right,
            } if column_parts(left).is_some()
                && matches!(**right, Expr::Literal(Literal::Int(_) | Literal::Float(_))) =>
            {
                Some((
                    (**left).clone(),
                    (**right).clone(),
                    *op == BinaryOperator::Minus,
                ))
            }
            _ => None,
        }
    }
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        for select in body_selects_mut(&mut q.body) {
            let mut by_column: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for item in &select.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    let mut copy = expr.clone();
                    kumosql_sql::walk_expr_mut(&mut copy, false, &mut |e| {
                        if let Expr::Function(f) = e {
                            if let Some((c, k, minus)) = split(f) {
                                by_column.entry(printed(&c)).or_default().insert(format!(
                                    "{}{}",
                                    if minus { "-" } else { "+" },
                                    printed(&k)
                                ));
                            }
                        }
                    });
                }
            }
            let shared: BTreeSet<String> = by_column
                .into_iter()
                .filter(|(_, ks)| ks.len() >= 2)
                .map(|(c, _)| c)
                .collect();
            if shared.is_empty() {
                continue;
            }
            for item in &mut select.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    kumosql_sql::walk_expr_mut(expr, false, &mut |e| {
                        let Expr::Function(f) = e else { return };
                        let Some((column, constant, minus)) = split(f) else {
                            return;
                        };
                        if !shared.contains(&printed(&column)) {
                            return;
                        }
                        let shift = Expr::binary(
                            constant,
                            BinaryOperator::Multiply,
                            Expr::function("COUNT", vec![column.clone()]),
                        );
                        let total = Expr::binary(
                            Expr::function("SUM", vec![column]),
                            if minus {
                                BinaryOperator::Minus
                            } else {
                                BinaryOperator::Plus
                            },
                            shift,
                        );
                        *e = Expr::Nested(Box::new(total));
                    });
                }
            }
            changed = true;
            return;
        }
    });
    changed
}

fn rule_constant_group_keys(root: &mut Query, _catalog: &Catalog) -> bool {
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        for select in body_selects_mut(&mut q.body) {
            let projection = select.projection.clone();
            let Some(GroupBy::Items(items)) = &mut select.group_by else {
                continue;
            };
            if items.len() < 2 {
                continue;
            }
            let constant = |item: &GroupByItem| -> bool {
                let GroupByItem::Expr(Expr::Literal(Literal::Int(t))) = item else {
                    return false;
                };
                let Ok(n) = t.parse::<usize>() else {
                    return false;
                };
                match n.checked_sub(1).and_then(|i| projection.get(i)) {
                    Some(SelectItem::Expr { expr, .. }) => {
                        matches!(expr.unnested(), Expr::Literal(l) if *l != Literal::Null)
                    }
                    _ => false,
                }
            };
            let keep: Vec<GroupByItem> = items.iter().filter(|i| !constant(i)).cloned().collect();
            if !keep.is_empty() && keep.len() < items.len() {
                *items = keep;
                changed = true;
                return;
            }
        }
    });
    changed
}

fn rule_inline_cte(root: &mut Query, _catalog: &Catalog) -> bool {
    let counts = cte_name_counts(root);
    if counts.values().any(|c| *c > 1) {
        return false;
    }
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed {
            return;
        }
        let Some(with) = &q.with else { return };
        if with.recursive || with.ctes.iter().any(|c| query_is_volatile(&c.query)) {
            return;
        }
        if crate::inline_ctes::inline_once(q) {
            if q.with.as_ref().is_some_and(|w| w.ctes.is_empty()) {
                q.with = None;
            }
            changed = true;
        }
    });
    changed
}

fn has_agg_or_window(expr: &Expr) -> bool {
    has_aggregate(expr) || has_window(expr)
}

fn rule_merge_projection(root: &mut Query, _catalog: &Catalog) -> bool {
    let mut changed = false;
    for_each_query_mut(root, &mut |q| {
        if changed || !q.pipes.is_empty() {
            return;
        }
        if let Some(new) = merge_projection_once(q) {
            *q = new;
            changed = true;
        }
    });
    changed
}

fn merge_projection_once(q: &Query) -> Option<Query> {
    let SetExpr::Select(outer) = &q.body else {
        return None;
    };
    let [twj] = outer.from.as_slice() else {
        return None;
    };
    if !twj.joins.is_empty() {
        return None;
    }
    let TableFactor::Derived {
        subquery,
        alias,
        sample: None,
    } = &twj.relation
    else {
        return None;
    };
    let alias = alias.as_ref().map(|a| a.value.to_lowercase());
    let body = subquery.only_select()?;
    if body.distinct
        || body.select_as.is_some()
        || body.group_by.is_some()
        || body.having.is_some()
        || body.qualify.is_some()
        || !body.window.is_empty()
        || body.from.is_empty()
        || query_is_volatile(subquery)
    {
        return None;
    }
    let mut mapping: BTreeMap<String, Expr> = BTreeMap::new();
    for item in &body.projection {
        let SelectItem::Expr { expr, alias } = item else {
            return None;
        };
        if has_agg_or_window(expr) || expr.has_subquery() {
            return None;
        }
        let name = alias
            .as_ref()
            .map(|a| a.value.clone())
            .or_else(|| expr.implicit_name())?
            .to_lowercase();
        if mapping.insert(name, expr.clone()).is_some() {
            return None;
        }
    }
    if outer.projection.iter().any(|i| i.is_star()) {
        return None;
    }
    // no other query inside the outer select
    let mut others = 0;
    let mut probe = Query::from_select({
        let mut s = (**outer).clone();
        s.from.clear();
        s
    });
    probe.order_by = q.order_by.clone();
    probe.walk_selects(|_| others += 1);
    if others != 1 {
        return None;
    }
    let output_names: BTreeSet<String> = outer
        .projection
        .iter()
        .filter_map(|i| match i {
            SelectItem::Expr { alias: Some(a), .. } => Some(a.value.to_lowercase()),
            _ => None,
        })
        .collect();
    let mut uses: BTreeMap<String, usize> = BTreeMap::new();
    let mut cols: Vec<Vec<String>> = columns_anywhere(&{
        let mut s = (**outer).clone();
        s.from.clear();
        s
    });
    for o in &q.order_by {
        let mut copy = o.expr.clone();
        kumosql_sql::walk_expr_mut(&mut copy, false, &mut |e| {
            if let Some(p) = column_parts(e) {
                cols.push(p);
            }
        });
    }
    for parts in &cols {
        let (qualifier, name) = match parts.as_slice() {
            [n] => (None, n.to_lowercase()),
            [t, n] => (Some(t.to_lowercase()), n.to_lowercase()),
            _ => return None,
        };
        if qualifier.is_some() && qualifier != alias {
            return None;
        }
        match mapping.get(&name) {
            None => {
                if qualifier.is_some() || !output_names.contains(&name) {
                    return None;
                }
            }
            Some(target) => {
                if qualifier.is_none()
                    && output_names.contains(&name)
                    && column_parts(target).is_none()
                {
                    return None; // an output alias and an input column share the name
                }
                *uses.entry(name).or_default() += 1;
            }
        }
    }
    if uses.iter().any(|(n, count)| {
        *count > 1
            && !matches!(
                mapping.get(n),
                Some(Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Literal(_))
            )
    }) {
        return None;
    }
    let substitute = |e: &mut Expr| {
        let Some(parts) = column_parts(e) else { return };
        let name = parts.last().map(|n| n.to_lowercase()).unwrap_or_default();
        let qualified = parts.len() == 2;
        if !qualified && output_names.contains(&name) && !mapping.contains_key(&name) {
            return;
        }
        let Some(target) = mapping.get(&name) else {
            return;
        };
        *e = match target {
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Literal(_) => target.clone(),
            other => Expr::Nested(Box::new(other.clone())),
        };
    };
    let mut new_outer = (**outer).clone();
    for item in &mut new_outer.projection {
        if let SelectItem::Expr { expr, alias } = item {
            if alias.is_none() {
                if let Some(parts) = column_parts(expr) {
                    let name = parts.last().cloned().unwrap_or_default();
                    let same = matches!(
                        mapping.get(&name.to_lowercase()).and_then(column_parts),
                        Some(t) if t.last().is_some_and(|l| l.eq_ignore_ascii_case(&name))
                    );
                    if !same {
                        *alias = Some(Ident::new(name));
                    }
                }
            }
            crate::ast_util::for_each_column_mut(expr, &mut |e| substitute(e));
        }
    }
    for e in new_outer
        .where_clause
        .iter_mut()
        .chain(new_outer.having.iter_mut())
        .chain(new_outer.qualify.iter_mut())
    {
        crate::ast_util::for_each_column_mut(e, &mut |x| substitute(x));
    }
    if let Some(GroupBy::Items(items)) = &mut new_outer.group_by {
        for item in items {
            if let GroupByItem::Expr(e) = item {
                crate::ast_util::for_each_column_mut(e, &mut |x| substitute(x));
            }
        }
    }
    let mut order = q.order_by.clone();
    for o in &mut order {
        let alias_ref = matches!(&o.expr, Expr::Identifier(i) if output_names.contains(&i.value.to_lowercase()));
        if !alias_ref {
            crate::ast_util::for_each_column_mut(&mut o.expr, &mut |x| substitute(x));
        }
    }
    let mut conds = body
        .where_clause
        .as_ref()
        .map(conjuncts)
        .unwrap_or_default();
    conds.extend(
        new_outer
            .where_clause
            .as_ref()
            .map(conjuncts)
            .unwrap_or_default(),
    );
    new_outer.from = body.from.clone();
    new_outer.where_clause = and_all(conds);
    let mut out = q.clone();
    out.body = SetExpr::Select(Box::new(new_outer));
    out.order_by = order;
    Some(out)
}

/// The rules in the order they are tried.
pub fn rules() -> Vec<(&'static str, OptimizerRule)> {
    vec![
        ("unused_cte", rule_unused_cte as OptimizerRule),
        ("passthrough", rule_passthrough),
        ("one_row_join", rule_one_row_join),
        ("predicates", rule_predicates),
        ("merge_filter", rule_merge_filter),
        ("merge_projection", rule_merge_projection),
        ("inner_order", rule_inner_order),
        ("shared_sums", rule_shared_sums),
        ("constant_group_keys", rule_constant_group_keys),
    ]
}

// ------------------------------------------------------------------ search

fn apply_to_fixpoint(
    mut tree: Query,
    input: &Input<'_>,
    catalog: &Catalog,
    rules: &[(&'static str, OptimizerRule)],
    steps: &mut Vec<String>,
    snapshots: &mut Vec<String>,
    limit: usize,
) {
    for _ in 0..limit {
        let mut next = None;
        for (name, rule) in rules {
            let mut candidate = tree.clone();
            if rule(&mut candidate, catalog) && candidate != tree {
                if let Some(text) = input.restore(kumosql_sql::query_to_sql(&candidate)) {
                    next = Some((candidate, *name, text));
                    break;
                }
            }
        }
        let Some((candidate, name, text)) = next.or_else(|| {
            let unwrapped = rule_unwrap_root(&tree).filter(|q| *q != tree)?;
            let text = input.restore(kumosql_sql::query_to_sql(&unwrapped))?;
            Some((unwrapped, "passthrough", text))
        }) else {
            break;
        };
        tree = candidate;
        steps.push(name.to_string());
        snapshots.push(text);
    }
}

fn key(sql: &str) -> String {
    sql.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_single_query(sql: &str) -> Option<Query> {
    let input = Input::new(sql)?;
    parse_body(input.masked())
}

/// The query `sql` is, when it is one query statement.
pub(crate) fn parse_body(sql: &str) -> Option<Query> {
    match kumosql_sql::parse_statements(sql).ok()?.as_slice() {
        [Statement::Query(q)] => Some((**q).clone()),
        _ => None,
    }
}

/// Distinct rewritten statements (most rewritten first), each with its steps; may be empty.
pub fn rewrite_candidates(sql: &str, catalog: &Catalog) -> Vec<Candidate> {
    rewrite_candidates_with(sql, catalog, &rules(), OptimizeOptions::default().max_steps)
}

fn rewrite_candidates_with(
    sql: &str,
    catalog: &Catalog,
    base_rules: &[(&'static str, OptimizerRule)],
    max_steps: usize,
) -> Vec<Candidate> {
    let Some(input) = Input::new(sql) else {
        return Vec::new();
    };
    let Some(tree) = parse_body(input.masked()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    if let Some(original) = input.restore(kumosql_sql::query_to_sql(&tree)) {
        seen.insert(key(&original));
    }
    for extra in [true, false] {
        let mut rules = base_rules.to_vec();
        if extra {
            rules.push(("inline_cte", rule_inline_cte));
        }
        let mut steps = Vec::new();
        let mut snapshots = Vec::new();
        apply_to_fixpoint(
            tree.clone(),
            &input,
            catalog,
            &rules,
            &mut steps,
            &mut snapshots,
            max_steps,
        );
        let Some(text) = snapshots.last() else {
            continue;
        };
        if seen.insert(key(text)) {
            out.push(Candidate {
                sql: text.clone(),
                steps,
                snapshots,
            });
        }
    }
    out
}

/// Whether `rewritten` may replace `original` automatically: proven equivalent with the catalog's
/// facts as evidence, and admitted under the default (strict) [`AdmissionPolicy`].
pub fn prove(original: &str, rewritten: &str, catalog: &Catalog) -> bool {
    prove_admitted(original, rewritten, catalog, &AdmissionPolicy::default())
}

/// [`prove`] under an explicit [`AdmissionPolicy`].
pub fn prove_admitted(
    original: &str,
    rewritten: &str,
    catalog: &Catalog,
    policy: &AdmissionPolicy,
) -> bool {
    prove_reason(original, rewritten, catalog, policy).ok
}

/// [`prove_admitted`], and why the rewrite is or is not proven.
pub fn prove_with_reason(
    original: &str,
    rewritten: &str,
    catalog: &Catalog,
    policy: &AdmissionPolicy,
) -> (bool, String) {
    let judged = prove_reason(original, rewritten, catalog, policy);
    (judged.ok, judged.reason)
}

/// Whether one rewrite is proven and admitted, why, and what the proof rests on.
struct Judged {
    ok: bool,
    reason: String,
    assumptions: Vec<String>,
}

fn prove_reason(
    original: &str,
    rewritten: &str,
    catalog: &Catalog,
    policy: &AdmissionPolicy,
) -> Judged {
    let options = ProveOptions::default().with_schema(catalog.prover_schema());
    if kumosql_sql::looks_like_sqlx(original) || kumosql_sql::looks_like_sqlx(rewritten) {
        // The rewrite verifier checks the blocks and uses content-based identities. A
        // positional mask would equate unrelated refs and treat dynamic SQL as a column.
        let trusted = (parse_single_query(original).is_some()
            && parse_single_query(rewritten).is_some())
        .then(|| crate::verify_rewrite_admitting(original, rewritten, None, &options, policy))
        .filter(crate::Verification::trusted);
        return match trusted {
            Some(verification) => Judged {
                ok: true,
                reason: "proven equivalent".into(),
                assumptions: verification.assumptions(),
            },
            None => Judged {
                ok: false,
                reason: "SQLX equivalence not proven".into(),
                assumptions: Vec::new(),
            },
        };
    }
    let r = prove_equivalent(original, rewritten, &options);
    let admission = r.admission(original, rewritten, &options, policy);
    if r.proven() && !admission.permitted {
        let reasons: Vec<String> = admission.reasons.into_iter().map(|r| r.detail).collect();
        return Judged {
            ok: false,
            reason: format!(
                "proven, but automatic use is refused: {}",
                reasons.join("; ")
            ),
            assumptions: Vec::new(),
        };
    }
    Judged {
        ok: admission.permitted,
        reason: r.reason,
        assumptions: if admission.permitted {
            r.assumptions
        } else {
            Vec::new()
        },
    }
}

/// Add the texts of `more` that `all` does not hold yet.
fn extend_new(all: &mut Vec<String>, more: Vec<String>) {
    for text in more {
        if !all.contains(&text) {
            all.push(text);
        }
    }
}

/// A rough size used to rank proven candidates: syntax-tree nodes.
pub fn size(sql: &str) -> usize {
    struct Count(usize);
    impl Visitor for Count {
        fn visit_expr(&mut self, _: &Expr) {
            self.0 += 1;
        }
        fn visit_select(&mut self, s: &Select) {
            self.0 += 1 + usize::from(s.distinct) + usize::from(s.group_by.is_some());
        }
        fn visit_table_factor(&mut self, _: &TableFactor) {
            self.0 += 1;
        }
        fn visit_query(&mut self, q: &Query) {
            self.0 += q.with.as_ref().map_or(0, |w| w.ctes.len());
        }
    }
    let Some(input) = Input::new(sql) else {
        return usize::MAX;
    };
    let Ok(statements) = kumosql_sql::parse_statements(input.masked()) else {
        return usize::MAX;
    };
    let mut c = Count(0);
    for s in &statements {
        walk_statement(s, &mut c);
    }
    c.0
}

/// The whole candidate if proven, else the longest proven chain of steps: the text, its steps,
/// what the proofs rest on, and why the rest is not proven.
#[allow(clippy::type_complexity)]
fn prove_chain(
    sql: &str,
    candidate: &Candidate,
    catalog: &Catalog,
    policy: &AdmissionPolicy,
) -> (Option<String>, Vec<String>, Vec<String>, Vec<String>) {
    let whole = prove_reason(sql, &candidate.sql, catalog, policy);
    if whole.ok {
        return (
            Some(candidate.sql.clone()),
            candidate.steps.clone(),
            whole.assumptions,
            Vec::new(),
        );
    }
    let mut reasons = vec![format!("whole: {}", whole.reason)];
    let mut assumptions = Vec::new();
    let mut current = sql.to_string();
    let mut done = 0;
    for (index, (step, text)) in candidate.steps.iter().zip(&candidate.snapshots).enumerate() {
        if key(text) == key(&current) {
            done = index + 1;
            continue;
        }
        let judged = prove_reason(&current, text, catalog, policy);
        if !judged.ok {
            reasons.push(format!("step {} {step}: {}", index + 1, judged.reason));
            break;
        }
        extend_new(&mut assumptions, judged.assumptions);
        current = text.clone();
        done = index + 1;
    }
    if done == 0 || key(&current) == key(sql) {
        return (None, Vec::new(), Vec::new(), reasons);
    }
    let steps = candidate.steps[..done].to_vec();
    (Some(current), steps, assumptions, reasons)
}

// ------------------------------------------------------------------ deletions

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deletion {
    Distinct,
    GroupKey(usize),
    GroupBy,
    GroupByToDistinct,
    Join(usize, usize),
    Where(Option<usize>),
    Having(Option<usize>),
    On(usize, usize, usize),
}

impl Deletion {
    fn name(self) -> &'static str {
        match self {
            Deletion::Distinct => "drop_distinct",
            Deletion::GroupKey(_) => "drop_group_key",
            Deletion::GroupBy => "drop_group_by",
            Deletion::GroupByToDistinct => "group_by_to_distinct",
            Deletion::Join(..) => "drop_join",
            Deletion::Where(_) | Deletion::Having(_) | Deletion::On(..) => "drop_predicate",
        }
    }
}

fn deletion_edits(query: &Query) -> Vec<(usize, Deletion)> {
    let mut copy = query.clone();
    let mut out = Vec::new();
    let mut index = 0;
    for_each_query_mut(&mut copy, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            let here = index;
            index += 1;
            if select.distinct && select.select_as.is_none() {
                out.push((here, Deletion::Distinct));
            }
            if let Some(GroupBy::Items(items)) = &select.group_by {
                let plain = items.iter().all(|i| matches!(i, GroupByItem::Expr(_)));
                if plain && items.len() > 1 {
                    for k in 0..items.len() {
                        out.push((here, Deletion::GroupKey(k)));
                    }
                }
                let aggregated = select.projection.iter().any(|i| match i {
                    SelectItem::Expr { expr, .. } => has_agg_or_window(expr),
                    _ => false,
                });
                if plain && select.having.is_none() && !aggregated {
                    out.push((here, Deletion::GroupBy));
                    if !select.distinct {
                        out.push((here, Deletion::GroupByToDistinct));
                    }
                }
            }
            let star = select.projection.iter().any(|i| i.is_star());
            let all_columns = columns_anywhere(select);
            for (t, twj) in select.from.iter().enumerate() {
                for (j, join) in twj.joins.iter().enumerate() {
                    let Some(alias) = factor_name(&join.relation) else {
                        continue;
                    };
                    if matches!(join.constraint, JoinConstraint::Using(_))
                        || matches!(join.kind, JoinKind::Right | JoinKind::Full)
                        || star
                    {
                        continue;
                    }
                    let on_columns = match &join.constraint {
                        JoinConstraint::On(e) => crate::ast_util::columns_of(e),
                        _ => Vec::new(),
                    };
                    let qualified_by = |cols: &[Vec<String>]| {
                        cols.iter()
                            .filter(|p| p.len() >= 2 && p[0].eq_ignore_ascii_case(&alias))
                            .count()
                    };
                    if qualified_by(&all_columns) == qualified_by(&on_columns) {
                        out.push((here, Deletion::Join(t, j)));
                    }
                }
            }
            for (clause, make) in [
                (
                    &select.where_clause,
                    Deletion::Where as fn(Option<usize>) -> Deletion,
                ),
                (&select.having, Deletion::Having),
            ] {
                if let Some(c) = clause {
                    let n = conjuncts(c).len();
                    if n == 1 {
                        out.push((here, make(None)));
                    } else {
                        for k in 0..n {
                            out.push((here, make(Some(k))));
                        }
                    }
                }
            }
            for (t, twj) in select.from.iter().enumerate() {
                for (j, join) in twj.joins.iter().enumerate() {
                    if let JoinConstraint::On(e) = &join.constraint {
                        let n = conjuncts(e).len();
                        if n > 1 {
                            for k in 0..n {
                                out.push((here, Deletion::On(t, j, k)));
                            }
                        }
                    }
                }
            }
        }
    });
    out
}

fn without(items: Vec<Expr>, k: usize) -> Option<Expr> {
    and_all(
        items
            .into_iter()
            .enumerate()
            .filter(|(i, _)| *i != k)
            .map(|(_, e)| e)
            .collect(),
    )
}

fn apply_deletion(query: &Query, target: usize, edit: Deletion) -> Option<Query> {
    let mut copy = query.clone();
    let mut index = 0;
    let mut done = false;
    for_each_query_mut(&mut copy, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            let here = index;
            index += 1;
            if here != target || done {
                continue;
            }
            done = true;
            match edit {
                Deletion::Distinct => select.distinct = false,
                Deletion::GroupKey(k) => {
                    if let Some(GroupBy::Items(items)) = &mut select.group_by {
                        if k < items.len() {
                            items.remove(k);
                        }
                    }
                }
                Deletion::GroupBy => select.group_by = None,
                Deletion::GroupByToDistinct => {
                    select.group_by = None;
                    select.distinct = true;
                }
                Deletion::Join(t, j) => {
                    if t < select.from.len() && j < select.from[t].joins.len() {
                        select.from[t].joins.remove(j);
                    }
                }
                Deletion::Where(k) => {
                    select.where_clause = match (k, select.where_clause.take()) {
                        (Some(k), Some(c)) => without(conjuncts(&c), k),
                        _ => None,
                    }
                }
                Deletion::Having(k) => {
                    select.having = match (k, select.having.take()) {
                        (Some(k), Some(c)) => without(conjuncts(&c), k),
                        _ => None,
                    }
                }
                Deletion::On(t, j, k) => {
                    if let Some(join) = select.from.get_mut(t).and_then(|x| x.joins.get_mut(j)) {
                        if let JoinConstraint::On(e) = &join.constraint {
                            if let Some(rest) = without(conjuncts(e), k) {
                                join.constraint = JoinConstraint::On(rest);
                            }
                        }
                    }
                }
            }
        }
    });
    done.then_some(copy)
}

/// References BigQuery would reject after a deletion: ungrouped columns, and `ORDER BY` keys of a
/// `SELECT DISTINCT` that it does not project.
fn grouping_violations(query: &Query) -> usize {
    fn uncovered(
        e: &Expr,
        grouped: &BTreeSet<String>,
        aliases: &BTreeSet<String>,
        top: bool,
    ) -> usize {
        if grouped.contains(&printed(e)) {
            return 0;
        }
        match e {
            Expr::Function(f)
                if f.over.is_some() || kumosql_prover::volatile::is_aggregate_call(f) =>
            {
                0
            }
            Expr::Identifier(i) if !top && aliases.contains(&i.value.to_lowercase()) => 0,
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => 1,
            Expr::Subquery(_) | Expr::Exists(_) | Expr::ArraySubquery(_) => 0,
            Expr::Function(f) => f
                .args
                .iter()
                .map(|a| match a {
                    FunctionArg::Expr(x) => uncovered(x, grouped, aliases, top),
                    _ => 0,
                })
                .sum(),
            other => {
                let mut copy = other.clone();
                crate::ast_util::expr_children_mut(&mut copy)
                    .into_iter()
                    .map(|c| uncovered(c, grouped, aliases, top))
                    .sum()
            }
        }
    }
    let mut count = 0;
    let mut copy = query.clone();
    for_each_query_mut(&mut copy, &mut |q| {
        let order: Vec<Expr> = q.order_by.iter().map(|o| o.expr.clone()).collect();
        let is_body = matches!(q.body, SetExpr::Select(_));
        for select in body_selects_mut(&mut q.body) {
            let outputs: Vec<&Expr> = select
                .projection
                .iter()
                .filter_map(|i| match i {
                    SelectItem::Expr { expr, .. } => Some(expr),
                    _ => None,
                })
                .collect();
            let aliases: BTreeSet<String> = select
                .projection
                .iter()
                .filter_map(SelectItem::output_name)
                .map(|n| n.to_lowercase())
                .collect();
            if select.distinct && is_body && !order.is_empty() {
                let listed: BTreeSet<String> = outputs.iter().map(|e| printed(e)).collect();
                for key in &order {
                    let alias_ref = matches!(key, Expr::Identifier(i) if aliases.contains(&i.value.to_lowercase()));
                    if !listed.contains(&printed(key)) && !alias_ref {
                        count += 1;
                    }
                }
            }
            let Some(GroupBy::Items(items)) = &select.group_by else {
                continue;
            };
            if items.is_empty() || !items.iter().all(|i| matches!(i, GroupByItem::Expr(_))) {
                continue;
            }
            let mut grouped: BTreeSet<String> = BTreeSet::new();
            for item in items {
                if let GroupByItem::Expr(e) = item {
                    if let Expr::Literal(Literal::Int(t)) = e {
                        if let Some(SelectItem::Expr { expr, .. }) = t
                            .parse::<usize>()
                            .ok()
                            .and_then(|n| n.checked_sub(1))
                            .and_then(|i| select.projection.get(i))
                        {
                            grouped.insert(printed(expr));
                            continue;
                        }
                    }
                    grouped.insert(printed(e));
                }
            }
            let empty = BTreeSet::new();
            for e in &outputs {
                count += uncovered(e, &grouped, &empty, true);
            }
            if let Some(h) = &select.having {
                count += uncovered(h, &grouped, &aliases, false);
            }
            if is_body {
                for key in &order {
                    count += uncovered(key, &grouped, &aliases, false);
                }
            }
        }
    });
    count
}

/// Greedily delete `DISTINCT`s, `GROUP BY`s, joins and predicates the prover shows redundant.
///
/// Returns the SQL and the deletions kept; each is proven equivalent to the query before it and
/// admitted under the default (strict) [`AdmissionPolicy`].
pub fn search_deletions(
    sql: &str,
    catalog: &Catalog,
    max_proofs: usize,
    cost: Option<&CostFn>,
) -> (String, Vec<String>) {
    search_deletions_admitting(sql, catalog, max_proofs, cost, &AdmissionPolicy::default())
}

/// [`search_deletions`] under an explicit [`AdmissionPolicy`].
pub fn search_deletions_admitting(
    sql: &str,
    catalog: &Catalog,
    max_proofs: usize,
    cost: Option<&CostFn>,
    policy: &AdmissionPolicy,
) -> (String, Vec<String>) {
    let (text, steps, _) = deletions_with_assumptions(sql, catalog, max_proofs, cost, policy);
    (text, steps)
}

/// Every form of `sql` with one `DISTINCT`, `GROUP BY` key, join or predicate deleted, which
/// [`search_deletions`] tries first. None is proven yet.
pub fn deletion_candidates(sql: &str) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let Some(input) = Input::new(sql) else {
        return out;
    };
    let Some(tree) = parse_body(input.masked()) else {
        return out;
    };
    let violations = grouping_violations(&tree);
    for (target, edit) in deletion_edits(&tree) {
        let Some(edited) = apply_deletion(&tree, target, edit) else {
            continue;
        };
        let Some(text) = input.restore(kumosql_sql::query_to_sql(&edited)) else {
            continue;
        };
        if key(&text) == key(sql)
            || parse_single_query(&text).is_none()
            || grouping_violations(&edited) > violations
        {
            continue;
        }
        out.push(Candidate {
            sql: text.clone(),
            steps: vec![edit.name().to_string()],
            snapshots: vec![text],
        });
    }
    out
}

/// [`search_deletions_admitting`], and what the proofs of the deletions rest on.
fn deletions_with_assumptions(
    sql: &str,
    catalog: &Catalog,
    max_proofs: usize,
    cost: Option<&CostFn>,
    policy: &AdmissionPolicy,
) -> (String, Vec<String>, Vec<String>) {
    let mut current = sql.to_string();
    let mut steps = Vec::new();
    let mut assumptions = Vec::new();
    let mut proofs = 0;
    'outer: while let Some(input) = Input::new(&current) {
        let Some(tree) = parse_body(input.masked()) else {
            break;
        };
        let violations = grouping_violations(&tree);
        let current_cost = cost.and_then(|c| c(&current));
        for (target, edit) in deletion_edits(&tree) {
            let Some(edited) = apply_deletion(&tree, target, edit) else {
                continue;
            };
            let Some(text) = input.restore(kumosql_sql::query_to_sql(&edited)) else {
                continue;
            };
            if key(&text) == key(&current)
                || parse_single_query(&text).is_none()
                || grouping_violations(&edited) > violations
            {
                continue;
            }
            if proofs >= max_proofs {
                break 'outer;
            }
            proofs += 1;
            let judged = prove_reason(&current, &text, catalog, policy);
            if judged.ok {
                if let (Some(c), Some(before)) = (cost, current_cost) {
                    match c(&text) {
                        Some(after) if after <= before * 1.02 => {}
                        _ => continue,
                    }
                }
                current = text;
                steps.push(edit.name().to_string());
                extend_new(&mut assumptions, judged.assumptions);
                continue 'outer;
            }
        }
        break;
    }
    (current, steps, assumptions)
}

/// The best proven rewrite of `sql`, or `Outcome { sql: None, .. }` with the reason.
pub fn optimize(sql: &str, catalog: &Catalog, options: &OptimizeOptions) -> Outcome {
    optimize_with_rules(sql, catalog, options, &rules())
}

/// [`optimize`] with a custom rule list (for testing that unproven rules are refused).
pub fn optimize_with_rules(
    sql: &str,
    catalog: &Catalog,
    options: &OptimizeOptions,
    rule_list: &[(&'static str, OptimizerRule)],
) -> Outcome {
    if parse_single_query(sql).is_none() {
        return Outcome {
            sql: None,
            reason: "not rewritten: the input is not one query that parses".into(),
            steps: Vec::new(),
            assumptions: Vec::new(),
        };
    }
    let candidates = rewrite_candidates_with(sql, catalog, rule_list, options.max_steps);
    if candidates.is_empty() && !options.deletions {
        return Outcome {
            sql: None,
            reason: "no rule applies".into(),
            steps: Vec::new(),
            assumptions: Vec::new(),
        };
    }
    let base_cost = options.cost.as_ref().and_then(|c| c(sql));
    let mut reasons = Vec::new();
    let mut proven: Vec<(usize, String, Vec<String>, Vec<String>)> = Vec::new();
    for candidate in &candidates {
        let (text, steps, rests_on, why) = prove_chain(sql, candidate, catalog, &options.admission);
        reasons.extend(why);
        let Some(text) = text else { continue };
        if let (Some(cost), Some(base)) = (&options.cost, base_cost) {
            match cost(&text) {
                Some(c) if c <= base * 1.02 => {}
                other => {
                    reasons.push(format!(
                        "proven but estimated cost {} is above {base}",
                        other.map_or_else(|| "unknown".to_string(), |c| c.to_string())
                    ));
                    continue;
                }
            }
        }
        proven.push((size(&text), text, steps, rests_on));
    }
    proven.sort();
    if options.deletions {
        let base = proven
            .first()
            .map(|p| p.1.clone())
            .unwrap_or_else(|| sql.to_string());
        let (text, extra, extra_rests_on) = deletions_with_assumptions(
            &base,
            catalog,
            options.max_deletion_proofs,
            options.cost.as_ref(),
            &options.admission,
        );
        if !extra.is_empty() {
            let (mut steps, mut rests_on) = proven
                .first()
                .map(|p| (p.2.clone(), p.3.clone()))
                .unwrap_or_default();
            steps.extend(extra);
            extend_new(&mut rests_on, extra_rests_on);
            proven = vec![(size(&text), text, steps, rests_on)];
        }
    }
    match proven.into_iter().next() {
        Some((_, text, steps, assumptions)) => Outcome {
            sql: Some(text),
            reason: "proven equivalent".into(),
            steps,
            assumptions,
        },
        None => Outcome {
            sql: None,
            reason: if reasons.is_empty() {
                "not proven".into()
            } else {
                reasons.join("; ")
            },
            steps: Vec::new(),
            assumptions: Vec::new(),
        },
    }
}

/// Whether the statement's outermost query has `ORDER BY` (row order is observable).
pub fn has_top_level_order(sql: &str) -> bool {
    parse_single_query(sql).is_some_and(|q| !q.order_by.is_empty())
}
