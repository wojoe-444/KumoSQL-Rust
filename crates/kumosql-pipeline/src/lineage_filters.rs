//! The conditions that limit which rows reach each output column of a model.
//!
//! Mirrors `kumosql.lineage_filters`. Column lineage says which source columns a value is built
//! from; it does not say that rows were filtered on the way. [`extract_model_filters`] lists those
//! conditions once per traced query: every `WHERE`, `JOIN ... ON`/`USING`, `HAVING`, `QUALIFY`,
//! `EXISTS (subquery)` and `x IN (subquery)` in the select that makes the column and in every CTE,
//! derived table and set-operation branch it reads, each with the scope it was written in, the
//! source columns it reads and its *effect*:
//!
//! * `limits_rows`: rows that fail it do not reach the output (a `WHERE`, an inner join's `ON`, a
//!   filter inside an input that is inner-joined or the preserved side of an outer join);
//! * `matches_only`: it decides which rows pair up, not whether a row survives (the `ON` of an
//!   outer join, and any filter inside an input an outer join may null-extend);
//! * `excludes_rows`: filters inside the right side of `EXCEPT`;
//! * `feeds_value`: filters of a scalar subquery one column is computed with.
//!
//! Outer-join matches and scalar-subquery filters are kept apart from the row-dropping list (see
//! [`ModelFilters::row_dropping`]) but counted. Nothing is guessed: a condition with a column that
//! could not be attributed has `columns_complete = false`, and a structure that cannot be walked
//! gives `None`, which callers report as unknown rather than "no filters".

use std::collections::{BTreeMap, BTreeSet, HashSet};

use kumosql_sql::ast::JoinKind;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::lineage::{FilterNode, NodeId, TracedQuery};
use crate::types::{ColumnFilter, ColumnRef, FilterEffect, FilterTouch};

const MAX_DEPTH: usize = 40;

/// The filters of one traced query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelFilters {
    /// Conditions that apply to every output column (any effect but `feeds_value`).
    pub rows: Vec<ColumnFilter>,
    /// Per output column (lower-cased name): filters of scalar subqueries it is computed with.
    pub values: BTreeMap<String, Vec<ColumnFilter>>,
    /// Outer-join `ON` conditions and filters inside null-extended inputs (not row-dropping).
    pub outer_join_matches: usize,
    /// Filters inside scalar subqueries (not row-dropping).
    pub scalar_subquery_filters: usize,
}

impl ModelFilters {
    /// The filters that can drop output rows (`limits_rows`, `excludes_rows`).
    pub fn row_dropping(&self) -> impl Iterator<Item = &ColumnFilter> {
        self.rows.iter().filter(|f| f.effect.drops_rows())
    }

    /// Every filter of one output column: the row filters and its own value filters, attributed
    /// to the column's sources (see [`FilterTouch`]).
    pub fn for_column(&self, name: &str, sources: &BTreeSet<ColumnRef>) -> Vec<ColumnFilter> {
        let tables: Vec<&str> = if sources.is_empty() {
            Vec::new()
        } else {
            let mut t: Vec<&str> = Vec::with_capacity(sources.len().min(4));
            for s in sources {
                let tbl = s.table.as_str();
                if !t.contains(&tbl) {
                    t.push(tbl);
                }
            }
            t
        };
        let mut out: Vec<ColumnFilter> = self.rows.clone();
        if let Some(values) = if name.bytes().any(|b| b.is_ascii_uppercase()) || !name.is_ascii() {
            self.values.get(&name.to_lowercase())
        } else {
            self.values.get(name)
        } {
            out.extend(values.iter().cloned());
        }
        for filter in &mut out {
            filter.touches = touches_with_tables(filter, sources, &tables);
        }
        out
    }

    /// The same filters with their scope prefixed (a statement other than the model's own query).
    pub fn prefixed(mut self, writer: &str) -> Self {
        for f in self
            .rows
            .iter_mut()
            .chain(self.values.values_mut().flatten())
        {
            f.scope = format!("{writer}: {}", f.scope);
        }
        self
    }

    /// Mark every filter not present in `baseline` (same kind, condition and scope) as applying
    /// only to an incremental run, and add them to this set.
    pub fn merge_incremental(&mut self, incremental: &ModelFilters) {
        let seen: HashSet<(String, String)> = self
            .rows
            .iter()
            .map(|f| (f.condition.clone(), f.scope.clone()))
            .collect();
        for filter in &incremental.rows {
            if !seen.contains(&(filter.condition.clone(), filter.scope.clone())) {
                let mut f = filter.clone();
                f.incremental_only = true;
                self.rows.push(f);
            }
        }
    }
}

/// What a filter reads relative to a column built from `sources`.
pub fn touches(filter: &ColumnFilter, sources: &BTreeSet<ColumnRef>) -> FilterTouch {
    if filter.columns.is_empty() {
        return if filter.columns_complete {
            FilterTouch::Constant
        } else {
            FilterTouch::OtherColumn
        };
    }
    if filter
        .columns
        .iter()
        .any(|c| sources.iter().any(|s| s.overlaps(c)))
    {
        return FilterTouch::TracedColumn;
    }
    if filter
        .columns
        .iter()
        .all(|c| sources.iter().any(|s| s.table == c.table))
    {
        FilterTouch::OtherColumn
    } else {
        FilterTouch::JoinedColumn
    }
}

fn touches_with_tables(
    filter: &ColumnFilter,
    sources: &BTreeSet<ColumnRef>,
    tables: &[&str],
) -> FilterTouch {
    if filter.columns.is_empty() {
        return if filter.columns_complete {
            FilterTouch::Constant
        } else {
            FilterTouch::OtherColumn
        };
    }
    if filter
        .columns
        .iter()
        .any(|c| sources.iter().any(|s| s.overlaps(c)))
    {
        return FilterTouch::TracedColumn;
    }
    if filter
        .columns
        .iter()
        .all(|c| tables.contains(&c.table.as_str()))
    {
        FilterTouch::OtherColumn
    } else {
        FilterTouch::JoinedColumn
    }
}

/// The filters of a traced query, with masked Dataform expressions (`__sqlx_token_N__`) put back
/// from `masked` (token -> original). `None` when the structure cannot be walked.
pub fn extract_model_filters(
    traced: &TracedQuery,
    masked: &[(String, String)],
) -> Option<ModelFilters> {
    let root = traced.root?;
    let mut walker = Walker {
        nodes: &traced.nodes,
        found: Vec::new(),
        visiting: HashSet::new(),
        masked,
    };
    walker
        .rows(root, "main", FilterEffect::LimitsRows, 0)
        .ok()?;
    let mut values = BTreeMap::new();
    for column in &traced.columns {
        let found = walker
            .value_filters(root, &column.name, 0, &mut HashSet::new())
            .ok()?;
        if !found.is_empty() {
            values.insert(column.name.to_lowercase(), dedupe(found));
        }
    }
    let rows = dedupe(walker.found);
    let outer_join_matches = rows
        .iter()
        .filter(|f| f.effect == FilterEffect::MatchesOnly)
        .count();
    let scalar_subquery_filters = values.values().map(Vec::len).sum();
    Some(ModelFilters {
        rows,
        values,
        outer_join_matches,
        scalar_subquery_filters,
    })
}

struct Unsupported;

struct Walker<'a> {
    nodes: &'a [FilterNode],
    found: Vec<ColumnFilter>,
    visiting: HashSet<(NodeId, FilterEffect)>,
    masked: &'a [(String, String)],
}

impl Walker<'_> {
    fn rows(
        &mut self,
        node: NodeId,
        label: &str,
        effect: FilterEffect,
        depth: usize,
    ) -> Result<(), Unsupported> {
        if depth > MAX_DEPTH {
            return Err(Unsupported);
        }
        if !self.visiting.insert((node, effect)) {
            return Ok(());
        }
        let result = self.rows_inner(node, label, effect, depth);
        self.visiting.remove(&(node, effect));
        result
    }

    fn rows_inner(
        &mut self,
        node: NodeId,
        label: &str,
        effect: FilterEffect,
        depth: usize,
    ) -> Result<(), Unsupported> {
        match self.nodes.get(node) {
            Some(FilterNode::SetOp(branches)) => {
                for (index, (branch, excluding)) in branches.iter().enumerate() {
                    let branch_effect = if *excluding && effect == FilterEffect::LimitsRows {
                        FilterEffect::ExcludesRows
                    } else {
                        effect
                    };
                    let branch_label = format!("{label} branch {}", index + 1);
                    self.rows(*branch, &branch_label, branch_effect, depth + 1)?;
                }
            }
            Some(FilterNode::Select(select)) => {
                let (source_effects, join_effects) = source_effects(select, effect);
                for condition in &select.conditions {
                    let condition_effect = match condition.join {
                        Some(index) => join_effects.get(index).copied().unwrap_or(effect),
                        None => effect,
                    };
                    self.found.push(ColumnFilter {
                        kind: condition.kind,
                        condition: restore(&condition.condition, self.masked),
                        scope: label.to_string(),
                        columns: condition.columns.iter().cloned().collect(),
                        effect: condition_effect,
                        columns_complete: condition.complete,
                        incremental_only: false,
                        touches: FilterTouch::Unattributed,
                    });
                }
                for (index, source) in select.sources.iter().enumerate() {
                    if let Some(child) = source.node {
                        let child_effect = source_effects.get(index).copied().unwrap_or(effect);
                        self.rows(child, &source.label, child_effect, depth + 1)?;
                    }
                }
            }
            Some(FilterNode::Empty) | None => {}
        }
        Ok(())
    }

    fn value_filters(
        &mut self,
        node: NodeId,
        name: &str,
        depth: usize,
        seen: &mut HashSet<(NodeId, String)>,
    ) -> Result<Vec<ColumnFilter>, Unsupported> {
        if depth > MAX_DEPTH {
            return Err(Unsupported);
        }
        if !seen.insert((node, name.to_lowercase())) {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        match self.nodes.get(node) {
            Some(FilterNode::SetOp(branches)) => {
                for (branch, _) in branches {
                    found.extend(self.value_filters(*branch, name, depth + 1, seen)?);
                }
            }
            Some(FilterNode::Select(select)) => {
                let matches: Vec<_> = select
                    .values
                    .iter()
                    .filter(|v| v.name.eq_ignore_ascii_case(name))
                    .collect();
                if matches.len() != 1 {
                    return Ok(found);
                }
                let link = matches[0].clone();
                for (child, column) in &link.derived {
                    found.extend(self.value_filters(*child, column, depth + 1, seen)?);
                }
                for subquery in &link.subqueries {
                    let saved = std::mem::take(&mut self.found);
                    let result =
                        self.rows(*subquery, "subquery", FilterEffect::FeedsValue, depth + 1);
                    let inner = std::mem::replace(&mut self.found, saved);
                    result?;
                    found.extend(inner);
                }
            }
            Some(FilterNode::Empty) | None => {}
        }
        Ok(found)
    }
}

/// Per input of a select, whether its filters limit the select's rows, and per input, whether
/// the `ON` of its join does.
fn source_effects(
    select: &crate::lineage::SelectNode,
    inherited: FilterEffect,
) -> (Vec<FilterEffect>, Vec<FilterEffect>) {
    let weaken = |e: FilterEffect| {
        if e == FilterEffect::LimitsRows {
            FilterEffect::MatchesOnly
        } else {
            e
        }
    };
    let mut by_source: Vec<FilterEffect> = Vec::new();
    let mut on: Vec<FilterEffect> = Vec::new();
    for source in &select.sources {
        let (effect, on_effect) = match source.join {
            Some(JoinKind::Left) => (weaken(inherited), weaken(inherited)),
            Some(JoinKind::Right) => {
                for earlier in by_source.iter_mut() {
                    if *earlier == FilterEffect::LimitsRows {
                        *earlier = weaken(inherited);
                    }
                }
                (inherited, weaken(inherited))
            }
            Some(JoinKind::Full) => {
                for earlier in by_source.iter_mut() {
                    if *earlier == FilterEffect::LimitsRows {
                        *earlier = weaken(inherited);
                    }
                }
                (weaken(inherited), weaken(inherited))
            }
            _ => (inherited, inherited),
        };
        by_source.push(effect);
        on.push(on_effect);
    }
    (by_source, on)
}

pub(crate) fn restore(condition: &str, masked: &[(String, String)]) -> String {
    if masked.is_empty() || !condition.contains("__sqlx_token_") {
        return condition.to_string();
    }
    static TOKEN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let token = TOKEN.get_or_init(|| Regex::new(r"`?(__sqlx_token_\d+__)`?").expect("valid regex"));
    token
        .replace_all(condition, |caps: &regex::Captures| {
            let found = &caps[1];
            masked
                .iter()
                .find(|(t, _)| t == found)
                .map(|(_, original)| original.clone())
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned()
}

fn dedupe(filters: Vec<ColumnFilter>) -> Vec<ColumnFilter> {
    let mut best: Vec<ColumnFilter> = Vec::new();
    for item in filters {
        match best
            .iter_mut()
            .find(|f| f.kind == item.kind && f.condition == item.condition && f.scope == item.scope)
        {
            Some(held) => {
                held.effect = held.effect.strongest(item.effect);
            }
            None => best.push(item),
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lineage::{trace_query, Catalog};
    use crate::types::FilterKind;
    use kumosql_sql::ast::TableName;
    use std::collections::HashMap;

    struct Map(HashMap<String, Vec<String>>);

    impl Catalog for Map {
        fn resolve(&self, table: &TableName) -> Option<String> {
            let key = table.key();
            self.0.contains_key(&key).then_some(key)
        }
        fn columns(&self, key: &str) -> Option<Vec<String>> {
            self.0.get(key).cloned()
        }
    }

    fn filters(sql: &str) -> ModelFilters {
        let cat = Map([
            ("o", vec!["id", "cid", "status", "amount"]),
            ("c", vec!["id", "region"]),
            ("x", vec!["id"]),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.into_iter().map(String::from).collect()))
        .collect());
        let query = kumosql_sql::parse_query(sql).unwrap();
        let traced = trace_query(&query, &cat, None).unwrap();
        extract_model_filters(&traced, &[]).unwrap()
    }

    #[test]
    fn where_and_inner_join_limit_rows() {
        let f = filters(
            "SELECT o.id FROM o JOIN c ON o.cid = c.id WHERE o.status = 'paid' AND c.region = 'eu'",
        );
        assert_eq!(f.rows.len(), 3);
        assert!(f.rows.iter().all(|r| r.effect == FilterEffect::LimitsRows));
        assert_eq!(f.row_dropping().count(), 3);
        let on = f.rows.iter().find(|r| r.kind == FilterKind::Join).unwrap();
        assert_eq!(on.columns.len(), 2);
    }

    #[test]
    fn outer_join_on_only_matches() {
        let f = filters(
            "WITH paid AS (SELECT id, cid FROM o WHERE status = 'paid') \
             SELECT c.id, paid.id AS oid FROM c LEFT JOIN paid ON paid.cid = c.id",
        );
        let on = f.rows.iter().find(|r| r.kind == FilterKind::Join).unwrap();
        assert_eq!(on.effect, FilterEffect::MatchesOnly);
        let inner = f.rows.iter().find(|r| r.scope == "paid").unwrap();
        assert_eq!(inner.effect, FilterEffect::MatchesOnly);
        assert_eq!(f.row_dropping().count(), 0);
        assert_eq!(f.outer_join_matches, 2);
    }

    #[test]
    fn exists_in_and_except() {
        let f = filters(
            "SELECT id FROM o WHERE EXISTS (SELECT 1 FROM c WHERE c.id = o.cid) AND id IN (SELECT id FROM x) \
             EXCEPT DISTINCT SELECT id FROM x WHERE id > 3",
        );
        assert!(f.rows.iter().any(|r| r.kind == FilterKind::Exists));
        assert!(f.rows.iter().any(|r| r.kind == FilterKind::InSubquery));
        let excluded = f
            .rows
            .iter()
            .find(|r| r.scope.ends_with("branch 2"))
            .unwrap();
        assert_eq!(excluded.effect, FilterEffect::ExcludesRows);
        let exists = f
            .rows
            .iter()
            .find(|r| r.kind == FilterKind::Exists)
            .unwrap();
        assert!(exists.columns.iter().any(|c| c.table == "c"));
    }

    #[test]
    fn scalar_subquery_feeds_value() {
        let f = filters("SELECT id, (SELECT MAX(amount) FROM o WHERE status = 'x') AS top FROM c");
        assert!(f.rows.is_empty());
        let values = f.values.get("top").unwrap();
        assert_eq!(values[0].effect, FilterEffect::FeedsValue);
        assert_eq!(f.scalar_subquery_filters, 1);
        assert_eq!(f.row_dropping().count(), 0);
    }

    #[test]
    fn touches_relative_to_column() {
        let f = filters(
            "SELECT o.id, c.region FROM o JOIN c ON o.cid = c.id WHERE o.status = 'paid' AND TRUE",
        );
        let id_sources: BTreeSet<ColumnRef> = [ColumnRef::new("o", "id")].into_iter().collect();
        let attached = f.for_column("id", &id_sources);
        let status = attached
            .iter()
            .find(|r| r.condition.contains("status"))
            .unwrap();
        assert_eq!(status.touches, FilterTouch::OtherColumn);
        let constant = attached.iter().find(|r| r.condition == "TRUE").unwrap();
        assert_eq!(constant.touches, FilterTouch::Constant);
        let region: BTreeSet<ColumnRef> = [ColumnRef::new("c", "region")].into_iter().collect();
        let attached = f.for_column("region", &region);
        let status = attached
            .iter()
            .find(|r| r.condition.contains("status"))
            .unwrap();
        assert_eq!(status.touches, FilterTouch::JoinedColumn);
        let on = attached
            .iter()
            .find(|r| r.kind == FilterKind::Join)
            .unwrap();
        assert_eq!(on.touches, FilterTouch::JoinedColumn);
        let status_sources: BTreeSet<ColumnRef> =
            [ColumnRef::new("o", "status")].into_iter().collect();
        let attached = f.for_column("x", &status_sources);
        assert!(attached
            .iter()
            .any(|r| r.touches == FilterTouch::TracedColumn));
    }

    #[test]
    fn restores_masked_tokens() {
        let restored = restore(
            "x > __sqlx_token_000__",
            &[("__sqlx_token_000__".into(), "${var}".into())],
        );
        assert_eq!(restored, "x > ${var}");
    }
}
