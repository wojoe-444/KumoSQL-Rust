//! Facts about rows and columns: which output columns are never NULL, which column sets no two
//! rows share, and whether a query returns exactly one row or at most one.
//!
//! Each fact names where it comes from:
//!
//! * `inferred from the query`: proven from the query's structure. `COUNT`, a non-NULL literal,
//!   `COALESCE(..., constant)`, a column a `WHERE` comparison or `IS NOT NULL` rejects NULLs of,
//!   and an inner-join key (when no outer join can add NULLs back) are never NULL. `GROUP BY`,
//!   `DISTINCT` and `QUALIFY ROW_NUMBER() OVER (PARTITION BY ...) = 1` make a unique key. A global
//!   aggregate returns exactly one row, `LIMIT 1` at most one;
//! * `schema snapshot`: `is_nullable = NO` in the snapshot (the deployed table's mode);
//! * `declared`: the model's `assertions: { nonNull, uniqueKey }`, a claim nothing here checks.
//!
//! A fact that cannot be proven is absent, not false. Only tables and views get inferred facts: an
//! incremental table keeps the rows of earlier runs, so its query's facts are not the table's.
//! When the snapshot and the query disagree both are shown, and the checks keep the snapshot.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use kumosql_pipeline::ModelKind;
use kumosql_sql::ast::{
    BinaryOperator, Expr, FunctionArg, GroupBy, GroupByItem, JoinConstraint, JoinKind, Literal,
    Query, Select, SelectItem, SetExpr,
};

use crate::project::Project;

pub const INFERRED: &str = "inferred from the query";

/// What is known about the output of one query or model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Facts {
    /// `(column, where it comes from)`.
    pub never_null: Vec<(String, String)>,
    /// `(columns, where it comes from)`.
    pub unique: Vec<(Vec<String>, String)>,
    /// `("exactly one row" | "at most one row", where it comes from)`.
    pub rows: Option<(String, String)>,
    /// Two sources that disagree, said once each.
    pub disagreements: Vec<String>,
    /// Why nothing was inferred from the query, when that is the case.
    pub unsupported: Option<String>,
}

impl Facts {
    /// Whether the query proves `column` is never NULL (a declared claim does not count).
    pub fn never_null_inferred(&self, column: &str) -> bool {
        self.never_null
            .iter()
            .any(|(c, source)| c.eq_ignore_ascii_case(column) && source.starts_with(INFERRED))
    }

    /// A key the query itself proves unique.
    pub fn proven_key(&self) -> Option<Vec<String>> {
        self.unique
            .iter()
            .filter(|(_, s)| s.starts_with(INFERRED))
            .min_by_key(|(k, _)| k.len())
            .map(|(k, _)| k.clone())
    }

    /// The answer lines; a unique set equal to `grain` is marked as the derived grain.
    pub fn lines(&self, grain: Option<&[String]>) -> Vec<String> {
        let mut out = Vec::new();
        let grain: Option<BTreeSet<String>> =
            grain.map(|g| g.iter().map(|c| c.to_lowercase()).collect());
        for (columns, source) in &self.unique {
            let set: BTreeSet<String> = columns.iter().map(|c| c.to_lowercase()).collect();
            let source = if grain.as_ref() == Some(&set) && source.starts_with(INFERRED) {
                format!("{source}, derived grain")
            } else {
                source.clone()
            };
            out.push(format!("unique: ({}) ({source})", columns.join(", ")));
        }
        let mut by_source: Vec<(String, Vec<String>)> = Vec::new();
        for (column, source) in &self.never_null {
            match by_source.iter_mut().find(|(s, _)| s == source) {
                Some((_, columns)) => columns.push(column.clone()),
                None => by_source.push((source.clone(), vec![column.clone()])),
            }
        }
        for (source, columns) in by_source {
            out.push(format!("never NULL: {} ({source})", columns.join(", ")));
        }
        if let Some((rows, source)) = &self.rows {
            out.push(format!("{rows} ({source})"));
        }
        out.extend(self.disagreements.iter().cloned());
        out
    }

    pub fn is_empty(&self) -> bool {
        self.never_null.is_empty()
            && self.unique.is_empty()
            && self.rows.is_none()
            && self.disagreements.is_empty()
    }
}

/// The facts of a model, computed once per model (tables and views only).
pub fn model_facts(project: &Project, key: &str) -> Arc<Facts> {
    let cache = project.memo("model_facts", || {
        Mutex::new(HashMap::<String, Arc<Facts>>::new())
    });
    if let Some(found) = cache.lock().ok().and_then(|m| m.get(key).cloned()) {
        return found;
    }
    let facts = Arc::new(compute_model(project, key));
    if let Ok(mut map) = cache.lock() {
        map.insert(key.to_string(), facts.clone());
    }
    facts
}

fn compute_model(project: &Project, key: &str) -> Facts {
    let Some(model) = project.pipeline.models.get(key) else {
        return Facts::default();
    };
    let mut facts = match (model.kind, project.pipeline.model_query(key)) {
        (ModelKind::Table | ModelKind::View, Some(query)) => query_facts(query),
        (ModelKind::Table | ModelKind::View, None) => Facts {
            unsupported: Some("the model's SQL could not be read".into()),
            ..Facts::default()
        },
        _ => Facts {
            unsupported: Some(format!(
                "a {} keeps rows the query does not describe, so only tables and views get facts",
                model.kind.as_str()
            )),
            ..Facts::default()
        },
    };
    for column in &model.non_null {
        if !facts
            .never_null
            .iter()
            .any(|(c, _)| c.eq_ignore_ascii_case(column))
        {
            facts.never_null.push((column.clone(), "declared".into()));
        }
    }
    for key_columns in &model.unique_keys {
        let set: BTreeSet<String> = key_columns.iter().map(|c| c.to_lowercase()).collect();
        if !facts
            .unique
            .iter()
            .any(|(k, _)| k.iter().map(|c| c.to_lowercase()).collect::<BTreeSet<_>>() == set)
        {
            facts.unique.push((key_columns.clone(), "declared".into()));
        }
    }
    if let Some(rows) = project.snapshot_columns(key) {
        let mut disagree = Vec::new();
        for row in rows {
            match row.is_nullable {
                Some(false) => {
                    if !facts
                        .never_null
                        .iter()
                        .any(|(c, _)| c.eq_ignore_ascii_case(&row.column))
                    {
                        facts
                            .never_null
                            .push((row.column.clone(), "schema snapshot".into()));
                    }
                }
                Some(true) if facts.never_null_inferred(&row.column) => {
                    disagree.push(row.column.clone());
                }
                Some(true) => {}
                None => {}
            }
        }
        if !disagree.is_empty() {
            facts
                .never_null
                .retain(|(c, _)| !disagree.iter().any(|d| d.eq_ignore_ascii_case(c)));
            facts.disagreements.push(format!(
                "NULLABLE in the schema snapshot, but never NULL ({INFERRED}): {}",
                disagree.join(", ")
            ));
        }
    }
    facts
}

/// Columns the snapshot calls NULLABLE although the model's query never writes NULL.
pub fn snapshot_disagreements(project: &Project, key: &str) -> Vec<String> {
    let Some(rows) = project.snapshot_columns(key) else {
        return Vec::new();
    };
    let Some(model) = project.pipeline.models.get(key) else {
        return Vec::new();
    };
    let Some(query) = project.pipeline.model_query(key) else {
        return Vec::new();
    };
    if !matches!(model.kind, ModelKind::Table | ModelKind::View) {
        return Vec::new();
    }
    let inferred = query_facts(query);
    rows.iter()
        .filter(|r| r.is_nullable == Some(true) && inferred.never_null_inferred(&r.column))
        .map(|r| r.column.clone())
        .collect()
}

// ------------------------------------------------------------------ the query

fn text(expr: &Expr) -> String {
    kumosql_sql::expr_to_sql(expr.unnested()).to_lowercase()
}

fn column_parts(expr: &Expr) -> Option<Vec<String>> {
    match expr.unnested() {
        Expr::Identifier(i) => Some(vec![i.value.to_lowercase()]),
        Expr::CompoundIdentifier(parts) => {
            Some(parts.iter().map(|p| p.value.to_lowercase()).collect())
        }
        _ => None,
    }
}

fn is_non_null_literal(expr: &Expr) -> bool {
    matches!(expr.unnested(), Expr::Literal(l) if !matches!(l, Literal::Null))
}

fn function_name(expr: &Expr) -> Option<(String, &kumosql_sql::ast::Function)> {
    match expr.unnested() {
        Expr::Function(f) => Some((f.name.base_name().to_uppercase(), f)),
        _ => None,
    }
}

const AGGREGATES: &[&str] = &[
    "SUM",
    "COUNT",
    "AVG",
    "MIN",
    "MAX",
    "ANY_VALUE",
    "ARRAY_AGG",
    "STRING_AGG",
    "COUNTIF",
    "LOGICAL_AND",
    "LOGICAL_OR",
    "APPROX_COUNT_DISTINCT",
    "BIT_AND",
    "BIT_OR",
    "BIT_XOR",
    "STDDEV",
    "STDDEV_POP",
    "STDDEV_SAMP",
    "VARIANCE",
    "VAR_POP",
    "VAR_SAMP",
    "CORR",
    "COVAR_POP",
    "COVAR_SAMP",
    "MAX_BY",
    "MIN_BY",
    "ARRAY_CONCAT_AGG",
    "APPROX_QUANTILES",
    "APPROX_TOP_COUNT",
];

fn has_aggregate(expr: &Expr) -> bool {
    let mut found = false;
    let mut window = false;
    walk(expr, &mut |e| {
        if let Expr::Function(f) = e {
            if f.over.is_some() {
                window = true;
            } else if AGGREGATES.contains(&f.name.base_name().to_uppercase().as_str()) {
                found = true;
            }
        }
    });
    found && !window
}

fn has_window(expr: &Expr) -> bool {
    let mut found = false;
    walk(expr, &mut |e| {
        if let Expr::Function(f) = e {
            if f.over.is_some() {
                found = true;
            }
        }
    });
    found
}

/// Every node of an expression outside its subqueries (an aggregate inside a scalar subquery is
/// the subquery's, not this expression's). A node that also occurs inside a subquery is skipped,
/// which can only hide a fact, never invent one.
pub fn walk(expr: &Expr, f: &mut dyn FnMut(&Expr)) {
    struct Collect(Vec<Expr>);
    impl kumosql_sql::ast::Visitor for Collect {
        fn visit_expr(&mut self, expr: &Expr) {
            self.0.push(expr.clone());
        }
    }
    let mut all = Collect(Vec::new());
    kumosql_sql::ast::walk_expr(expr, &mut all);
    let mut inner: Vec<Expr> = Vec::new();
    for e in &all.0 {
        if let Expr::Subquery(q) | Expr::Exists(q) | Expr::ArraySubquery(q) = e {
            q.walk_exprs(|x| inner.push(x.clone()));
        }
    }
    for e in &all.0 {
        if !inner.contains(e) {
            f(e);
        }
    }
}

fn conjuncts(expr: &Expr) -> Vec<&Expr> {
    match expr.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            let mut out = conjuncts(left);
            out.extend(conjuncts(right));
            out
        }
        other => vec![other],
    }
}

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

/// The column texts a WHERE conjunct rejects the NULLs of.
fn null_rejected(conjunct: &Expr, out: &mut Vec<Vec<String>>) {
    match conjunct.unnested() {
        Expr::IsNull {
            expr,
            negated: true,
        } => {
            if let Some(parts) = column_parts(expr) {
                out.push(parts);
            }
        }
        Expr::BinaryOp { left, op, right } if is_comparison(*op) => {
            for side in [left, right] {
                if let Some(parts) = column_parts(side) {
                    out.push(parts);
                }
            }
        }
        Expr::InList {
            expr,
            negated: false,
            ..
        }
        | Expr::Between {
            expr,
            negated: false,
            ..
        }
        | Expr::Like {
            expr,
            negated: false,
            ..
        } => {
            if let Some(parts) = column_parts(expr) {
                out.push(parts);
            }
        }
        _ => {}
    }
}

fn same_column(a: &[String], b: &[String], single_source: bool) -> bool {
    if a == b {
        return true;
    }
    // `o.status` and `status` name the same column when the query reads one table
    single_source && a.last() == b.last() && (a.len() == 1 || b.len() == 1)
}

/// What the structure of `query` proves about its output.
pub fn query_facts(query: &Query) -> Facts {
    let mut facts = Facts::default();
    if !query.pipes.is_empty() {
        facts.unsupported = Some("pipe syntax is not read".into());
        return facts;
    }
    let select: &Select = match &query.body {
        SetExpr::Select(select) => select,
        SetExpr::Query(inner) if query.with.is_none() && query.limit.is_none() => {
            return query_facts(inner)
        }
        _ => {
            facts.unsupported =
                Some("a set operation (UNION, INTERSECT, EXCEPT) is not read".into());
            return facts;
        }
    };
    if select.projection.iter().any(SelectItem::is_star) {
        facts.unsupported = Some("SELECT * needs the columns of the tables it reads".into());
    }
    let joins: Vec<&kumosql_sql::ast::Join> =
        select.from.iter().flat_map(|t| t.joins.iter()).collect();
    let outer = joins
        .iter()
        .any(|j| matches!(j.kind, JoinKind::Left | JoinKind::Right | JoinKind::Full));
    let single_source = select.from.len() == 1 && joins.is_empty();
    let mut rejected: Vec<Vec<String>> = Vec::new();
    if let Some(where_clause) = &select.where_clause {
        for c in conjuncts(where_clause) {
            null_rejected(c, &mut rejected);
        }
    }
    if !outer {
        for join in &joins {
            if let (JoinKind::Inner, JoinConstraint::On(on)) = (join.kind, &join.constraint) {
                for c in conjuncts(on) {
                    if let Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Eq,
                        right,
                    } = c.unnested()
                    {
                        for side in [left, right] {
                            if let Some(parts) = column_parts(side) {
                                rejected.push(parts);
                            }
                        }
                    }
                }
            }
        }
    }
    let mut names: Vec<(String, &Expr)> = Vec::new();
    for item in &select.projection {
        if let SelectItem::Expr { expr, .. } = item {
            if let Some(name) = item.output_name() {
                names.push((name, expr));
            }
        }
    }
    for (name, expr) in &names {
        let never = match function_name(expr) {
            Some((n, f)) if n == "COUNT" && f.over.is_none() => true,
            Some((n, f))
                if (n == "COUNTIF" || n == "APPROX_COUNT_DISTINCT") && f.over.is_none() =>
            {
                true
            }
            Some((n, f)) if n == "COALESCE" || n == "IFNULL" => f
                .args
                .last()
                .is_some_and(|a| matches!(a, FunctionArg::Expr(e) if is_non_null_literal(e))),
            _ => {
                is_non_null_literal(expr)
                    || column_parts(expr).is_some_and(|parts| {
                        rejected
                            .iter()
                            .any(|r| same_column(r, &parts, single_source))
                    })
            }
        };
        if never {
            facts.never_null.push((name.clone(), INFERRED.into()));
        }
    }
    let named_all = names.len() == select.projection.len();
    // unique keys
    if select.distinct && named_all && !names.is_empty() {
        facts.unique.push((
            names.iter().map(|(n, _)| n.clone()).collect(),
            INFERRED.into(),
        ));
    }
    let aggregate_select =
        names.iter().any(|(_, e)| has_aggregate(e)) && !names.iter().any(|(_, e)| has_window(e));
    match &select.group_by {
        Some(GroupBy::Items(items)) => {
            let mut keys = Vec::new();
            let mut ok = !items.is_empty();
            for item in items {
                match item {
                    GroupByItem::Expr(e) => {
                        let wanted = text(e);
                        let found = names
                            .iter()
                            .find(|(n, p)| text(p) == wanted || n.to_lowercase() == wanted);
                        match found {
                            Some((n, _)) => keys.push(n.clone()),
                            None => {
                                // a position (GROUP BY 1)
                                if let Expr::Literal(Literal::Int(pos)) = e.unnested() {
                                    match pos
                                        .parse::<usize>()
                                        .ok()
                                        .and_then(|p| names.get(p.wrapping_sub(1)))
                                    {
                                        Some((n, _)) => keys.push(n.clone()),
                                        None => ok = false,
                                    }
                                } else {
                                    ok = false;
                                }
                            }
                        }
                    }
                    _ => ok = false,
                }
            }
            if ok && !keys.is_empty() {
                keys.dedup();
                if !facts.unique.iter().any(|(k, _)| *k == keys) {
                    facts.unique.push((keys, INFERRED.into()));
                }
            }
        }
        Some(GroupBy::All) => {
            let keys: Vec<String> = names
                .iter()
                .filter(|(_, e)| !has_aggregate(e))
                .map(|(n, _)| n.clone())
                .collect();
            if !keys.is_empty() && named_all {
                facts.unique.push((keys, INFERRED.into()));
            }
        }
        None if aggregate_select && named_all => {
            facts.rows = Some((
                if select.having.is_some() {
                    "at most one row"
                } else {
                    "exactly one row"
                }
                .into(),
                INFERRED.into(),
            ));
        }
        None => {}
    }
    if let Some(qualify) = &select.qualify {
        if let Some(keys) = row_number_key(qualify, &names) {
            if !facts.unique.iter().any(|(k, _)| *k == keys) {
                facts.unique.push((keys, INFERRED.into()));
            }
        }
    }
    if let Some(limit) = &query.limit {
        if matches!(limit.count.unnested(), Expr::Literal(Literal::Int(n)) if n == "1")
            && facts.rows.is_none()
        {
            facts.rows = Some(("at most one row".into(), INFERRED.into()));
        }
    }
    facts
}

/// `QUALIFY ROW_NUMBER() OVER (PARTITION BY a, b ORDER BY ...) = 1`: `(a, b)` when both are output.
fn row_number_key(qualify: &Expr, names: &[(String, &Expr)]) -> Option<Vec<String>> {
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = qualify.unnested()
    else {
        return None;
    };
    let (call, one) = if is_non_null_literal(right) {
        (left, right)
    } else {
        (right, left)
    };
    if !matches!(one.unnested(), Expr::Literal(Literal::Int(n)) if n == "1") {
        return None;
    }
    let Expr::Function(f) = call.unnested() else {
        return None;
    };
    if f.name.base_name().to_uppercase() != "ROW_NUMBER" {
        return None;
    }
    let partition: Vec<String> = match f.over.as_ref()? {
        kumosql_sql::ast::WindowType::Spec(spec) => spec.partition_by.iter().map(text).collect(),
        _ => return None,
    };
    if partition.is_empty() {
        return None;
    }
    let mut keys = Vec::new();
    for p in partition {
        let (n, _) = names
            .iter()
            .find(|(n, e)| text(e) == p || n.to_lowercase() == p)?;
        keys.push(n.clone());
    }
    Some(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(sql: &str) -> Facts {
        query_facts(&kumosql_sql::parse_query(sql).unwrap())
    }

    #[test]
    fn group_by_is_unique_and_count_is_never_null() {
        let f = facts("SELECT customer_id, COUNT(*) AS n FROM d.orders GROUP BY customer_id");
        assert_eq!(
            f.unique,
            vec![(vec!["customer_id".to_string()], INFERRED.to_string())]
        );
        assert!(f.never_null_inferred("n"));
        assert!(!f.never_null_inferred("customer_id"));
        let lines = f.lines(Some(&["customer_id".to_string()]));
        assert_eq!(
            lines[0],
            "unique: (customer_id) (inferred from the query, derived grain)"
        );
        assert_eq!(lines[1], "never NULL: n (inferred from the query)");
    }

    #[test]
    fn where_rejects_nulls_and_global_aggregates_have_one_row() {
        let f =
            facts("SELECT status, COALESCE(note, '') AS note FROM d.t WHERE status IS NOT NULL");
        assert!(f.never_null_inferred("status") && f.never_null_inferred("note"));
        let g = facts("SELECT SUM(amount) AS total FROM d.t");
        assert_eq!(
            g.rows.as_ref().map(|r| r.0.as_str()),
            Some("exactly one row")
        );
        let h = facts("SELECT a FROM d.t LIMIT 1");
        assert_eq!(
            h.rows.as_ref().map(|r| r.0.as_str()),
            Some("at most one row")
        );
    }

    #[test]
    fn outer_joins_keep_keys_nullable() {
        let f = facts("SELECT o.id, c.id AS cid FROM d.o AS o LEFT JOIN d.c AS c ON o.cid = c.id");
        assert!(!f.never_null_inferred("cid"));
        let g = facts("SELECT o.id, c.id AS cid FROM d.o AS o JOIN d.c AS c ON o.cid = c.id");
        assert!(g.never_null_inferred("cid"));
    }

    #[test]
    fn qualify_row_number_is_a_key() {
        let f = facts("SELECT id, ts FROM d.t QUALIFY ROW_NUMBER() OVER (PARTITION BY id ORDER BY ts DESC) = 1");
        assert!(f.unique.iter().any(|(k, _)| k == &vec!["id".to_string()]));
    }
}
