//! Cleanup rules: trivial predicates, redundant parentheses, CTE tidying and redundant
//! `DISTINCT`.
//!
//! Each rule is conservative, and every change it makes is checked by the equivalence prover:
//!
//! * `remove_trivial_predicates`: `WHERE 1 = 1`, `AND TRUE`, `OR FALSE` and other literal-only
//!   comparisons. Only three-valued-logic identities are used (`p AND TRUE = p`,
//!   `p OR FALSE = p`), so NULL behaviour is kept. Annihilators such as `p AND FALSE` are not
//!   applied: they would drop `p` and any error it raises. `HAVING TRUE` goes only with a
//!   `GROUP BY` (without one it makes the query an aggregate), and `ON TRUE` stays (an inner join
//!   needs a condition). `UPDATE`, `DELETE` and `MERGE` are left unchanged: DML rewrites are not
//!   proven.
//! * `remove_redundant_parentheses`: parentheses that cannot change how an expression parses.
//!   An unaliased projection keeps them (BigQuery names the column after the expression), and so
//!   do `(t).x`, `(a OR b) AND c` and `(a AND b) OR c` (for readability).
//! * `deduplicate_ctes`: root CTEs with identical, deterministic bodies (no `LIMIT`).
//! * `remove_unused_ctes`: root CTEs nothing references (transitively).
//! * `remove_redundant_distinct`: `SELECT DISTINCT` over a plain `GROUP BY` whose keys are all
//!   projected unchanged.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_sql::ast::*;

use crate::ast_util::{
    body_selects_mut, collect_refs, cte_dependency_errors, expr_children_mut,
    for_each_statement_query_mut, has_nested_with, is_dml, join_constraints_mut, named_as_value,
    one_part, query_is_volatile, statement_query, statement_query_mut, walk_refs_mut,
};
use crate::engine::{RewriteRule, StatementRewrite};

// ------------------------------------------------------------------ trivial predicates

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

const INT64_MAX: u128 = i64::MAX as u128;

/// Compare two numeric literals the way BigQuery would, when certain: two INT64 literals
/// exactly; any other pair only when their texts are identical (INT64 may be coerced to FLOAT64
/// and lose precision).
fn literal_compare(op: BinaryOperator, left: &Expr, right: &Expr) -> Option<bool> {
    let text = |e: &Expr| -> Option<(String, bool)> {
        match e {
            Expr::Literal(Literal::Int(t)) => Some((t.clone(), true)),
            Expr::Literal(Literal::Float(t)) => Some((t.clone(), false)),
            _ => None,
        }
    };
    let (a, a_int) = text(left)?;
    let (b, b_int) = text(right)?;
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|c| c.is_ascii_digit());
    let (x, y): (u128, u128) = if a_int && b_int && digits(&a) && digits(&b) {
        let x: u128 = a.parse().ok()?;
        let y: u128 = b.parse().ok()?;
        if x.max(y) > INT64_MAX {
            return None;
        }
        (x, y)
    } else if a == b {
        (0, 0)
    } else {
        return None;
    };
    Some(match op {
        BinaryOperator::Eq => x == y,
        BinaryOperator::NotEq => x != y,
        BinaryOperator::Gt => x > y,
        BinaryOperator::GtEq => x >= y,
        BinaryOperator::Lt => x < y,
        BinaryOperator::LtEq => x <= y,
        _ => return None,
    })
}

/// The truth value of a predicate built only from literals, or `None`.
pub(crate) fn truth(expr: &Expr) -> Option<bool> {
    match expr.unnested() {
        Expr::Literal(Literal::Bool(b)) => Some(*b),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => truth(expr).map(|t| !t),
        Expr::BinaryOp { left, op, right } if is_comparison(*op) => {
            let (l, r) = (left.unnested(), right.unnested());
            if let Some(found) = literal_compare(*op, l, r) {
                return Some(found);
            }
            // two string literals are equal exactly when their values are
            match (l, r, op) {
                (
                    Expr::Literal(Literal::String(a)),
                    Expr::Literal(Literal::String(b)),
                    BinaryOperator::Eq | BinaryOperator::NotEq,
                ) if a.value == b.value => Some(*op == BinaryOperator::Eq),
                _ => None,
            }
        }
        _ => None,
    }
}

fn bool_lit(value: bool) -> Expr {
    Expr::Literal(Literal::Bool(value))
}

fn is_bool_lit(expr: &Expr) -> bool {
    matches!(expr, Expr::Literal(Literal::Bool(_)))
}

/// Drop `TRUE` from `AND` chains and `FALSE` from `OR` chains, folding literal comparisons.
///
/// The walk only descends through parentheses, `AND`, `OR` and `NOT`, so it stays in boolean
/// context. Returns the new expression and the number of changes.
pub fn simplify_predicate(expr: Expr) -> (Expr, usize) {
    match expr {
        Expr::Nested(inner) => {
            let (inner, changes) = simplify_predicate(*inner);
            // `(TRUE)` folds away, and so does a group simplification reduced to one operand
            if is_bool_lit(&inner) || (changes > 0 && self_delimited(&inner)) {
                (inner, changes + 1)
            } else {
                (Expr::Nested(Box::new(inner)), changes)
            }
        }
        Expr::BinaryOp {
            left,
            op: op @ (BinaryOperator::And | BinaryOperator::Or),
            right,
        } => {
            let identity = op == BinaryOperator::And;
            let (left, lc) = simplify_predicate(*left);
            let (right, rc) = simplify_predicate(*right);
            let changes = lc + rc;
            if truth(&left) == Some(identity) {
                return (right, changes + 1);
            }
            if truth(&right) == Some(identity) {
                return (left, changes + 1);
            }
            (Expr::binary(left, op, right), changes)
        }
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => {
            let (inner, changes) = simplify_predicate(*expr);
            let node = Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: Box::new(inner),
            };
            match truth(&node) {
                Some(t) => (bool_lit(t), changes + 1),
                None => (node, changes),
            }
        }
        other => match truth(&other) {
            Some(t) if !is_bool_lit(&other) => (bool_lit(t), 1),
            _ => (other, 0),
        },
    }
}

/// Remove `WHERE 1 = 1`, `AND TRUE` and similar no-op predicates.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveTrivialPredicatesRule;

impl RewriteRule for RemoveTrivialPredicatesRule {
    fn name(&self) -> &str {
        "remove_trivial_predicates"
    }

    fn summary(&self) -> &str {
        "Remove always-true filters such as WHERE 1 = 1 and AND TRUE"
    }

    fn keep_sqlx_expressions(&self) -> bool {
        true
    }

    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        // the verifier does not prove UPDATE, DELETE or MERGE: keep their predicates intact
        if is_dml(statement) {
            return Ok(StatementRewrite::none());
        }
        let mut changes = 0;
        for_each_statement_query_mut(statement, &mut |query| {
            for select in body_selects_mut(&mut query.body) {
                changes += simplify_select(select);
            }
        });
        Ok(StatementRewrite::changed(changes))
    }
}

pub(crate) fn simplify_select(select: &mut Select) -> usize {
    let mut changes = 0;
    if let Some(condition) = select.where_clause.take() {
        let (condition, n) = simplify_predicate(condition);
        changes += n;
        if truth(&condition) == Some(true) {
            changes += 1;
        } else {
            select.where_clause = Some(condition);
        }
    }
    if let Some(condition) = select.having.take() {
        let (condition, n) = simplify_predicate(condition);
        changes += n;
        // HAVING without GROUP BY can make a query an aggregate
        if truth(&condition) == Some(true) && select.group_by.is_some() {
            changes += 1;
        } else {
            select.having = Some(condition);
        }
    }
    if let Some(condition) = select.qualify.take() {
        let (condition, n) = simplify_predicate(condition);
        changes += n;
        if truth(&condition) == Some(true) {
            changes += 1;
        } else {
            select.qualify = Some(condition);
        }
    }
    for constraint in join_constraints_mut(&mut select.from) {
        if let JoinConstraint::On(on) = constraint {
            // ON TRUE itself is kept: an inner join needs a condition
            let (condition, n) = simplify_predicate(std::mem::replace(on, bool_lit(true)));
            changes += n;
            *on = condition;
        }
    }
    changes
}

// ------------------------------------------------------------------ parentheses

/// An expression whose rendering cannot be split by a neighbouring operator.
pub(crate) fn self_delimited(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_)
        | Expr::Nested(_)
        | Expr::Function(_)
        | Expr::Case { .. }
        | Expr::Cast { .. }
        | Expr::Extract { .. }
        | Expr::Struct { .. }
        | Expr::Tuple(_)
        | Expr::Array { .. }
        | Expr::ArraySubquery(_)
        | Expr::Exists(_)
        | Expr::FieldAccess { .. }
        | Expr::Subscript { .. } => true,
        Expr::Literal(Literal::Interval(_)) => false,
        Expr::Literal(_) => true,
        _ => false,
    }
}

fn binds_tighter_than_connectives(expr: &Expr) -> bool {
    match expr {
        Expr::BinaryOp { op, .. } => is_comparison(*op),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            ..
        }
        | Expr::IsNull { .. }
        | Expr::IsBool { .. }
        | Expr::IsDistinctFrom { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::InUnnest { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::LikeQuantified { .. } => true,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parent {
    /// The whole condition of `WHERE`, `HAVING`, `QUALIFY` or `ON`.
    Clause,
    /// `(expr) AS name`
    Alias,
    /// An unaliased select item: BigQuery names the column after the expression.
    Projection,
    And,
    Or,
    /// `(x).f`, `(x)[i]`
    Postfix,
    Nested,
    Other,
}

fn redundant(inner: &Expr, parent: Parent) -> bool {
    if matches!(inner, Expr::Subquery(_)) {
        return false;
    }
    match parent {
        Parent::Projection => false,
        Parent::Postfix => matches!(inner, Expr::Nested(_)),
        Parent::Nested => true,
        _ if matches!(inner, Expr::Nested(_)) => true,
        Parent::Clause | Parent::Alias => true,
        Parent::And | Parent::Or => {
            let same = matches!(
                (inner, parent),
                (
                    Expr::BinaryOp {
                        op: BinaryOperator::And,
                        ..
                    },
                    Parent::And
                ) | (
                    Expr::BinaryOp {
                        op: BinaryOperator::Or,
                        ..
                    },
                    Parent::Or
                )
            );
            same || binds_tighter_than_connectives(inner) || self_delimited(inner)
        }
        Parent::Other => self_delimited(inner),
    }
}

/// Remove redundant parentheses inside `expr` (innermost first) and around it, given where it
/// sits. Returns the number removed.
fn strip_parens(expr: &mut Expr, parent: Parent) -> usize {
    let mut count = 0;
    match &mut *expr {
        Expr::Nested(inner) => count += strip_parens(inner, Parent::Nested),
        Expr::BinaryOp {
            left,
            op: op @ (BinaryOperator::And | BinaryOperator::Or),
            right,
        } => {
            let kind = if *op == BinaryOperator::And {
                Parent::And
            } else {
                Parent::Or
            };
            count += strip_parens(left, kind);
            count += strip_parens(right, kind);
        }
        Expr::FieldAccess { expr: e, .. } => count += strip_parens(e, Parent::Postfix),
        Expr::Subscript { expr: e, index, .. } => {
            count += strip_parens(e, Parent::Postfix);
            count += strip_parens(index, Parent::Other);
        }
        Expr::Function(function) => count += strip_function(function),
        other => {
            for child in expr_children_mut(other) {
                count += strip_parens(child, Parent::Other);
            }
        }
    }
    if let Expr::Nested(inner) = expr {
        if redundant(inner, parent) {
            let inner = std::mem::replace(&mut **inner, Expr::null());
            *expr = inner;
            count += 1;
        }
    }
    reassociate(expr);
    count
}

fn strip_function(function: &mut Function) -> usize {
    let mut count = 0;
    for arg in &mut function.args {
        if let FunctionArg::Expr(e) = arg {
            count += strip_parens(e, Parent::Other);
        }
    }
    for o in &mut function.order_by {
        count += strip_parens(&mut o.expr, Parent::Other);
    }
    if let Some(WindowType::Spec(spec)) = &mut function.over {
        for e in &mut spec.partition_by {
            count += strip_parens(e, Parent::Other);
        }
        for o in &mut spec.order_by {
            count += strip_parens(&mut o.expr, Parent::Other);
        }
    }
    count
}

/// `a AND (b AND c)` with its parentheses removed is `(a AND b) AND c`: rotate a right-nested
/// chain of the same connective to the left, as the parser reads it.
fn reassociate(expr: &mut Expr) {
    loop {
        let Expr::BinaryOp { op, right, .. } = expr else {
            return;
        };
        let op = *op;
        if !matches!(op, BinaryOperator::And | BinaryOperator::Or) {
            return;
        }
        let rotate = matches!(right.as_ref(), Expr::BinaryOp { op: inner, .. } if *inner == op);
        if !rotate {
            return;
        }
        let Expr::BinaryOp { left, right, .. } = std::mem::replace(expr, Expr::null()) else {
            unreachable!("checked above");
        };
        let Expr::BinaryOp {
            left: middle,
            right: last,
            ..
        } = *right
        else {
            unreachable!("checked above");
        };
        let mut head = Expr::BinaryOp {
            left,
            op,
            right: middle,
        };
        reassociate(&mut head);
        *expr = Expr::BinaryOp {
            left: Box::new(head),
            op,
            right: last,
        };
    }
}

pub(crate) fn strip_query_parens(query: &mut Query) -> usize {
    let mut count = 0;
    for select in body_selects_mut(&mut query.body) {
        for item in &mut select.projection {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let parent = if alias.is_some() {
                        Parent::Alias
                    } else {
                        Parent::Projection
                    };
                    count += strip_parens(expr, parent);
                }
                SelectItem::Wildcard(o) | SelectItem::QualifiedWildcard { options: o, .. } => {
                    for r in &mut o.replace {
                        count += strip_parens(&mut r.expr, Parent::Alias);
                    }
                }
            }
        }
        for e in select
            .where_clause
            .iter_mut()
            .chain(select.having.iter_mut())
            .chain(select.qualify.iter_mut())
        {
            count += strip_parens(e, Parent::Clause);
        }
        for constraint in join_constraints_mut(&mut select.from) {
            if let JoinConstraint::On(e) = constraint {
                count += strip_parens(e, Parent::Clause);
            }
        }
        if let Some(GroupBy::Items(items)) = &mut select.group_by {
            for item in items {
                if let GroupByItem::Expr(e) = item {
                    count += strip_parens(e, Parent::Other);
                }
            }
        }
    }
    for o in &mut query.order_by {
        count += strip_parens(&mut o.expr, Parent::Other);
    }
    count
}

/// Remove parentheses that cannot change how an expression parses.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveRedundantParenthesesRule;

impl RewriteRule for RemoveRedundantParenthesesRule {
    fn name(&self) -> &str {
        "remove_redundant_parentheses"
    }

    fn summary(&self) -> &str {
        "Remove parentheses that do not change how an expression parses"
    }

    fn keep_sqlx_expressions(&self) -> bool {
        true
    }

    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        if is_dml(statement) {
            return Ok(StatementRewrite::none());
        }
        let mut changes = 0;
        for_each_statement_query_mut(statement, &mut |query| {
            changes += strip_query_parens(query);
        });
        Ok(StatementRewrite::changed(changes))
    }
}

// ------------------------------------------------------------------ CTE tidying

/// Whether CTE rewrites are safe on a statement's root `WITH`.
fn root_ctes_ok(statement: &Statement) -> bool {
    let Some(query) = statement_query(statement) else {
        return false;
    };
    let Some(with) = &query.with else {
        return false;
    };
    if with.recursive || with.ctes.is_empty() || has_nested_with(query) {
        return false;
    }
    if !cte_dependency_errors(statement).is_empty() {
        return false;
    }
    let names: Vec<String> = with.ctes.iter().map(|c| c.name.value.clone()).collect();
    let lowered: BTreeSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    if lowered.len() != names.len() {
        return false;
    }
    let exact: BTreeSet<&String> = names.iter().collect();
    for (name, _, _) in collect_refs(query) {
        if let Some(part) = one_part(&name) {
            if lowered.contains(&part.to_lowercase()) && !exact.contains(&part) {
                return false; // a reference differing only in case
            }
        }
    }
    true
}

/// The alias or name a FROM item is known by.
pub(crate) fn factor_name(factor: &TableFactor) -> Option<String> {
    if let Some(alias) = factor.alias() {
        return Some(alias.value.clone());
    }
    match factor {
        TableFactor::Table { name, .. } => Some(name.base_name()),
        _ => None,
    }
}

/// Text identifying a CTE body, or `None` when merging it would be unsafe.
fn body_key(
    query: &Query,
    index: usize,
    names: &BTreeSet<String>,
    defined_before: &BTreeSet<String>,
) -> Option<String> {
    let body = &query.with.as_ref()?.ctes[index].query;
    if query_is_volatile(body) {
        return None;
    }
    let scan = kumosql_prover::volatile::scan_query(body);
    if body.limit.is_some()
        || scan.inner_limits > 0
        || body
            .pipes
            .iter()
            .any(|p| matches!(p, PipeOperator::Limit(_)))
    {
        return None;
    }
    for (name, _, ctx) in collect_refs(query) {
        if ctx.root_cte != Some(index) {
            continue;
        }
        if let Some(part) = one_part(&name) {
            if names.contains(&part) && !defined_before.contains(&part) {
                return None;
            }
        }
    }
    Some(kumosql_sql::printer::query_to_sql_compact(body))
}

/// Whether renaming references to `old` as `new` would repeat a name in one FROM clause:
/// `FROM a CROSS JOIN b` would become `FROM a CROSS JOIN a AS b`, and a one-part name that
/// repeats a range variable can read as a correlated path.
fn range_variable_collision(query: &Query, old: &str, new: &str) -> bool {
    let mut copy = query.clone();
    let mut collision = false;
    crate::ast_util::for_each_query_mut(&mut copy, &mut |q| {
        for select in body_selects_mut(&mut q.body) {
            let mut items: Vec<&TableFactor> = Vec::new();
            for t in &select.from {
                items.push(&t.relation);
                items.extend(t.joins.iter().map(|j| &j.relation));
            }
            let refers = |f: &TableFactor| match f {
                TableFactor::Table { name, .. } => one_part(name).as_deref() == Some(old),
                _ => false,
            };
            for (i, item) in items.iter().enumerate() {
                if !refers(item) {
                    continue;
                }
                for (j, other) in items.iter().enumerate() {
                    if i != j && factor_name(other).is_some_and(|n| n.eq_ignore_ascii_case(new)) {
                        collision = true;
                    }
                }
            }
        }
    });
    collision
}

/// Point references to a duplicate CTE at the first identical one.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeduplicateCtesRule;

impl RewriteRule for DeduplicateCtesRule {
    fn name(&self) -> &str {
        "deduplicate_ctes"
    }

    fn summary(&self) -> &str {
        "Merge root CTEs whose bodies are identical"
    }

    fn keep_sqlx_expressions(&self) -> bool {
        true
    }

    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        if !root_ctes_ok(statement) {
            return Ok(StatementRewrite::none());
        }
        let query = statement_query_mut(statement).ok_or("no query")?;
        let mut merged = 0;
        while let Some(w) = &query.with {
            let ctes: Vec<String> = w.ctes.iter().map(|c| c.name.value.clone()).collect();
            let names: BTreeSet<String> = ctes.iter().cloned().collect();
            let mut seen: BTreeMap<String, usize> = BTreeMap::new();
            let mut defined: BTreeSet<String> = BTreeSet::new();
            let mut duplicate: Option<(usize, usize)> = None;
            for (index, name) in ctes.iter().enumerate() {
                if let Some(key) = body_key(query, index, &names, &defined) {
                    match seen.get(&key) {
                        None => {
                            seen.insert(key, index);
                        }
                        Some(&first) => {
                            if !range_variable_collision(query, name, &ctes[first]) {
                                duplicate = Some((first, index));
                                break;
                            }
                        }
                    }
                }
                defined.insert(name.clone());
            }
            let Some((keep, drop)) = duplicate else {
                break;
            };
            let with = query.with.as_ref().ok_or("no WITH")?;
            let keep_ident = with.ctes[keep].name.clone();
            let drop_name = with.ctes[drop].name.value.clone();
            walk_refs_mut(query, &mut |factor, _ctx| {
                if let TableFactor::Table { name, alias, .. } = factor {
                    if one_part(name).as_deref() == Some(drop_name.as_str()) {
                        if alias.is_none() {
                            // keep the range-variable name so qualifiers still match
                            *alias = Some(Ident::new(drop_name.clone()));
                        }
                        *name = ObjectName(vec![keep_ident.clone()]);
                    }
                }
            });
            if let Some(with) = &mut query.with {
                with.ctes.remove(drop);
            }
            merged += 1;
        }
        Ok(StatementRewrite::changed(merged))
    }
}

/// Remove root CTEs that no query or other CTE references.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveUnusedCtesRule;

impl RewriteRule for RemoveUnusedCtesRule {
    fn name(&self) -> &str {
        "remove_unused_ctes"
    }

    fn summary(&self) -> &str {
        "Remove root CTEs that are never referenced"
    }

    fn keep_sqlx_expressions(&self) -> bool {
        true
    }

    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        if !root_ctes_ok(statement) {
            return Ok(StatementRewrite::none());
        }
        let query = statement_query_mut(statement).ok_or("no query")?;
        let mut removed = 0;
        while let Some(with) = &query.with {
            let refs = collect_refs(query);
            let unused: Vec<usize> = with
                .ctes
                .iter()
                .enumerate()
                .filter(|(index, cte)| {
                    let used = refs.iter().any(|(name, _, ctx)| {
                        ctx.root_cte != Some(*index)
                            && one_part(name).as_deref() == Some(cte.name.value.as_str())
                    });
                    !used && !named_as_value(query, &cte.name.value, Some(*index))
                })
                .map(|(i, _)| i)
                .collect();
            if unused.is_empty() {
                break;
            }
            if let Some(with) = &mut query.with {
                for index in unused.into_iter().rev() {
                    with.ctes.remove(index);
                    removed += 1;
                }
            }
        }
        if removed > 0 && query.with.as_ref().is_some_and(|w| w.ctes.is_empty()) {
            query.with = None;
        }
        Ok(StatementRewrite::changed(removed))
    }
}

// ------------------------------------------------------------------ redundant DISTINCT

fn plain_column(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Identifier(i) => Some(vec![i.value.clone()]),
        Expr::CompoundIdentifier(parts) => Some(parts.iter().map(|p| p.value.clone()).collect()),
        _ => None,
    }
}

fn column_text(parts: &[String]) -> String {
    parts.join(".").to_lowercase()
}

/// Whether `SELECT DISTINCT` sits on a plain `GROUP BY` whose keys are all projected.
///
/// Rows of a grouped query are already unique on the grouping keys, and DISTINCT and GROUP BY use
/// the same equality (NULLs compare equal), so when every key is projected unchanged DISTINCT
/// removes nothing. Expression or ordinal keys, `ROLLUP`, `CUBE`, `GROUPING SETS`, `GROUP BY ALL`,
/// a key that is not projected, or an alias that could change how a key resolves are treated as
/// not redundant.
pub fn distinct_is_redundant(select: &Select) -> bool {
    if !select.distinct || select.select_as.is_some() {
        return false;
    }
    let Some(GroupBy::Items(items)) = &select.group_by else {
        return false;
    };
    if items.is_empty() {
        return false;
    }
    let mut keys = Vec::new();
    for item in items {
        let GroupByItem::Expr(e) = item else {
            return false;
        };
        let Some(parts) = plain_column(e) else {
            return false;
        };
        keys.push(parts);
    }
    let key_names: BTreeSet<String> = keys
        .iter()
        .filter_map(|k| k.last())
        .map(|n| n.to_lowercase())
        .collect();
    let mut projected: BTreeSet<String> = BTreeSet::new();
    for item in &select.projection {
        let SelectItem::Expr { expr, alias } = item else {
            continue;
        };
        let column = plain_column(expr);
        if let Some(c) = &column {
            projected.insert(column_text(c));
        }
        if let Some(alias) = alias {
            let lower = alias.value.to_lowercase();
            if key_names.contains(&lower) {
                let same = column
                    .as_ref()
                    .and_then(|c| c.last())
                    .is_some_and(|n| n.to_lowercase() == lower);
                if !same {
                    return false;
                }
            }
        }
    }
    keys.iter().all(|k| projected.contains(&column_text(k)))
}

/// Remove `DISTINCT` where a `GROUP BY` on the projected keys already dedupes.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveRedundantDistinctRule;

impl RewriteRule for RemoveRedundantDistinctRule {
    fn name(&self) -> &str {
        "remove_redundant_distinct"
    }

    fn summary(&self) -> &str {
        "Remove DISTINCT when grouping columns are all projected"
    }

    fn rewrite_statement(
        &self,
        statement: &mut Statement,
        _index: usize,
    ) -> Result<StatementRewrite, String> {
        if is_dml(statement) {
            return Ok(StatementRewrite::none());
        }
        let mut changes = 0;
        for_each_statement_query_mut(statement, &mut |query| {
            for select in body_selects_mut(&mut query.body) {
                if distinct_is_redundant(select) {
                    select.distinct = false;
                    changes += 1;
                }
            }
        });
        Ok(StatementRewrite::changed(changes))
    }
}

/// A cost rule's catalog entry: when it is safe, what a reviewer needs, and its measured outcome
/// (unknown until measured on real jobs).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CostRuleSpec {
    pub id: &'static str,
    pub name: &'static str,
    /// `shipped` or `not_implemented`.
    pub state: &'static str,
    pub safe_when: &'static str,
    /// `proven` or `review`.
    pub requires: &'static str,
}

/// The cost rules: the one shipped and the ones planned, so the scope is visible without being
/// claimed.
pub fn cost_rule_catalog() -> Vec<CostRuleSpec> {
    vec![
        CostRuleSpec {
            id: "remove_redundant_distinct",
            name: "Remove redundant DISTINCT",
            state: "shipped",
            safe_when: "SELECT DISTINCT over a plain GROUP BY on columns, with every grouping column projected unchanged; no ROLLUP, CUBE, GROUPING SETS, expression or ordinal keys.",
            requires: "proven",
        },
        CostRuleSpec {
            id: "drop_unused_cte_columns",
            name: "Drop unused CTE columns",
            state: "not_implemented",
            safe_when: "The CTE has one reference and the column is never read downstream.",
            requires: "proven",
        },
        CostRuleSpec {
            id: "partition_filter_pushdown",
            name: "Partition filter pushdown",
            state: "not_implemented",
            safe_when: "The filter is on the partition column and is not moved past a boundary that changes rows.",
            requires: "review",
        },
        CostRuleSpec {
            id: "select_star_to_columns",
            name: "Replace SELECT * with used columns",
            state: "not_implemented",
            safe_when: "The table schema is known and no consumer depends on the dropped columns.",
            requires: "review",
        },
    ]
}

impl CostRuleSpec {
    /// The catalog's JSON shape (`outcome` stays "Not yet measured" until a measurement exists).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "state": self.state,
            "safe_when": self.safe_when,
            "requires": self.requires,
            "outcome": "Not yet measured",
            "measured_outcome": null,
        })
    }
}
