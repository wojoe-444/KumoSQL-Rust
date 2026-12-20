//! Filters on grouping keys, and grouping keys fixed by an equality.
//!
//! * **Filter below the grouping.** `SELECT k, s FROM (SELECT k, SUM(v) AS s FROM t GROUP BY k)
//!   AS d WHERE d.k = 1` is `SELECT k, SUM(v) AS s FROM t WHERE k = 1 GROUP BY k`. An outer
//!   conjunct that reads only output columns that are grouping keys is evaluated on a group's key,
//!   and every row of the group has that key value, so the rows it keeps are the rows of the
//!   groups it keeps. *Side conditions:* the keys are plain `GROUP BY` expressions (no `ROLLUP`,
//!   `CUBE`, grouping sets or `GROUP BY ALL`), the derived table has no `DISTINCT`, window,
//!   `QUALIFY`, `ORDER BY` or `LIMIT`, the conjunct has no subquery, aggregate, window or
//!   non-deterministic call and reads nothing but `d.<key column>`, and every key it reads
//!   compares by value identity (no `FLOAT64`, whose `0.0` and `-0.0` form one group with two
//!   observable values; no non-binary collation). A key whose declared type is exact records that
//!   type as a premise; an undeclared one records the exact-value premise, which keeps the proof
//!   conditional.
//! * **Pinned key dropped.** `WHERE k = 'X' ... GROUP BY a, k` groups by `a` alone when `k` is
//!   never read outside aggregates: every row that survives the filter has `k = 'X'`, so `k` does
//!   not split a group. *Side conditions:* the key is a bare column compared with `=` to a non-NULL
//!   `INT64`, `STRING` or `BOOL` literal in a top-level conjunct of `WHERE` (`k IS NULL` and `k IN
//!   (...)` pin nothing), the select has plain keys only, at least one other key remains (grouping
//!   by no key reads an empty input as one row, grouping by a key as none), the key is not read
//!   outside aggregate arguments, and it compares by value identity.
//! * **Pruned pinned key.** The first rule leaves `k` projected by the derived table. A pinned key
//!   column that the reading query never names is dropped from the derived table's output, which
//!   lets the second rule fire. A plain column cannot raise an error, so dropping it is safe.

use super::*;
use crate::schema::key_comparison;
use crate::util::{children, contains_subquery};

/// Functions whose result is an exact type (a string, date or integer) when their input is.
const EXACT_KEY_FUNCTIONS: &[&str] = &[
    "DATE",
    "DATE_TRUNC",
    "DATETIME_TRUNC",
    "TIMESTAMP_TRUNC",
    "UPPER",
    "LOWER",
    "TRIM",
    "SUBSTR",
    "CONCAT",
    "LENGTH",
    "FORMAT_DATE",
    "FORMAT_TIMESTAMP",
];

/// The plain `GROUP BY` expressions of a select, or `None` for `ALL`, `ROLLUP`, `CUBE`, grouping
/// sets, the empty set and a missing or empty `GROUP BY`.
fn plain_keys(s: &Select) -> Option<Vec<Expr>> {
    let Some(GroupBy::Items(items)) = &s.group_by else {
        return None;
    };
    let keys: Option<Vec<Expr>> = items
        .iter()
        .map(|i| match i {
            GroupByItem::Expr(e) => Some(e.unnested().clone()),
            _ => None,
        })
        .collect();
    keys.filter(|k| !k.is_empty())
}

/// A select whose grouping the rules may reason about: plain keys and nothing that reads the
/// grouped rows through a window, `DISTINCT` or `QUALIFY`.
fn simple_grouping(s: &Select) -> bool {
    s.select_as.is_none()
        && !s.distinct
        && s.qualify.is_none()
        && s.window.is_empty()
        && plain_keys(s).is_some()
        && s.projection.iter().all(|i| match i {
            SelectItem::Expr { expr, .. } => !contains_window(expr) && !contains_subquery(expr),
            _ => false,
        })
        && s.having
            .as_ref()
            .is_none_or(|h| !contains_window(h) && !contains_subquery(h))
}

/// Whether `e` reads `key` anywhere but inside an aggregate call.
fn reads_outside_aggregates(e: &Expr, key: &Expr) -> bool {
    if e.unnested() == key {
        return true;
    }
    if let Expr::Function(f) = e {
        if crate::volatile::is_aggregate_call(f) {
            return false;
        }
    }
    children(e)
        .into_iter()
        .any(|c| reads_outside_aggregates(c, key))
}

/// A literal that `=` identifies exactly: an integer, string or boolean.
fn exact_literal(e: &Expr) -> bool {
    matches!(
        e.unnested(),
        Expr::Literal(Literal::Int(_) | Literal::String(_) | Literal::Bool(_))
    )
}

impl Canon<'_> {
    /// How a grouping key compares: the premise to record, or `None` when grouping may merge
    /// distinct values (`FLOAT64`, a non-binary collation) or the key is an expression of
    /// unknown type.
    pub(super) fn key_premise(&self, key: &Expr) -> Option<String> {
        let key = key.unnested();
        if let Some(parts) = column_parts(key).filter(|p| p.len() == 2) {
            if let Some((table_key, table)) = self.table_of(&parts[0]) {
                let label = format!("{table_key}.{}", parts[1]);
                return match key_comparison(&label, table.type_of(&parts[1])) {
                    KeyComparison::Exact(p) | KeyComparison::Assumed(p) => Some(p),
                    KeyComparison::Inexact => None,
                };
            }
            let label = match self.aliases.get(&parts[0]).and_then(|a| a.table.clone()) {
                Some(table) => format!("{table}.{}", parts[1]),
                None => expr_to_sql(key),
            };
            return match key_comparison(&label, None) {
                KeyComparison::Assumed(p) => Some(p),
                _ => None,
            };
        }
        match key {
            Expr::Function(f)
                if EXACT_KEY_FUNCTIONS.contains(&f.upper_name().as_str())
                    && !contains_subquery(key) =>
            {
                match key_comparison(&expr_to_sql(key), None) {
                    KeyComparison::Assumed(p) => Some(p),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The declared type of a bare key column is compatible with the literal that pins it.
    fn literal_fits(&self, key: &Expr, lit: &Expr) -> bool {
        let Some(parts) = column_parts(key.unnested()).filter(|p| p.len() == 2) else {
            return false;
        };
        let Some((_, table)) = self.table_of(&parts[0]) else {
            return true;
        };
        let Some(declared) = table.type_of(&parts[1]) else {
            return true;
        };
        let (ty, _) = crate::schema::split_collation(declared);
        let ty = ty.to_ascii_uppercase();
        let base = ty.split(['(', '<', ' ']).next().unwrap_or("");
        let literal = lit.unnested();
        match base {
            "INT64" | "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "BYTEINT" => {
                matches!(literal, Expr::Literal(Literal::Int(_)))
            }
            "STRING" => matches!(literal, Expr::Literal(Literal::String(_))),
            "BOOL" | "BOOLEAN" => matches!(literal, Expr::Literal(Literal::Bool(_))),
            _ => false,
        }
    }

    /// All the rules, for a select and the derived table it reads.
    pub(super) fn group_key_rules(
        &mut self,
        s: &mut Select,
        order_by: &[OrderByExpr],
    ) -> CResult<()> {
        self.filter_below_grouping(s, order_by)?;
        self.drop_pinned_keys(s, order_by);
        Ok(())
    }

    /// The conjuncts `col = literal` of `WHERE` that pin a grouping key, in order.
    fn pins(&self, s: &Select, keys: &[Expr]) -> Vec<(Expr, String)> {
        let Some(w) = &s.where_clause else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for c in split_conjuncts(w) {
            let Expr::BinaryOp {
                left,
                op: BinaryOperator::Eq,
                right,
            } = c.unnested()
            else {
                continue;
            };
            let (key, lit) = if exact_literal(right) {
                (left.unnested(), right.unnested())
            } else if exact_literal(left) {
                (right.unnested(), left.unnested())
            } else {
                continue;
            };
            if column_parts(key).is_none_or(|p| p.len() != 2)
                || !keys.contains(key)
                || !self.literal_fits(key, lit)
            {
                continue;
            }
            if let Some(premise) = self.key_premise(key) {
                out.push((key.clone(), premise));
            }
        }
        out
    }

    /// Rule 2: drop grouping keys fixed by `WHERE key = literal`.
    pub(super) fn drop_pinned_keys(&mut self, s: &mut Select, order_by: &[OrderByExpr]) {
        if !simple_grouping(s) {
            return;
        }
        let Some(mut keys) = plain_keys(s) else {
            return;
        };
        for (key, premise) in self.pins(s, &keys.clone()) {
            // grouping by no key at all reads an empty input as one row
            if keys.len() < 2 || !keys.contains(&key) {
                continue;
            }
            let others_read_it = keys
                .iter()
                .filter(|k| **k != key)
                .any(|k| reads_outside_aggregates(k, &key));
            let projected = s.projection.iter().any(|i| match i {
                SelectItem::Expr { expr, .. } => reads_outside_aggregates(expr, &key),
                _ => true,
            });
            let having = s
                .having
                .as_ref()
                .is_some_and(|h| reads_outside_aggregates(h, &key));
            let ordered = order_by
                .iter()
                .any(|o| contains_subquery(&o.expr) || reads_outside_aggregates(&o.expr, &key));
            if others_read_it || projected || having || ordered {
                continue;
            }
            keys.retain(|k| *k != key);
            self.assume(premise);
            self.step("grouping key fixed by an equality to a literal dropped");
        }
        if let Some(GroupBy::Items(items)) = &mut s.group_by {
            *items = keys.into_iter().map(GroupByItem::Expr).collect();
        }
    }

    /// Rules 1 and 3: move outer conjuncts that read only grouping keys into the derived table,
    /// then prune and drop the keys they pin.
    fn filter_below_grouping(&mut self, s: &mut Select, order_by: &[OrderByExpr]) -> CResult<()> {
        if s.from.len() != 1 || !s.from[0].joins.is_empty() {
            return Ok(());
        }
        let TableFactor::Derived {
            subquery,
            alias: Some(alias),
            sample: None,
        } = &s.from[0].relation
        else {
            return Ok(());
        };
        let alias = alias.value.clone();
        if subquery.with.is_some()
            || !subquery.order_by.is_empty()
            || subquery.limit.is_some()
            || !subquery.pipes.is_empty()
        {
            return Ok(());
        }
        let SetExpr::Select(inner) = &subquery.body else {
            return Ok(());
        };
        if !simple_grouping(inner) || inner.from.is_empty() {
            return Ok(());
        }
        let mut inner = (**inner).clone();
        let keys = plain_keys(&inner).expect("checked by simple_grouping");
        // the outer select must read the derived table by name and nothing else (no star)
        if s.projection
            .iter()
            .any(|i| !matches!(i, SelectItem::Expr { expr, .. } if !contains_subquery(expr)))
            || s.having.as_ref().is_some_and(contains_subquery)
            || s.qualify.as_ref().is_some_and(contains_subquery)
            || order_by.iter().any(|o| contains_subquery(&o.expr))
        {
            return Ok(());
        }
        // output column name -> the grouping key it is, when it is one
        let mut key_columns: HashMap<String, Expr> = HashMap::new();
        for item in &inner.projection {
            if let SelectItem::Expr {
                expr,
                alias: Some(a),
            } = item
            {
                if keys.contains(expr.unnested()) {
                    key_columns.insert(a.value.clone(), expr.unnested().clone());
                }
            }
        }
        let mut moved: Vec<Expr> = Vec::new();
        let mut kept: Vec<Expr> = Vec::new();
        let mut premises: Vec<String> = Vec::new();
        if let Some(w) = &s.where_clause {
            for c in split_conjuncts(w) {
                match self.key_only_conjunct(&c, &alias, &key_columns) {
                    Some((rewritten, p)) => {
                        moved.push(rewritten);
                        premises.extend(p);
                    }
                    None => kept.push(c),
                }
            }
        }
        let mut changed = false;
        if !moved.is_empty() {
            let mut conds: Vec<Expr> = inner.where_clause.take().into_iter().collect();
            conds.extend(moved);
            inner.where_clause = and_all(conds).map(|e| self.norm_expr(e)).transpose()?;
            s.where_clause = and_all(kept);
            for p in premises {
                self.assume(p);
            }
            self.step("filter on grouping keys moved below the grouping");
            changed = true;
        }
        // a pinned key column the outer select never names leaves the derived table
        let mut used: HashSet<String> = HashSet::new();
        let opaque = std::cell::Cell::new(false);
        let mut read = |e: &Expr| {
            visit_shallow(e, &mut |x| match x {
                Expr::CompoundIdentifier(p) if p.len() >= 2 && p[0].value == alias => {
                    used.insert(p[1].value.clone());
                }
                Expr::Identifier(id) if id.value == alias => opaque.set(true),
                _ => {}
            });
        };
        for item in &s.projection {
            if let SelectItem::Expr { expr, .. } = item {
                read(expr);
            }
        }
        for e in s
            .where_clause
            .iter()
            .chain(s.having.iter())
            .chain(s.qualify.iter())
        {
            read(e);
        }
        if let Some(GroupBy::Items(items)) = &s.group_by {
            for item in items {
                match item {
                    GroupByItem::Expr(e) => read(e),
                    GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                        es.iter().for_each(&mut read)
                    }
                    _ => opaque.set(true),
                }
            }
        }
        for o in order_by {
            read(&o.expr);
        }
        if !opaque.get() {
            let pinned: Vec<Expr> = self
                .pins(&inner, &keys)
                .into_iter()
                .map(|(k, _)| k)
                .collect();
            let before = inner.projection.len();
            inner.projection.retain(|i| match i {
                SelectItem::Expr {
                    expr,
                    alias: Some(a),
                } => !(pinned.contains(expr.unnested()) && !used.contains(&a.value)),
                _ => true,
            });
            if inner.projection.len() != before {
                self.step("pinned grouping key the reading query never names pruned");
                changed = true;
            }
        }
        if changed {
            self.drop_pinned_keys(&mut inner, &[]);
            if let TableFactor::Derived { subquery, .. } = &mut s.from[0].relation {
                subquery.body = SetExpr::Select(Box::new(inner));
            }
        }
        Ok(())
    }

    /// `conjunct` rewritten over the derived table's grouping keys, and the premises for them,
    /// when it reads only key columns of `alias` and is deterministic.
    fn key_only_conjunct(
        &self,
        conjunct: &Expr,
        alias: &str,
        key_columns: &HashMap<String, Expr>,
    ) -> Option<(Expr, Vec<String>)> {
        if contains_subquery(conjunct) || contains_aggregate(conjunct) || contains_window(conjunct)
        {
            return None;
        }
        let found = crate::volatile::scan_expr(conjunct);
        if !found.per_row.is_empty()
            || !found.approximate.is_empty()
            || !found.order_dependent.is_empty()
            || !found.routines.is_empty()
            || !found.system.is_empty()
            || !found.positional_windows.is_empty()
            || !found.row_frames.is_empty()
            || found.sampling
        {
            return None;
        }
        let mut reads = 0usize;
        let mut ok = true;
        let mut premises = Vec::new();
        visit_shallow(conjunct, &mut |x| match x {
            Expr::CompoundIdentifier(p)
                if p.len() == 2 && p[0].value == alias && key_columns.contains_key(&p[1].value) =>
            {
                reads += 1;
                match self.key_premise(&key_columns[&p[1].value]) {
                    Some(premise) => premises.push(premise),
                    None => ok = false,
                }
            }
            // any other column (correlated, unresolved, a non-key output, a struct field)
            Expr::CompoundIdentifier(_) | Expr::Identifier(_) => ok = false,
            _ => {}
        });
        if !ok || reads == 0 {
            return None;
        }
        let mut rewritten = conjunct.clone();
        walk_expr_mut(&mut rewritten, false, &mut |x| {
            if let Expr::CompoundIdentifier(p) = x {
                if p.len() == 2 && p[0].value == alias {
                    if let Some(key) = key_columns.get(&p[1].value) {
                        *x = key.clone();
                    }
                }
            }
        });
        Some((rewritten, premises))
    }
}

#[cfg(test)]
mod tests {
    use crate::canonical::{canonicalize_sql, CanonOptions};
    use crate::schema::{ProverSchema, TableSchema};

    const MOVED: &str = "filter on grouping keys moved below the grouping";
    const DROPPED: &str = "grouping key fixed by an equality to a literal dropped";

    fn schema() -> ProverSchema {
        ProverSchema::new()
            .with_table(
                "t",
                TableSchema::new(["k1", "k2", "v", "f"]).with_types([
                    ("k1", "INT64"),
                    ("k2", "STRING"),
                    ("v", "INT64"),
                    ("f", "FLOAT64"),
                ]),
            )
            .with_table(
                "ci",
                TableSchema::new(["k1", "k2", "v"]).with_types([
                    ("k1", "INT64"),
                    ("k2", "STRING COLLATE 'und:ci'"),
                    ("v", "INT64"),
                ]),
            )
    }

    fn steps(sql: &str) -> Vec<String> {
        let schema = schema();
        let opts = CanonOptions {
            schema: Some(&schema),
            ..CanonOptions::default()
        };
        canonicalize_sql(sql, &opts)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .steps
    }

    fn fires(sql: &str, step: &str) {
        assert!(
            steps(sql).iter().any(|s| s == step),
            "{step} did not fire: {sql}"
        );
    }

    fn refuses(sql: &str, step: &str) {
        assert!(!steps(sql).iter().any(|s| s == step), "{step} fired: {sql}");
    }

    const CUBE: &str = "SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY k1, k2) AS d";

    #[test]
    fn the_filter_moves_and_the_pinned_key_drops() {
        fires(&format!("{CUBE} WHERE d.k2 = 'X'"), MOVED);
        fires(&format!("{CUBE} WHERE d.k2 = 'X'"), DROPPED);
        fires(
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2",
            DROPPED,
        );
    }

    #[test]
    fn a_filter_is_not_moved_when_a_side_condition_fails() {
        // an aggregate, a non-key output, a subquery, a volatile call, an unknown column
        refuses(&format!("{CUBE} WHERE d.s > 1"), MOVED);
        refuses(
            &format!("{CUBE} WHERE d.s > 1 AND d.k2 = 'X' AND d.s < 0 OR d.k1 = 1"),
            MOVED,
        );
        refuses(&format!("{CUBE} WHERE d.k1 IN (SELECT v FROM t)"), MOVED);
        refuses(
            &format!("{CUBE} WHERE d.k1 > CAST(RAND() * 3 AS INT64)"),
            MOVED,
        );
        refuses(&format!("{CUBE} WHERE d.k1 > v"), MOVED);
        // FLOAT64 and non-binary collations
        let float = "SELECT k1, s FROM (SELECT k1, f, SUM(v) AS s FROM t GROUP BY k1, f) AS d";
        refuses(&format!("{float} WHERE d.f = 1"), MOVED);
        let ci = "SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM ci GROUP BY k1, k2) AS d";
        refuses(&format!("{ci} WHERE d.k2 = 'x'"), MOVED);
        // grouping sets, rollup, cube, ALL, DISTINCT, LIMIT
        // (GROUPING SETS never reach a rule: the canonicalizer refuses them)
        for g in ["ROLLUP (k1, k2)", "CUBE (k1, k2)"] {
            refuses(
                &format!("SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY {g}) AS d WHERE d.k2 = 'X'"),
                MOVED,
            );
        }
        refuses(
            "SELECT k1, s FROM (SELECT k1, k2, SUM(v) AS s FROM t GROUP BY k1, k2 ORDER BY k1 LIMIT 5) AS d WHERE d.k2 = 'X'",
            MOVED,
        );
        refuses(
            "SELECT k1, k2 FROM (SELECT DISTINCT k1, k2 FROM t) AS d WHERE d.k2 = 'X'",
            MOVED,
        );
    }

    #[test]
    fn a_key_is_not_dropped_when_a_side_condition_fails() {
        for sql in [
            // not an equality to a literal
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 IS NULL GROUP BY k1, k2",
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 IN ('X', 'Y') GROUP BY k1, k2",
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = NULL GROUP BY k1, k2",
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = k1 GROUP BY k1, k2",
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = CAST(RAND() AS STRING) GROUP BY k1, k2",
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = CAST(CURRENT_DATE() AS STRING) GROUP BY k1, k2",
            // inside a disjunction
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' OR k1 = 1 GROUP BY k1, k2",
            // the only key
            "SELECT SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k2",
            // grouping sets
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY ROLLUP (k1, k2)",
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY CUBE (k1, k2)",
            // the key is read outside an aggregate
            "SELECT k1, k2, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2",
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2 HAVING k2 = 'X'",
            "SELECT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2, UPPER(k2)",
            // types that group distinct values together, or a literal of another kind
            "SELECT k1, SUM(v) AS s FROM t WHERE f = 1 GROUP BY k1, f",
            "SELECT k1, SUM(v) AS s FROM ci WHERE k2 = 'x' GROUP BY k1, k2",
            "SELECT k2, SUM(v) AS s FROM t WHERE k1 = 1.0 GROUP BY k1, k2",
            "SELECT k2, SUM(v) AS s FROM t WHERE k1 = '1' GROUP BY k1, k2",
            // other select forms
            "SELECT DISTINCT k1, SUM(v) AS s FROM t WHERE k2 = 'X' GROUP BY k1, k2",
        ] {
            refuses(sql, DROPPED);
        }
    }
}
