//! Rewrites that rest on an inclusion between two tables (an [`InclusionFact`] or a foreign key).
//!
//! An inclusion says every in-scope child row has a matching in-scope parent row. It is a
//! *coverage* fact: it does not say the parent row is unique, and it says nothing about child
//! rows outside the child's scope, rows with a `NULL` key, or parent rows outside the parent's
//! scope. Each rule below therefore states what it needs **beyond** the inclusion, and every use
//! records the exact premises in the result's assumptions.
//!
//! * **`LEFT JOIN` to `INNER JOIN`.** `c LEFT JOIN p ON c.k = p.k [AND r]` keeps every child row.
//!   It equals the `INNER JOIN` when every child row that reaches the join has a parent row that
//!   the `ON` condition accepts. Needed: the join's equalities are *exactly* the fact's column
//!   pairs (a missing or extra equality changes which rows match); every other `ON` conjunct
//!   reads only the parent and is a conjunct of the fact's parent scope (a residual condition the
//!   scope does not imply could reject the only parent row); the child's key columns are never
//!   `NULL` (`=` matches no `NULL`); and every conjunct of the fact's child scope is a top-level
//!   `WHERE` conjunct (a child row outside the scope has no guarantee, and the `WHERE` removes it
//!   in both queries). The child must not be the null-supplied side of an outer join. The
//!   multiplicity does not matter: matched rows are the same rows in both joins.
//! * **`EXISTS` / `IN` collapse.** A top-level `WHERE` conjunct `EXISTS (SELECT 1 FROM p WHERE
//!   p.k = c.k [AND r])` or `c.k IN (SELECT p.k FROM p [WHERE r])` is `TRUE` for every child row
//!   under the same conditions, and is dropped. `NOT EXISTS` / `NOT IN` are not touched.
//! * **Bridge (spine) removal.** `FROM c, p, d WHERE c.k = p.k AND p.k = d.k` equals `FROM c, d
//!   WHERE c.k = d.k` when `p` is read nowhere else, `c.k` is included in `p.k` **and `p.k` is a
//!   declared unique key**, so each `(c, d)` pair meets exactly one `p` row. Inclusion alone
//!   would only prove the pair is met *at least once*, and a duplicated `p.k` multiplies rows.
//!   Conjuncts that read only `p` (a filter on the bridge) must be conjuncts of the fact's parent
//!   scope. Under a `SELECT DISTINCT` the uniqueness would not be needed; that is not modeled.
//!
//! Nothing here uses a fact whose scope or matching it cannot match **syntactically** (after the
//! canonicalizer's own normalization): scopes are compared conjunct by conjunct and never
//! reasoned about, so a weaker or merely related scope never stands in for the stated one.

use super::*;
use crate::inclusion;

/// What a join or sub-query needs from an inclusion.
struct Request {
    /// The child alias.
    child: String,
    /// The parent alias.
    parent: String,
    /// `(child column, parent column)` for every equality that links the two.
    pairs: Vec<(String, String)>,
    /// Further conjuncts of the join or sub-query that read only the parent.
    residual: Vec<Expr>,
    /// Conjuncts that hold for every child row the rewrite concerns (top-level `WHERE`
    /// conjuncts that are not part of the construct being rewritten).
    guard: Vec<Expr>,
}

/// The child alias, the `(child column, parent column)` equalities and the parent-only conjuncts of
/// a join condition.
type JoinShape = (String, Vec<(String, String)>, Vec<Expr>);

/// `(alias, column)` of an `alias.column` reference.
fn col_ref(e: &Expr) -> Option<(String, String)> {
    match e.unnested() {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            Some((parts[0].value.clone(), parts[1].value.to_lowercase()))
        }
        _ => None,
    }
}

/// Whether every column `e` reads belongs to `alias`, and `e` is deterministic and free of
/// sub-queries.
fn reads_only(e: &Expr, alias: &str) -> bool {
    struct V<'a> {
        alias: &'a str,
        ok: bool,
    }
    impl Visitor for V<'_> {
        fn visit_expr(&mut self, e: &Expr) {
            match e {
                Expr::Identifier(_)
                | Expr::Parameter(_)
                | Expr::Subquery(_)
                | Expr::Exists(_)
                | Expr::ArraySubquery(_)
                | Expr::InSubquery { .. } => self.ok = false,
                Expr::CompoundIdentifier(parts) if parts[0].value != self.alias => self.ok = false,
                _ => {}
            }
        }
    }
    let mut v = V { alias, ok: true };
    walk_expr(e, &mut v);
    let found = crate::volatile::scan_expr(e);
    v.ok && found.per_row.is_empty()
        && found.stable.is_empty()
        && found.routines.is_empty()
        && !contains_aggregate(e)
        && !contains_window(e)
}

/// Whether some conjunct of `guard` is `TRUE` only when `alias.column` is not NULL.
fn non_null_in(guard: &[Expr], alias: &str, column: &str) -> bool {
    let is_it = |e: &Expr| col_ref(e).is_some_and(|(a, c)| a == alias && c == column);
    guard.iter().any(|g| match g.unnested() {
        Expr::IsNull {
            expr,
            negated: true,
        } => is_it(expr),
        Expr::BinaryOp { left, op, right } if is_comparison(*op) => is_it(left) || is_it(right),
        _ => false,
    })
}

/// A parsed `scope` filter with every column qualified by `alias`, or `None` when it cannot be
/// read the way the canonicalizer reads queries.
fn qualify(e: &mut Expr, alias: &str) -> bool {
    match e {
        Expr::Identifier(id) => {
            *e = compound(alias, &id.value.to_lowercase());
            true
        }
        Expr::CompoundIdentifier(_)
        | Expr::Subquery(_)
        | Expr::Exists(_)
        | Expr::ArraySubquery(_)
        | Expr::InSubquery { .. } => false,
        other => children_mut(other)
            .into_iter()
            .all(|child| qualify(child, alias)),
    }
}

impl Canon<'_> {
    /// The conjuncts of a fact's scope filter over `alias`, normalized like a query's own.
    fn scope_conjuncts(&mut self, filter: &Option<String>, alias: &str) -> Option<Vec<Expr>> {
        let Some(text) = filter else {
            return Some(Vec::new());
        };
        let mut e = inclusion::parse_filter(text).ok()?;
        if !qualify(&mut e, alias) {
            return None;
        }
        let e = self.norm_expr(e).ok()?;
        Some(if is_true_lit(&e) {
            Vec::new()
        } else {
            split_conjuncts(&e)
        })
    }

    fn column_type(&self, alias: &str, column: &str) -> Option<String> {
        self.table_of(alias)
            .and_then(|(_, t)| t.base_type_of(column))
    }

    /// The premises under which an inclusion guarantees what `req` needs, or `None`.
    fn find_inclusion(&mut self, req: &Request) -> Option<Vec<String>> {
        let schema = self.opts.schema?;
        if req.child == req.parent {
            return None;
        }
        let (child_key, child_table) = self.table_of(&req.child)?;
        let (parent_key, _) = self.table_of(&req.parent)?;
        let wanted: HashSet<(String, String)> = req.pairs.iter().cloned().collect();
        if wanted.is_empty() {
            return None;
        }
        for cand in inclusion::candidates(schema, &child_key, &parent_key) {
            let have: HashSet<(String, String)> = cand.fact.pairs().into_iter().collect();
            if have != wanted {
                continue;
            }
            let Some(parent_scope) = self.scope_conjuncts(&cand.fact.parent_filter, &req.parent)
            else {
                continue;
            };
            if !req.residual.iter().all(|r| parent_scope.contains(r)) {
                continue;
            }
            let Some(child_scope) = self.scope_conjuncts(&cand.fact.child_filter, &req.child)
            else {
                continue;
            };
            if !child_scope.iter().all(|c| req.guard.contains(c)) {
                continue;
            }
            let mut premises = vec![cand.premise.clone()];
            let mut covered = true;
            for column in &cand.fact.child_columns {
                if non_null_in(&req.guard, &req.child, column) {
                    continue;
                }
                if child_table.is_not_null(column) {
                    premises.push(format!("{child_key}.{column} is NOT NULL (declared)"));
                    continue;
                }
                covered = false;
                break;
            }
            if covered {
                return Some(premises);
            }
        }
        None
    }

    /// `(child alias, pairs, residual conjuncts)` when `on` is a conjunction of equalities
    /// between one other alias's columns and columns of `parent` plus conjuncts over `parent`
    /// alone. Any other conjunct (a condition between two other tables, a comparison other than
    /// `=`, an equality to an expression) makes it `None`.
    fn join_shape(&self, on: &Expr, parent: &str) -> Option<JoinShape> {
        let mut child: Option<String> = None;
        let mut pairs = Vec::new();
        let mut residual = Vec::new();
        for c in split_conjuncts(on) {
            if reads_only(&c, parent) {
                residual.push(c);
                continue;
            }
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = c.unnested()
            else {
                return None;
            };
            let (l, r) = (col_ref(left)?, col_ref(right)?);
            let (x, xc, pc) = if l.0 == parent && r.0 != parent {
                (r.0, r.1, l.1)
            } else if r.0 == parent && l.0 != parent {
                (l.0, l.1, r.1)
            } else {
                return None;
            };
            if child.as_ref().is_some_and(|c| *c != x) {
                return None;
            }
            child = Some(x);
            pairs.push((xc, pc));
        }
        (!pairs.is_empty()).then(|| (child.expect("a child alias"), pairs, residual))
    }

    /// `LEFT JOIN` to `INNER JOIN` when an inclusion guarantees a match under the actual `ON`.
    pub(super) fn left_to_inner_by_inclusion(&mut self, s: &mut Select) {
        if self.opts.schema.is_none() || !self.unresolved.is_empty() {
            return;
        }
        let guard: Vec<Expr> = s
            .where_clause
            .as_ref()
            .map(split_conjuncts)
            .unwrap_or_default();
        for t in 0..s.from.len() {
            let mut preserved: Vec<String> = factor_aliases(&s.from[t].relation);
            let mut changes = Vec::new();
            for (i, j) in s.from[t].joins.iter().enumerate() {
                let right = factor_aliases(&j.relation);
                if j.kind == JoinKind::Left && right.len() == 1 && is_base(&j.relation) {
                    if let JoinConstraint::On(on) = &j.constraint {
                        if let Some((child, pairs, residual)) = self.join_shape(on, &right[0]) {
                            if preserved.contains(&child) {
                                let req = Request {
                                    child,
                                    parent: right[0].clone(),
                                    pairs,
                                    residual,
                                    guard: guard.clone(),
                                };
                                if let Some(premises) = self.find_inclusion(&req) {
                                    changes.push((i, premises));
                                }
                            }
                        }
                    }
                }
                match j.kind {
                    JoinKind::Inner | JoinKind::Cross => preserved.extend(right),
                    JoinKind::Right | JoinKind::Full => preserved.clear(),
                    JoinKind::Left => {}
                }
            }
            for (i, premises) in changes {
                s.from[t].joins[i].kind = JoinKind::Inner;
                for p in premises {
                    self.assume(p);
                }
                self.step("LEFT JOIN to INNER JOIN (an admitted inclusion guarantees a match)");
            }
        }
    }

    /// Both the sub-query rewrites and the bridge removal, on a select whose inner joins are
    /// already flattened.
    pub(super) fn inclusion_rewrites(
        &mut self,
        s: &mut Select,
        order_by: &[OrderByExpr],
    ) -> CResult<()> {
        if self.opts.schema.is_none() || !self.unresolved.is_empty() {
            return Ok(());
        }
        self.collapse_semi_joins(s)?;
        self.eliminate_bridge_joins(s, order_by)
    }

    /// The request an `EXISTS` / `IN` conjunct makes of an inclusion, when it has the shape this
    /// module reads.
    fn semi_join_request(
        &self,
        conjunct: &Expr,
        guard: Vec<Expr>,
        outer: &[String],
        null_supplied: &HashSet<String>,
    ) -> Option<Request> {
        let (subquery, probe): (&Query, Option<&Expr>) = match conjunct.unnested() {
            Expr::Exists(q) => (q, None),
            Expr::InSubquery {
                expr,
                subquery,
                negated: false,
            } => (subquery, Some(expr)),
            _ => return None,
        };
        if subquery.with.is_some()
            || !subquery.order_by.is_empty()
            || subquery.limit.is_some()
            || !subquery.pipes.is_empty()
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
            || !is_base(&inner.from[0].relation)
        {
            return None;
        }
        let parent = factor_aliases(&inner.from[0].relation).pop()?;
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut child: Option<String> = None;
        let mut set_child = |x: String| -> bool {
            if child.as_ref().is_some_and(|c| *c != x) {
                false
            } else {
                child = Some(x);
                true
            }
        };
        let projected = |item: &SelectItem| -> Option<Expr> {
            match item {
                SelectItem::Expr { expr, .. } => Some(expr.clone()),
                _ => None,
            }
        };
        match probe {
            None => {
                // a row-valued or aggregate projection could change whether a row exists
                for item in &inner.projection {
                    let e = projected(item)?;
                    if contains_aggregate(&e) || contains_window(&e) {
                        return None;
                    }
                }
            }
            Some(probe) => {
                let [item] = inner.projection.as_slice() else {
                    return None;
                };
                let (pa, pc) = col_ref(&projected(item)?)?;
                let (xa, xc) = col_ref(probe)?;
                if pa != parent || xa == parent || !set_child(xa) {
                    return None;
                }
                pairs.push((xc, pc));
            }
        }
        let mut residual = Vec::new();
        let conjuncts = inner
            .where_clause
            .as_ref()
            .map(split_conjuncts)
            .unwrap_or_default();
        for c in conjuncts {
            if reads_only(&c, &parent) {
                residual.push(c);
                continue;
            }
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = c.unnested()
            else {
                return None;
            };
            let (l, r) = (col_ref(left)?, col_ref(right)?);
            let (x, xc, pc) = if l.0 == parent && r.0 != parent {
                (r.0, r.1, l.1)
            } else if r.0 == parent && l.0 != parent {
                (l.0, l.1, r.1)
            } else {
                return None;
            };
            if !set_child(x.clone()) {
                return None;
            }
            pairs.push((xc, pc));
        }
        let child = child?;
        // the child must be a table of this select, and never filled with NULLs by an outer join
        if !outer.contains(&child) || null_supplied.contains(&child) {
            return None;
        }
        Some(Request {
            child,
            parent,
            pairs,
            residual,
            guard,
        })
    }

    /// Drop the top-level `WHERE` conjuncts `EXISTS (...)` and `x IN (...)` that an inclusion
    /// makes `TRUE` for every row that reaches them.
    fn collapse_semi_joins(&mut self, s: &mut Select) -> CResult<()> {
        let Some(where_clause) = s.where_clause.clone() else {
            return Ok(());
        };
        let conjuncts = split_conjuncts(&where_clause);
        let outer = select_aliases(s);
        let null_supplied = null_supplied(s);
        let mut kept = Vec::new();
        let mut collapsed = false;
        for (i, c) in conjuncts.iter().enumerate() {
            let guard: Vec<Expr> = conjuncts
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != i)
                .map(|(_, e)| e.clone())
                .collect();
            let premises = self
                .semi_join_request(c, guard, &outer, &null_supplied)
                .and_then(|req| self.find_inclusion(&req));
            match premises {
                Some(premises) => {
                    for p in premises {
                        self.assume(p);
                    }
                    self.step("EXISTS / IN over an admitted inclusion is TRUE and was dropped");
                    collapsed = true;
                }
                None => kept.push(c.clone()),
            }
        }
        if collapsed {
            s.where_clause = match and_all(kept) {
                Some(e) => {
                    let e = self.norm_expr(e)?;
                    (!is_true_lit(&e)).then_some(e)
                }
                None => None,
            };
        }
        Ok(())
    }

    /// Whether `alias` is read anywhere in `s` except in the FROM entry `skip`.
    fn read_outside(
        &self,
        s: &Select,
        order_by: &[OrderByExpr],
        skip: usize,
        alias: &str,
        kept_where: &[Expr],
    ) -> bool {
        let mut copy = s.clone();
        copy.from.remove(skip);
        copy.where_clause = and_all(kept_where.to_vec());
        let mut q = Query::from_select(copy);
        q.order_by = order_by.to_vec();
        let mut used = false;
        q.walk_exprs(|e| match e {
            Expr::CompoundIdentifier(parts) if parts[0].value == alias => used = true,
            Expr::Identifier(id) if id.value == alias => used = true,
            _ => {}
        });
        used
    }

    /// A plan to remove the base table at FROM entry `idx`, with the conjuncts it leaves behind.
    fn plan_bridge(
        &mut self,
        s: &Select,
        order_by: &[OrderByExpr],
        idx: usize,
    ) -> Option<(Vec<Expr>, Vec<String>)> {
        if !is_base(&s.from[idx].relation) {
            return None;
        }
        let parent = factor_aliases(&s.from[idx].relation).pop()?;
        let (parent_key, parent_table) = self.table_of(&parent)?;
        let conjuncts = s.where_clause.as_ref().map(split_conjuncts)?;
        // (parent column, other alias, other column)
        let mut eqs: Vec<(String, String, String)> = Vec::new();
        let mut residual = Vec::new();
        let mut kept = Vec::new();
        for c in &conjuncts {
            if !reads_alias(c, &parent) {
                kept.push(c.clone());
                continue;
            }
            if let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = c.unnested()
            {
                if let (Some(l), Some(r)) = (col_ref(left), col_ref(right)) {
                    if l.0 == parent && r.0 != parent {
                        eqs.push((l.1, r.0, r.1));
                        continue;
                    }
                    if r.0 == parent && l.0 != parent {
                        eqs.push((r.1, l.0, l.1));
                        continue;
                    }
                }
            }
            if reads_only(c, &parent) {
                residual.push(c.clone());
                continue;
            }
            return None;
        }
        if eqs.is_empty() || self.read_outside(s, order_by, idx, &parent, &kept) {
            return None;
        }
        let in_select = select_aliases(s);
        let mut anchors: Vec<String> = Vec::new();
        for (_, z, _) in &eqs {
            if !anchors.contains(z) && in_select.contains(z) {
                anchors.push(z.clone());
            }
        }
        for anchor in anchors {
            let pairs: Vec<(String, String)> = eqs
                .iter()
                .filter(|e| e.1 == anchor)
                .map(|e| (e.2.clone(), e.0.clone()))
                .collect();
            let req = Request {
                child: anchor.clone(),
                parent: parent.clone(),
                pairs,
                residual: residual.clone(),
                guard: kept.clone(),
            };
            let Some(mut premises) = self.find_inclusion(&req) else {
                continue;
            };
            // the parent row that matches is the only one: the pinned columns hold a unique key
            let pinned: Vec<String> = req.pairs.iter().map(|p| p.1.clone()).collect();
            let Some(key) = parent_table.key_within(&pinned) else {
                continue;
            };
            premises.push(format!(
                "({}) is unique in {parent_key} (declared key)",
                key.join(", ")
            ));
            // the other tables' equalities with the bridge become equalities with the anchor
            let mut added = Vec::new();
            let mut usable = true;
            for (pc, z, zc) in eqs.iter().filter(|e| e.1 != anchor) {
                let Some((anchor_col, _)) = req.pairs.iter().find(|p| p.1 == *pc) else {
                    usable = false;
                    break;
                };
                match (
                    self.column_type(&anchor, anchor_col),
                    self.column_type(z, zc),
                ) {
                    (Some(a), Some(b)) if a != b => {
                        usable = false;
                        break;
                    }
                    (Some(_), Some(_)) => {}
                    _ => {
                        let name = |alias: &str| {
                            self.table_of(alias)
                                .map_or_else(|| alias.to_string(), |(k, _)| k)
                        };
                        premises.push(format!(
                            "{}.{anchor_col} and {}.{zc} have the same type (not declared)",
                            name(&anchor),
                            name(z)
                        ));
                    }
                }
                added.push(Expr::binary(
                    compound(&anchor, anchor_col),
                    BinaryOperator::Eq,
                    compound(z, zc),
                ));
            }
            if !usable {
                continue;
            }
            kept.extend(added);
            return Some((kept, premises));
        }
        None
    }

    /// Remove tables that are only joined on an admitted inclusion and a unique key.
    fn eliminate_bridge_joins(&mut self, s: &mut Select, order_by: &[OrderByExpr]) -> CResult<()> {
        if s.projection
            .iter()
            .any(|i| matches!(i, SelectItem::Wildcard(_)))
        {
            return Ok(());
        }
        loop {
            if !is_flat(s) || s.from.len() < 2 {
                return Ok(());
            }
            let found = (0..s.from.len()).find_map(|idx| {
                self.plan_bridge(s, order_by, idx)
                    .map(|(kept, premises)| (idx, kept, premises))
            });
            let Some((idx, kept, premises)) = found else {
                return Ok(());
            };
            s.from.remove(idx);
            s.where_clause = match and_all(kept) {
                Some(e) => {
                    let e = self.norm_expr(e)?;
                    (!is_true_lit(&e)).then_some(e)
                }
                None => None,
            };
            for p in premises {
                self.assume(p);
            }
            self.step("join eliminated on an admitted inclusion and a unique key");
        }
    }
}
