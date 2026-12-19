//! Recognizing assertion shapes on the syntax tree.
//!
//! Every function here either returns a fact that follows from "the query returns no rows" and
//! says no more, or a [`Decline`] saying which part of the query was not read. Nothing here looks
//! at a schema or at any fact: a column is nullable, unique or a key only as far as the query
//! itself says.

use kumosql_facts::{Column, Fact, FactError, Matching, Predicate};
use kumosql_pipeline::{AssertionClaim, AssertionClaimKind};
use kumosql_sql::ast::{
    BinaryOperator, Expr, FunctionArg, GroupBy, GroupByItem, Join, JoinConstraint, JoinKind,
    Literal, Query, Select, SelectItem, SetExpr, SetOperator, SetQuantifier, Statement,
    TableFactor, UnaryOperator,
};

use super::predicate::{column_name, conjunction, translate, Columns};
use super::{lower_columns, Decline, Shape, UnminedCode};
use crate::sqlutil::{has_aggregate, has_subquery, has_window, split_and};

/// A fact recognized in a query, with the shape it was read from.
#[derive(Clone, Debug, PartialEq)]
pub struct Recognized {
    pub fact: Fact,
    pub shape: Shape,
}

/// What reading one violation query found.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SqlMining {
    /// Facts the query's emptiness implies, one per recognized part.
    pub recognized: Vec<Recognized>,
    /// Parts that were declined, each with its reason. A `UNION ALL` is read branch by branch, so
    /// one branch can be mined while another is declined.
    pub declined: Vec<Decline>,
}

type Outcome = Result<Recognized, Decline>;

fn no<T>(code: UnminedCode, detail: &str) -> Result<T, Decline> {
    Err(Decline::new(code, detail))
}

fn fact_error(e: FactError) -> Decline {
    Decline::new(
        UnminedCode::InvalidFact,
        format!("the fact model rejected what was read: {e}"),
    )
}

fn recognized(fact: Result<Fact, FactError>, shape: Shape) -> Outcome {
    fact.map(|fact| Recognized { fact, shape })
        .map_err(fact_error)
}

/// Reads one violation query: a query that returns the rows breaking a rule and should return
/// none. `resolve` turns a table name as written (`` `p.d.t` ``) into the project's key for it.
///
/// This is what [`mine_model`](super::mine_model) runs on a standalone assertion's SQL. It is
/// public so a caller with SQL that is not a project model can mine it the same way.
pub fn mine_violation_sql(sql: &str, resolve: &dyn Fn(&str) -> Option<String>) -> SqlMining {
    let mut out = SqlMining::default();
    let statements = match kumosql_sql::parse_statements(sql) {
        Ok(s) => s,
        Err(_) => {
            out.declined.push(Decline::new(
                UnminedCode::UnparsableSql,
                "the SQL did not parse",
            ));
            return out;
        }
    };
    let query = match statements.as_slice() {
        [Statement::Query(q)] => q,
        _ => {
            out.declined.push(Decline::new(
                UnminedCode::NotOneQuery,
                "the text is not exactly one query",
            ));
            return out;
        }
    };
    for outcome in (Reader { resolve }).query(query) {
        match outcome {
            Ok(r) => out.recognized.push(r),
            Err(d) => out.declined.push(d),
        }
    }
    out
}

/// The fact an inline claim states.
pub(super) fn claim_fact(
    claim: &AssertionClaim,
    relation: &str,
    qualifier: &str,
) -> Result<(Fact, Shape), Decline> {
    let columns = lower_columns(&claim.columns);
    match claim.kind {
        AssertionClaimKind::NonNull => {
            let [column] = columns.as_slice() else {
                return no(
                    UnminedCode::InvalidClaim,
                    "a `nonNull` claim must name exactly one column",
                );
            };
            Fact::not_null(relation, column.as_str())
                .build()
                .map(|f| (f, Shape::InlineNonNull))
                .map_err(fact_error)
        }
        AssertionClaimKind::UniqueKey | AssertionClaimKind::UniqueKeys => {
            if columns.is_empty() {
                return no(UnminedCode::InvalidClaim, "a key names no column");
            }
            // Dataform groups by the key, so `NULL`s are equal: the null-safe reading, which is
            // also the builder's default.
            Fact::unique(relation)
                .columns(columns)
                .matching(Matching::NullSafe)
                .build()
                .map(|f| (f, Shape::InlineUniqueKey))
                .map_err(fact_error)
        }
        AssertionClaimKind::RowCondition => {
            let Some(text) = claim.condition.as_deref() else {
                return no(
                    UnminedCode::InvalidClaim,
                    "a row condition states no condition",
                );
            };
            let Ok(expr) = kumosql_sql::parse_expr(text) else {
                return no(UnminedCode::UnparsableSql, "the condition did not parse");
            };
            let predicate = translate(&expr, &Columns::single(Some(&qualifier.to_lowercase())))?;
            // Dataform lists the rows where `NOT (condition)` is TRUE: only FALSE violates.
            Fact::row_predicate(relation, predicate)
                .unknown_permitted()
                .build()
                .map(|f| (f, Shape::InlineRowCondition))
                .map_err(fact_error)
        }
        AssertionClaimKind::Block => no(
            UnminedCode::UnreadableConfig,
            "the whole `assertions` value is not an object literal",
        ),
    }
}

/// A plain table of the query: the project's lower-case relation and the name its columns are
/// qualified by.
struct Source {
    relation: String,
    qualifier: String,
}

/// The child and parent key columns an inclusion matches, and how it compares them.
struct KeyMatch {
    pairs: Vec<(Column, Column)>,
    matching: Matching,
}

/// The `WHERE` conjuncts that restrict the child side, and the columns they may name.
struct ChildScope<'a, 'e> {
    conjuncts: &'a [&'e Expr],
    cols: Columns<'a>,
}

struct Reader<'a> {
    resolve: &'a dyn Fn(&str) -> Option<String>,
}

fn remap(d: Decline, code: UnminedCode, detail: &str) -> Decline {
    if d.code == UnminedCode::UnqualifiedColumn {
        d
    } else {
        Decline::new(code, detail)
    }
}

fn plain_query(q: &Query) -> Result<&SetExpr, Decline> {
    if q.with.is_some() {
        return no(
            UnminedCode::WithClause,
            "a WITH clause can rename a table, so what the query reads is not known",
        );
    }
    if !q.pipes.is_empty() || matches!(q.body, SetExpr::From(_)) {
        return no(UnminedCode::PipeSyntax, "pipe syntax is not read");
    }
    if q.limit.is_some() {
        return no(
            UnminedCode::Limit,
            "LIMIT or OFFSET can hide violations (`LIMIT 0`, `OFFSET n`), so a passing check says less than it seems to",
        );
    }
    Ok(&q.body)
}

fn select_basics(sel: &Select) -> Result<(), Decline> {
    if sel.distinct || sel.select_as.is_some() || sel.qualify.is_some() || !sel.window.is_empty() {
        return no(
            UnminedCode::UnsupportedSelect,
            "DISTINCT, AS STRUCT/VALUE, QUALIFY and named windows change which rows are listed, so the select is not read",
        );
    }
    Ok(())
}

fn projection_ok(sel: &Select) -> Result<(), Decline> {
    for item in &sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            if has_aggregate(expr) || has_window(expr) || has_subquery(expr) {
                return no(
                    UnminedCode::UnsupportedProjection,
                    "the select list holds an aggregate, a window or a subquery",
                );
            }
        }
    }
    Ok(())
}

// A global aggregate can manufacture a parent row from no matches. Under NOT EXISTS
// that hides a violation. Even an unfamiliar function could be an aggregate, so
// accept only simple expressions, including inside wildcards and ORDER BY.
fn simple_exists_expr(expr: &Expr) -> bool {
    match expr.unnested() {
        Expr::Literal(Literal::Interval(interval)) => simple_exists_expr(&interval.value),
        Expr::Literal(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Parameter(_) => true,
        _ => false,
    }
}

fn simple_exists_item(item: &SelectItem) -> bool {
    let options = match item {
        SelectItem::Expr { expr, .. } => return simple_exists_expr(expr),
        SelectItem::Wildcard(options) => options,
        SelectItem::QualifiedWildcard { qualifier, options } => {
            if !simple_exists_expr(qualifier) {
                return false;
            }
            options
        }
    };
    options.replace.iter().all(|r| simple_exists_expr(&r.expr))
}

fn is_int(e: &Expr, text: &str) -> bool {
    matches!(e.unnested(), Expr::Literal(Literal::Int(t)) if t == text)
}

/// For `x > 1`, `x >= 2`, `1 < x` and `2 <= x`, the `x`: "more than one".
fn threshold_operand(e: &Expr) -> Option<&Expr> {
    match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Gt,
            right,
        } if is_int(right, "1") => Some(left),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::GtEq,
            right,
        } if is_int(right, "2") => Some(left),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Lt,
            right,
        } if is_int(left, "1") => Some(right),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::LtEq,
            right,
        } if is_int(left, "2") => Some(right),
        _ => None,
    }
}

/// For `x > 0`, `x >= 1`, `0 < x` and `1 <= x`, the `x`: "at least one".
fn existence_operand(e: &Expr) -> Option<&Expr> {
    match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Gt,
            right,
        } if is_int(right, "0") => Some(left),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::GtEq,
            right,
        } if is_int(right, "1") => Some(left),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Lt,
            right,
        } if is_int(left, "0") => Some(right),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::LtEq,
            right,
        } if is_int(left, "1") => Some(right),
        _ => None,
    }
}

/// `COUNT(*)` or `COUNT(1)`, plain: the number of rows in the group.
fn is_row_count(e: &Expr) -> bool {
    matches!(count_kind(e, ""), Ok(CountKind::Rows))
}

/// `COUNT(*) > 0` (and its spellings): true for every group that exists. `COUNT(col)` is not
/// this test: it is zero for a group whose `col` is all `NULL`, so it drops groups.
fn is_existence_test(e: &Expr) -> bool {
    existence_operand(e).is_some_and(is_row_count)
}

enum CountKind {
    /// `COUNT(*)` or `COUNT(1)`: rows.
    Rows,
    /// `COUNT(col)`: the rows whose `col` is not `NULL`.
    Column(Column),
}

fn count_kind(e: &Expr, qualifier: &str) -> Result<CountKind, Decline> {
    let Expr::Function(f) = e.unnested() else {
        return no(
            UnminedCode::UnsupportedHaving,
            "the group is not tested with a COUNT",
        );
    };
    if f.upper_name() != "COUNT"
        || f.over.is_some()
        || f.having.is_some()
        || !f.order_by.is_empty()
        || f.limit.is_some()
        || f.null_treatment.is_some()
    {
        return no(
            UnminedCode::UnsupportedHaving,
            "the group is not tested with a plain COUNT",
        );
    }
    if f.distinct {
        return no(
            UnminedCode::FunctionalDependencyNullMix,
            "COUNT(DISTINCT v) > 1 does not see a group that mixes NULL and one value, so it does not state a functional dependency",
        );
    }
    match f.args.as_slice() {
        [FunctionArg::Wildcard] => Ok(CountKind::Rows),
        [FunctionArg::Expr(arg)] if matches!(arg.unnested(), Expr::Literal(Literal::Int(_))) => {
            Ok(CountKind::Rows)
        }
        [FunctionArg::Expr(arg)] => Ok(CountKind::Column(
            column_name(arg, &Columns::single(Some(qualifier))).map_err(|_| {
                Decline::new(
                    UnminedCode::UnsupportedHaving,
                    "COUNT counts something that is not a plain column",
                )
            })?,
        )),
        _ => no(
            UnminedCode::UnsupportedHaving,
            "COUNT with unusual arguments",
        ),
    }
}

fn dedupe(columns: Vec<Column>) -> Vec<Column> {
    let mut out: Vec<Column> = Vec::new();
    for c in columns {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

impl Reader<'_> {
    fn query(&self, q: &Query) -> Vec<Outcome> {
        match plain_query(q) {
            Ok(body) => self.set_expr(body),
            Err(d) => vec![Err(d)],
        }
    }

    fn set_expr(&self, s: &SetExpr) -> Vec<Outcome> {
        match s {
            SetExpr::Select(sel) => self.select(sel),
            SetExpr::Query(q) => self.query(q),
            SetExpr::SetOperation {
                op: SetOperator::Union,
                quantifier: SetQuantifier::All | SetQuantifier::Distinct,
                mode: None,
                corresponding: None,
                left,
                right,
            } => {
                // A union is empty exactly when every branch is.
                let mut out = self.set_expr(left);
                out.extend(self.set_expr(right));
                out
            }
            SetExpr::SetOperation {
                op: SetOperator::Except,
                quantifier,
                mode: None,
                corresponding: None,
                left,
                right,
            } => vec![self.except(*quantifier, left, right)],
            SetExpr::SetOperation { .. } => vec![no(
                UnminedCode::UnsupportedSetOperation,
                "only UNION, EXCEPT DISTINCT and EXCEPT ALL of plain selects are read",
            )],
            SetExpr::From(_) => vec![no(UnminedCode::PipeSyntax, "pipe syntax is not read")],
        }
    }

    /// The project's lower-case relation for a plain table factor.
    fn source(&self, factor: &TableFactor) -> Result<Source, Decline> {
        match factor {
            TableFactor::Table {
                name,
                alias,
                system_time,
                sample,
            } => {
                if system_time.is_some() || sample.is_some() {
                    return no(
                        UnminedCode::TimeTravelOrSample,
                        "the table is read at a past time or sampled, so it is not the table itself",
                    );
                }
                let written = name.parts().join(".");
                let key = (self.resolve)(&written).unwrap_or(written);
                let qualifier = alias
                    .as_ref()
                    .map_or_else(|| name.base_name(), |a| a.value.clone());
                Ok(Source {
                    relation: key.to_lowercase(),
                    qualifier: qualifier.to_lowercase(),
                })
            }
            _ => no(
                UnminedCode::UnsupportedSource,
                "the source is not one plain table (a derived table, UNNEST, a table function or similar)",
            ),
        }
    }

    fn single_source(&self, sel: &Select) -> Result<Source, Decline> {
        let [from] = sel.from.as_slice() else {
            return no(
                UnminedCode::UnsupportedSource,
                "the query does not read exactly one source",
            );
        };
        if !from.joins.is_empty() {
            return no(
                UnminedCode::UnsupportedSource,
                "a join can repeat or drop rows before the check sees them",
            );
        }
        self.source(&from.relation)
    }

    fn select(&self, sel: &Select) -> Vec<Outcome> {
        if let Err(d) = select_basics(sel) {
            return vec![Err(d)];
        }
        let grouped = sel.group_by.is_some()
            || sel.having.is_some()
            || sel
                .projection
                .iter()
                .any(|item| matches!(item, SelectItem::Expr { expr, .. } if has_aggregate(expr)));
        if grouped {
            // "More than one row in the group" is the duplicate-key shape. Any other grouped
            // select is read only as a wrapper that lists a row exactly when its input has one.
            return match &sel.having {
                Some(having) if threshold_operand(having).is_some() => {
                    vec![self.duplicate_key(sel)]
                }
                _ => self.counting_wrapper(sel),
            };
        }
        if let Err(d) = projection_ok(sel) {
            return vec![Err(d)];
        }
        let [from] = sel.from.as_slice() else {
            return vec![no(
                UnminedCode::UnsupportedSource,
                "the query does not read exactly one source",
            )];
        };
        match (from.joins.as_slice(), &from.relation) {
            (
                [],
                TableFactor::Derived {
                    subquery, alias, ..
                },
            ) => {
                vec![self.duplicate_key_wrapped(
                    sel,
                    subquery,
                    alias.as_ref().map(|a| a.value.as_str()),
                )]
            }
            ([], _) => self.single_table(sel),
            ([join], relation) => match join.kind {
                JoinKind::Left => self.anti_join(sel, relation, join),
                JoinKind::Inner => self.column_agreement(sel, relation, join),
                _ => vec![no(
                    UnminedCode::UnsupportedSource,
                    "only a LEFT JOIN anti-join or INNER JOIN column agreement is read",
                )],
            },
            _ => vec![no(
                UnminedCode::UnsupportedSource,
                "more than one join is not read",
            )],
        }
    }

    // ------------------------------------------------------------------ counting wrappers

    /// A select that only counts what another shape lists:
    /// `SELECT k, COUNT(*) AS n FROM t WHERE w GROUP BY k [HAVING COUNT(*) > 0]` or the global
    /// `SELECT COUNT(*) AS n FROM t WHERE w HAVING COUNT(*) > 0`. It returns a row exactly when
    /// `WHERE w` selects one, so it is read as the plain `SELECT .. FROM t WHERE w`.
    ///
    /// Anything that can drop or add an output row is declined: a global aggregate without the
    /// protective `HAVING` (it returns one row even over no input), `GROUPING SETS`, `ROLLUP`,
    /// `CUBE` and the empty set (a grand-total row over no input), a threshold or any other
    /// `HAVING`, `COUNT(col)` (which skips `NULL`s) and a select list of anything but the grouped
    /// columns and row counts.
    fn counting_wrapper(&self, sel: &Select) -> Vec<Outcome> {
        if let [from] = sel.from.as_slice() {
            if let [join] = from.joins.as_slice() {
                if join.kind == JoinKind::Inner {
                    return match self.check_join_counting_wrapper(sel, &from.relation, join) {
                        Ok(()) => self.column_agreement(sel, &from.relation, join),
                        Err(d) => vec![Err(d)],
                    };
                }
            }
        }
        match self.check_counting_wrapper(sel) {
            Ok(()) => self.single_table(sel),
            Err(d) => vec![Err(d)],
        }
    }

    fn check_join_counting_wrapper(
        &self,
        sel: &Select,
        relation: &TableFactor,
        join: &Join,
    ) -> Result<(), Decline> {
        let src = self.source(relation)?;
        let ref_ = self.source(&join.relation)?;
        if src.qualifier == ref_.qualifier {
            return no(
                UnminedCode::UnsupportedSource,
                "both sides of the join have the same name, so columns cannot be told apart",
            );
        }
        let keys = match &sel.group_by {
            Some(GroupBy::Items(items)) => {
                let mut out = Vec::new();
                for item in items {
                    let GroupByItem::Expr(e) = item else {
                        return no(
                            UnminedCode::UnsupportedGrouping,
                            "ROLLUP, CUBE and GROUPING SETS group more than one way",
                        );
                    };
                    let Some((q, c)) = qualified_column(e) else {
                        return no(
                            UnminedCode::UnsupportedGrouping,
                            "GROUP BY in a joined counting wrapper must use qualified plain columns",
                        );
                    };
                    if q != src.qualifier && q != ref_.qualifier {
                        return no(
                            UnminedCode::UnsupportedGrouping,
                            "GROUP BY references an unknown table qualifier",
                        );
                    }
                    out.push((q, c));
                }
                if out.is_empty() {
                    return no(UnminedCode::UnsupportedGrouping, "GROUP BY lists no column");
                }
                Some(out)
            }
            Some(GroupBy::All) => {
                return no(
                    UnminedCode::UnsupportedGrouping,
                    "there is no explicit GROUP BY list (GROUP BY ALL)",
                );
            }
            None => None,
        };
        match (&keys, &sel.having) {
            (_, Some(having)) if !is_existence_test(having) => {
                return no(
                    UnminedCode::UnsupportedHaving,
                    "HAVING is not \"the group has a row\"; a threshold or another test drops groups",
                )
            }
            (None, None) => {
                return no(
                    UnminedCode::UnsupportedGrouping,
                    "an aggregate with no GROUP BY returns a row even when no row is listed, and nothing protects it with HAVING COUNT(*) > 0",
                )
            }
            _ => {}
        }
        for item in &sel.projection {
            let SelectItem::Expr { expr, alias } = item else {
                return no(
                    UnminedCode::UnsupportedProjection,
                    "`*` in a grouped select lists columns the query does not name",
                );
            };
            if is_row_count(expr) {
                continue;
            }
            match (&keys, qualified_column(expr)) {
                (Some(keys), Some((q, c))) if keys.contains(&(q.clone(), c.clone())) => {
                    if let Some(a) = alias {
                        let a_low = a.value.to_lowercase();
                        if a_low != c.as_str()
                            && keys.iter().any(|(_, kc)| kc.as_str() == a_low)
                        {
                            return no(
                                UnminedCode::UnsupportedGrouping,
                                "a select alias has the name of a grouped column",
                            );
                        }
                    }
                }
                _ => {
                    return no(
                        UnminedCode::UnsupportedProjection,
                        "the select list of a grouped query holds something but a grouped column or a row count",
                    )
                }
            }
        }
        Ok(())
    }

    fn check_counting_wrapper(&self, sel: &Select) -> Result<(), Decline> {
        let source = self.single_source(sel)?;
        let keys = match &sel.group_by {
            Some(_) => Some(self.key_columns(sel, &source)?),
            None => None,
        };
        match (&keys, &sel.having) {
            (_, Some(having)) if !is_existence_test(having) => {
                return no(
                    UnminedCode::UnsupportedHaving,
                    "HAVING is not \"the group has a row\"; a threshold or another test drops groups",
                )
            }
            (None, None) => {
                return no(
                    UnminedCode::UnsupportedGrouping,
                    "an aggregate with no GROUP BY returns a row even when no row is listed, and nothing protects it with HAVING COUNT(*) > 0",
                )
            }
            _ => {}
        }
        let cols = Columns::single(Some(&source.qualifier));
        for item in &sel.projection {
            let SelectItem::Expr { expr, .. } = item else {
                return no(
                    UnminedCode::UnsupportedProjection,
                    "`*` in a grouped select lists columns the query does not name",
                );
            };
            if is_row_count(expr) {
                continue;
            }
            match (&keys, column_name(expr, &cols)) {
                (Some(keys), Ok(column)) if keys.contains(&column) => {}
                _ => {
                    return no(
                        UnminedCode::UnsupportedProjection,
                        "the select list of a grouped query holds something but a grouped column or a row count",
                    )
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ duplicate keys

    fn key_columns(&self, sel: &Select, source: &Source) -> Result<Vec<Column>, Decline> {
        let Some(GroupBy::Items(items)) = &sel.group_by else {
            return no(
                UnminedCode::UnsupportedGrouping,
                "there is no explicit GROUP BY list (GROUP BY ALL, or none)",
            );
        };
        let cols = Columns::single(Some(&source.qualifier));
        let mut keys = Vec::new();
        for item in items {
            let GroupByItem::Expr(e) = item else {
                return no(
                    UnminedCode::UnsupportedGrouping,
                    "ROLLUP, CUBE and GROUPING SETS group more than one way",
                );
            };
            keys.push(column_name(e, &cols).map_err(|_| {
                Decline::new(
                    UnminedCode::UnsupportedGrouping,
                    "GROUP BY holds something that is not a plain column (an expression or a position)",
                )
            })?);
        }
        let keys = dedupe(keys);
        if keys.is_empty() {
            return no(UnminedCode::UnsupportedGrouping, "GROUP BY lists no column");
        }
        // BigQuery lets GROUP BY name a select alias: `SELECT UPPER(k) AS k .. GROUP BY k` groups
        // by the expression, not the column.
        for item in &sel.projection {
            if let SelectItem::Expr {
                expr,
                alias: Some(alias),
            } = item
            {
                let name = Column::new(alias.value.to_lowercase());
                if keys.contains(&name) && column_name(expr, &cols).ok().as_ref() != Some(&name) {
                    return no(
                        UnminedCode::UnsupportedGrouping,
                        "a select alias has the name of a grouped column, so what is grouped is not the column",
                    );
                }
            }
        }
        Ok(keys)
    }

    fn scope(&self, sel: &Select, source: &Source) -> Result<Predicate, Decline> {
        match &sel.where_clause {
            Some(w) => translate(w, &Columns::single(Some(&source.qualifier))),
            None => Ok(Predicate::True),
        }
    }

    fn unique_fact(
        &self,
        source: &Source,
        keys: Vec<Column>,
        count: &CountKind,
        scope: Predicate,
    ) -> Outcome {
        let matching = match count {
            CountKind::Rows => Matching::NullSafe,
            // COUNT(col) skips the groups where col is NULL: the NULL key is never a duplicate.
            CountKind::Column(counted) => {
                if keys.as_slice() != std::slice::from_ref(counted) {
                    return no(
                        UnminedCode::CountOfColumn,
                        "COUNT(col) skips rows where col is NULL, which for a key of several columns is a reading no fact can state",
                    );
                }
                Matching::Sql
            }
        };
        recognized(
            Fact::unique(source.relation.as_str())
                .columns(keys)
                .filter(scope)
                .matching(matching)
                .build(),
            Shape::DuplicateKey,
        )
    }

    /// `SELECT .. FROM t [WHERE f] GROUP BY k HAVING COUNT(*) > 1`.
    fn duplicate_key(&self, sel: &Select) -> Outcome {
        let source = self.single_source(sel)?;
        let keys = self.key_columns(sel, &source)?;
        let Some(having) = &sel.having else {
            return no(
                UnminedCode::UnsupportedHaving,
                "the grouping has no HAVING, so it lists every group",
            );
        };
        let Some(operand) = threshold_operand(having) else {
            return no(
                UnminedCode::UnsupportedHaving,
                "HAVING is not \"more than one row in the group\"",
            );
        };
        let count = count_kind(operand, &source.qualifier)?;
        let scope = self.scope(sel, &source)?;
        self.unique_fact(&source, keys, &count, scope)
    }

    /// `SELECT .. FROM (SELECT k, COUNT(*) AS n FROM t [WHERE f] GROUP BY k) WHERE n > 1`, the shape
    /// Dataform generates for `uniqueKey`.
    fn duplicate_key_wrapped(
        &self,
        outer: &Select,
        subquery: &Query,
        qualifier: Option<&str>,
    ) -> Outcome {
        let Some(w) = &outer.where_clause else {
            return no(
                UnminedCode::UnsupportedHaving,
                "the outer query lists every group",
            );
        };
        let conjuncts = split_and(w);
        let [only] = conjuncts.as_slice() else {
            return no(
                UnminedCode::UnrecognizedShape,
                "a further condition on the grouped rows makes the check partial",
            );
        };
        let Some(operand) = threshold_operand(only) else {
            return no(
                UnminedCode::UnsupportedHaving,
                "the outer condition is not \"the count is more than one\"",
            );
        };
        let alias = column_name(operand, &Columns::single(qualifier)).map_err(|_| {
            Decline::new(
                UnminedCode::UnsupportedHaving,
                "the tested name is not a column of the derived table",
            )
        })?;
        let SetExpr::Select(inner) = plain_query(subquery)? else {
            return no(
                UnminedCode::UnsupportedSource,
                "the derived table is not one select",
            );
        };
        select_basics(inner)?;
        if inner.having.is_some() {
            return no(
                UnminedCode::UnsupportedHaving,
                "a HAVING under the count makes the check partial",
            );
        }
        let source = self.single_source(inner)?;
        let keys = self.key_columns(inner, &source)?;
        // A projected struct can share the range variable's name. Without a schema
        // we cannot distinguish its field from a qualified reference to the count.
        let qualified = matches!(operand.unnested(), Expr::CompoundIdentifier(_));
        let mut counted = None;
        for item in &inner.projection {
            let SelectItem::Expr { expr, .. } = item else {
                return no(
                    UnminedCode::UnsupportedHaving,
                    "a wildcard can hide a conflicting name",
                );
            };
            let Some(name) = item.output_name() else {
                continue;
            };
            if qualified && qualifier.is_some_and(|q| name.eq_ignore_ascii_case(q)) {
                return no(
                    UnminedCode::UnsupportedHaving,
                    "the qualifier also names a projected column",
                );
            }
            if name.to_lowercase() == alias.as_str() && counted.replace(expr).is_some() {
                return no(
                    UnminedCode::UnsupportedHaving,
                    "the tested name is ambiguous",
                );
            }
        }
        let Some(counted) = counted else {
            return no(
                UnminedCode::UnsupportedHaving,
                "the tested name is not a COUNT of the derived table",
            );
        };
        let count = count_kind(counted, &source.qualifier)?;
        let scope = self.scope(inner, &source)?;
        self.unique_fact(&source, keys, &count, scope)
    }

    // --------------------------------------------------------------- one table, one WHERE

    fn single_table(&self, sel: &Select) -> Vec<Outcome> {
        let source = match self.single_source(sel) {
            Ok(s) => s,
            Err(d) => return vec![Err(d)],
        };
        let Some(w) = &sel.where_clause else {
            return vec![no(
                UnminedCode::NoWhere,
                "the query has no WHERE, so it lists every row",
            )];
        };
        let conjuncts = split_and(w);
        if conjuncts.iter().any(|c| is_not_in_subquery(c)) {
            return vec![no(
                UnminedCode::NotInNullSemantics,
                "NOT IN (subquery) returns nothing for every row when the subquery holds a NULL, so a passing check proves no inclusion",
            )];
        }
        let exists: Vec<usize> = conjuncts
            .iter()
            .enumerate()
            .filter(|(_, c)| not_exists_query(c).is_some())
            .map(|(i, _)| i)
            .collect();
        match exists.as_slice() {
            [] => self.row_violation(&source, &conjuncts),
            [at] => {
                let subquery = not_exists_query(conjuncts[*at]).expect("checked above");
                let others: Vec<&Expr> = conjuncts
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| i != at)
                    .map(|(_, c)| *c)
                    .collect();
                self.not_exists(&source, &others, subquery)
            }
            _ => vec![no(
                UnminedCode::UnrecognizedShape,
                "more than one NOT EXISTS in one query",
            )],
        }
    }

    /// `SELECT .. FROM t WHERE <violation>`: the listed rows are those where the condition is TRUE.
    fn row_violation(&self, source: &Source, conjuncts: &[&Expr]) -> Vec<Outcome> {
        let cols = Columns::single(Some(&source.qualifier));
        let null_tests: Vec<usize> = conjuncts
            .iter()
            .enumerate()
            .filter(|(_, c)| null_test_columns(c, &cols).is_some())
            .map(|(i, _)| i)
            .collect();
        // One conjunct that tests columns for NULL, and filters beside it: every column of the
        // test is non-null in the rows the other conjuncts select.
        if let [at] = null_tests.as_slice() {
            let columns = null_test_columns(conjuncts[*at], &cols).expect("checked above");
            let others: Vec<&Expr> = conjuncts
                .iter()
                .enumerate()
                .filter(|(i, _)| i != at)
                .map(|(_, c)| *c)
                .collect();
            let filter = match conjunction(&others, &cols) {
                Ok(f) => f,
                Err(d) => return vec![Err(d)],
            };
            return columns
                .into_iter()
                .map(|c| {
                    recognized(
                        Fact::not_null(source.relation.as_str(), c)
                            .filter(filter.clone())
                            .build(),
                        Shape::NullCheck,
                    )
                })
                .collect();
        }
        // A single OR: no row may make any disjunct TRUE, so each disjunct is its own fact.
        if let [single] = conjuncts {
            if matches!(
                single.unnested(),
                Expr::BinaryOp {
                    op: BinaryOperator::Or,
                    ..
                }
            ) {
                return disjuncts(single)
                    .into_iter()
                    .map(|d| self.violating(source, d, &cols))
                    .collect();
            }
        }
        match conjunction(conjuncts, &cols) {
            Ok(violation) => vec![recognized(
                Fact::row_predicate(source.relation.as_str(), violation.negate())
                    .unknown_permitted()
                    .build(),
                Shape::RowViolation,
            )],
            Err(d) => vec![Err(d)],
        }
    }

    /// The fact that `violation` is never TRUE: `NOT violation` is not FALSE.
    fn violating(&self, source: &Source, violation: &Expr, cols: &Columns<'_>) -> Outcome {
        if let Some(columns) = null_test_columns(violation, cols) {
            if let [column] = columns.as_slice() {
                return recognized(
                    Fact::not_null(source.relation.as_str(), column.clone()).build(),
                    Shape::NullCheck,
                );
            }
        }
        let predicate = translate(violation, cols)?;
        recognized(
            Fact::row_predicate(source.relation.as_str(), predicate.negate())
                .unknown_permitted()
                .build(),
            Shape::RowViolation,
        )
    }

    // ---------------------------------------------------------------------- anti-joins

    /// The facts of "no child row in `child_conjuncts` lacks a `matching` parent".
    ///
    /// * `Matching::NullSafe` (`IS NOT DISTINCT FROM`): a `NULL` child key matches a `NULL` parent
    ///   key, so a child row is listed only when no parent agrees. The inclusion is the whole
    ///   fact, over exactly the child filter written. A `c.k IS NOT NULL` there is a real filter.
    /// * `Matching::Sql` (`=`): a child row with a `NULL` key matches nothing and is listed, so
    ///   each key column is also non-null, in the child scope. A `c.k IS NOT NULL` conjunct on a
    ///   key column is the generator's `MATCH SIMPLE` guard: such a row is exempt from an `Sql`
    ///   inclusion anyway, so the guard is dropped from the inclusion's scope, and the guarded
    ///   column gets no not-null fact (it would be vacuous in the scope that guards it). A guard
    ///   on one column of a composite key does not exempt the others, so those keep theirs. Every
    ///   other child conjunct stays in the scope.
    fn inclusion_facts(
        &self,
        child: &Source,
        parent: &Source,
        keys: &KeyMatch,
        child_scope: &ChildScope<'_, '_>,
        parent_filter: Predicate,
        shape: Shape,
    ) -> Result<Vec<Outcome>, Decline> {
        let KeyMatch { pairs, matching } = keys;
        let matching = *matching;
        let ChildScope {
            conjuncts: child_conjuncts,
            cols: child_cols,
        } = child_scope;
        let child_columns: Vec<Column> = pairs.iter().map(|(c, _)| c.clone()).collect();
        let parent_columns: Vec<Column> = pairs.iter().map(|(_, p)| p.clone()).collect();
        let child_filter = conjunction(child_conjuncts, child_cols)?;
        let (inclusion_filter, guarded) = if matching == Matching::Sql {
            let (guarded, rest) = split_guards(child_conjuncts, &child_columns, child_cols);
            (conjunction(&rest, child_cols)?, guarded)
        } else {
            (child_filter.clone(), Vec::new())
        };
        let mut out = vec![recognized(
            Fact::inclusion(child.relation.as_str(), child_columns.clone())
                .references(parent.relation.as_str(), parent_columns)
                .child_filter(inclusion_filter)
                .parent_filter(parent_filter)
                .matching(matching)
                .build(),
            shape,
        )];
        if matching == Matching::Sql {
            for column in dedupe(child_columns) {
                if guarded.contains(&column) {
                    continue;
                }
                out.push(recognized(
                    Fact::not_null(child.relation.as_str(), column)
                        .filter(child_filter.clone())
                        .build(),
                    shape,
                ));
            }
        }
        Ok(out)
    }

    /// `child LEFT JOIN parent ON child.k = parent.k [AND parent filter] WHERE parent.k IS NULL
    /// [AND child filter]`.
    fn anti_join(&self, sel: &Select, relation: &TableFactor, join: &Join) -> Vec<Outcome> {
        let result = (|| -> Result<Vec<Outcome>, Decline> {
            if join.kind != JoinKind::Left || join.natural {
                return no(
                    UnminedCode::UnsupportedSource,
                    "only a LEFT JOIN, not natural, is read as an anti-join",
                );
            }
            let child = self.source(relation)?;
            let parent = self.source(&join.relation)?;
            if child.qualifier == parent.qualifier {
                return no(
                    UnminedCode::UnsupportedSource,
                    "both sides of the join have the same name, so columns cannot be told apart",
                );
            }
            let mut pairs: Vec<(Column, Column)> = Vec::new();
            let parent_filter = match &join.constraint {
                JoinConstraint::On(on) => {
                    let mut residual: Vec<&Expr> = Vec::new();
                    for conjunct in split_and(on) {
                        match key_pair(conjunct, &child.qualifier, &parent.qualifier) {
                            Some(pair) => pairs.push(pair),
                            None => residual.push(conjunct),
                        }
                    }
                    conjunction(&residual, &Columns::qualified(&parent.qualifier)).map_err(
                        |d| {
                            remap(
                                d,
                                UnminedCode::NonKeyJoinCondition,
                                "the ON clause holds a condition that is neither a column equality nor a filter on the joined table alone",
                            )
                        },
                    )?
                }
                JoinConstraint::Using(columns) => {
                    for c in columns {
                        let c = Column::new(c.value.to_lowercase());
                        pairs.push((c.clone(), c));
                    }
                    Predicate::True
                }
                JoinConstraint::None => {
                    return no(
                        UnminedCode::NonKeyJoinCondition,
                        "the join has no condition",
                    )
                }
            };
            if pairs.is_empty() {
                return no(
                    UnminedCode::NonKeyJoinCondition,
                    "the join matches on no plain column equality",
                );
            }
            let Some(w) = &sel.where_clause else {
                return no(
                    UnminedCode::NoWhere,
                    "the query has no WHERE, so it lists matched rows too",
                );
            };
            let mut markers = 0;
            let mut child_conjuncts: Vec<&Expr> = Vec::new();
            for conjunct in split_and(w) {
                if is_not_in_subquery(conjunct) {
                    return no(
                        UnminedCode::NotInNullSemantics,
                        "NOT IN (subquery) returns nothing when the subquery holds a NULL",
                    );
                }
                match parent_is_null(conjunct, &parent.qualifier) {
                    Some(column) => {
                        // A matched row has the matched key non-null; any other parent column can
                        // be NULL in a matched row, so `IS NULL` on it lists matches too.
                        if !pairs.iter().any(|(_, p)| *p == column) {
                            return no(
                                UnminedCode::ParentColumnNotJoinKey,
                                "the NULL test is on a joined column that is not a join key, which a matched row can also have NULL",
                            );
                        }
                        markers += 1;
                    }
                    None => child_conjuncts.push(conjunct),
                }
            }
            if markers == 0 {
                return no(
                    UnminedCode::UnrecognizedShape,
                    "there is no `joined.key IS NULL` test, so matched rows are listed too",
                );
            }
            self.inclusion_facts(
                &child,
                &parent,
                &KeyMatch {
                    pairs,
                    matching: Matching::Sql,
                },
                &ChildScope {
                    conjuncts: &child_conjuncts,
                    cols: Columns::qualified(&child.qualifier),
                },
                parent_filter,
                Shape::AntiJoin,
            )
        })();
        result.unwrap_or_else(|d| vec![Err(d)])
    }

    /// `src [INNER] JOIN ref ON s.k = r.k [AND ...] WHERE (s.c IS DISTINCT FROM r.c [OR ...])`
    /// (also accepting `IS NOT DISTINCT FROM` keys, `USING`, `!=`/`<>` when guarded in both
    /// NULL directions or by `IS NOT NULL` scope conjuncts on both sides, and extra single-table
    /// scope conjuncts in `ON` or `WHERE`).
    fn column_agreement(&self, sel: &Select, relation: &TableFactor, join: &Join) -> Vec<Outcome> {
        let result = (|| -> Result<Vec<Outcome>, Decline> {
            if join.kind != JoinKind::Inner || join.natural {
                return no(
                    UnminedCode::UnsupportedSource,
                    "only a LEFT JOIN anti-join or non-natural INNER JOIN column agreement is read",
                );
            }
            let src = self.source(relation)?;
            let ref_ = self.source(&join.relation)?;
            if src.qualifier == ref_.qualifier {
                return no(
                    UnminedCode::UnsupportedSource,
                    "both sides of the join have the same name, so columns cannot be told apart",
                );
            }
            let Some(w) = &sel.where_clause else {
                return no(
                    UnminedCode::NoWhere,
                    "the query has no WHERE, so it lists agreeing rows too",
                );
            };
            let mut key_pairs: Vec<(Column, Column)> = Vec::new();
            let mut key_matchings: Vec<Matching> = Vec::new();
            let mut src_filters: Vec<Predicate> = Vec::new();
            let mut ref_filters: Vec<Predicate> = Vec::new();
            match &join.constraint {
                JoinConstraint::On(on) => {
                    for conjunct in split_and(on) {
                        if let Some((sk, rk, m)) =
                            correlation(conjunct, &src.qualifier, &ref_.qualifier)
                        {
                            key_pairs.push((sk, rk));
                            key_matchings.push(m);
                        } else if let Ok(p) =
                            translate(conjunct, &Columns::qualified(&src.qualifier))
                        {
                            src_filters.push(p);
                        } else if let Ok(p) =
                            translate(conjunct, &Columns::qualified(&ref_.qualifier))
                        {
                            ref_filters.push(p);
                        } else {
                            return no(
                                UnminedCode::NonKeyJoinCondition,
                                "the ON clause holds a condition that is neither a plain column match nor a single-table scope filter",
                            );
                        }
                    }
                }
                JoinConstraint::Using(columns) => {
                    for c in columns {
                        let c = Column::new(c.value.to_lowercase());
                        key_pairs.push((c.clone(), c));
                        key_matchings.push(Matching::Sql);
                    }
                }
                JoinConstraint::None => {
                    return no(
                        UnminedCode::NonKeyJoinCondition,
                        "the join has no condition",
                    )
                }
            }
            if key_pairs.is_empty() {
                return no(
                    UnminedCode::NonKeyJoinCondition,
                    "the join matches on no plain column equality",
                );
            }
            let key_matching = key_matchings[0];
            if key_matchings.iter().any(|m| *m != key_matching) {
                return no(
                    UnminedCode::NonKeyJoinCondition,
                    "the join matches some key columns with = and others with IS NOT DISTINCT FROM, which one column agreement cannot state",
                );
            }

            let mut agreement_conjunct: Option<AgreementClause> = None;
            for conjunct in split_and(w) {
                if is_not_in_subquery(conjunct) {
                    return no(
                        UnminedCode::NotInNullSemantics,
                        "NOT IN (subquery) returns nothing when the subquery holds a NULL",
                    );
                }
                match parse_agreement_clause(conjunct, &src.qualifier, &ref_.qualifier) {
                    Some(Ok(clause)) => {
                        if agreement_conjunct.is_some() {
                            return no(
                                UnminedCode::UnsupportedPredicate,
                                "multiple separate disagreement conjuncts require all columns to disagree simultaneously rather than any column",
                            );
                        }
                        agreement_conjunct = Some(clause);
                    }
                    Some(Err(decline)) => return Err(decline),
                    None => {
                        if let Ok(p) = translate(conjunct, &Columns::qualified(&src.qualifier)) {
                            src_filters.push(p);
                        } else if let Ok(p) =
                            translate(conjunct, &Columns::qualified(&ref_.qualifier))
                        {
                            ref_filters.push(p);
                        } else {
                            return no(
                                UnminedCode::UnsupportedSource,
                                "only a LEFT JOIN anti-join or INNER JOIN column agreement is read",
                            );
                        }
                    }
                }
            }
            let Some(clause) = agreement_conjunct else {
                return no(
                    UnminedCode::UnsupportedSource,
                    "only a LEFT JOIN anti-join or INNER JOIN column agreement is read",
                );
            };
            let src_filter = if src_filters.is_empty() {
                Predicate::True
            } else {
                Predicate::all(src_filters).normalized()
            };
            let ref_filter = if ref_filters.is_empty() {
                Predicate::True
            } else {
                Predicate::all(ref_filters).normalized()
            };
            let src_filter_terms = top_level_conjuncts(&src_filter);
            let ref_filter_terms = top_level_conjuncts(&ref_filter);

            // Any `!=` / `<>` pair not guarded in the OR clause must have `IS NOT NULL` on both
            // sides in the scope filters; otherwise NULL mismatches would be silently skipped.
            let mut col_pairs = clause.null_safe_pairs;
            for (sc, rc) in clause.unguarded_neq_pairs {
                let s_nn = Predicate::is_not_null(kumosql_facts::col(sc.clone())).normalized();
                let r_nn = Predicate::is_not_null(kumosql_facts::col(rc.clone())).normalized();
                if src_filter_terms.contains(&s_nn) && ref_filter_terms.contains(&r_nn) {
                    col_pairs.push((sc, rc));
                } else {
                    return no(
                        UnminedCode::UnsupportedPredicate,
                        "`!=` or `<>` skips comparisons where either side is NULL, so it does not establish null-safe column agreement; use `IS DISTINCT FROM` or guard both NULL directions",
                    );
                }
            }
            let (source_keys, reference_keys): (Vec<Column>, Vec<Column>) =
                key_pairs.into_iter().unzip();
            let (source_columns, reference_columns): (Vec<Column>, Vec<Column>) =
                col_pairs.into_iter().unzip();
            Ok(vec![recognized(
                Fact::column_agreement(src.relation.as_str(), source_keys, source_columns)
                    .with_reference(ref_.relation.as_str(), reference_keys, reference_columns)
                    .source_filter(src_filter)
                    .reference_filter(ref_filter)
                    .key_matching(key_matching)
                    .build(),
                Shape::ColumnAgreement,
            )])
        })();
        result.unwrap_or_else(|d| vec![Err(d)])
    }

    /// `FROM child WHERE NOT EXISTS (SELECT .. FROM parent WHERE parent.k = child.k [AND ..])`.
    fn not_exists(&self, child: &Source, others: &[&Expr], subquery: &Query) -> Vec<Outcome> {
        let result = (|| -> Result<Vec<Outcome>, Decline> {
            let SetExpr::Select(inner) = plain_query(subquery)? else {
                return no(
                    UnminedCode::UnsupportedSource,
                    "the NOT EXISTS subquery is not one select",
                );
            };
            select_basics(inner)?;
            if inner.group_by.is_some() || inner.having.is_some() {
                return no(
                    UnminedCode::UnsupportedSelect,
                    "the NOT EXISTS subquery groups its rows",
                );
            }
            if !inner.projection.iter().all(simple_exists_item)
                || !subquery.order_by.iter().all(|o| {
                    simple_exists_expr(&o.expr) && o.collate.as_ref().is_none_or(simple_exists_expr)
                })
            {
                return no(
                    UnminedCode::UnsupportedProjection,
                    "the NOT EXISTS select list or ordering may aggregate empty input",
                );
            }
            let parent = self.single_source(inner)?;
            if parent.qualifier == child.qualifier {
                return no(
                    UnminedCode::UnsupportedSource,
                    "the subquery and the outer query use the same name, so columns cannot be told apart",
                );
            }
            let Some(w) = &inner.where_clause else {
                return no(
                    UnminedCode::NonKeyJoinCondition,
                    "the NOT EXISTS subquery is not correlated",
                );
            };
            let mut pairs: Vec<(Column, Column)> = Vec::new();
            let mut matchings: Vec<Matching> = Vec::new();
            let mut residual: Vec<&Expr> = Vec::new();
            for conjunct in split_and(w) {
                match correlation(conjunct, &child.qualifier, &parent.qualifier) {
                    Some((child_column, parent_column, matching)) => {
                        pairs.push((child_column, parent_column));
                        matchings.push(matching);
                    }
                    None => residual.push(conjunct),
                }
            }
            let Some(&matching) = matchings.first() else {
                return no(
                    UnminedCode::NonKeyJoinCondition,
                    "the subquery is correlated by no plain column equality",
                );
            };
            // `=` and `IS NOT DISTINCT FROM` differ on NULL, and an inclusion has one matching
            // for all its columns: a mixture is not a fact, so it is not approximated by either.
            if matchings.iter().any(|m| *m != matching) {
                return no(
                    UnminedCode::NonKeyJoinCondition,
                    "the subquery matches some key columns with = and others with IS NOT DISTINCT FROM, which one inclusion cannot state",
                );
            }
            let parent_filter =
                conjunction(&residual, &Columns::qualified(&parent.qualifier)).map_err(|d| {
                    remap(
                        d,
                        UnminedCode::NonKeyJoinCondition,
                        "the subquery holds a condition that is neither a column equality with the outer table nor a filter on its own table alone",
                    )
                })?;
            self.inclusion_facts(
                child,
                &parent,
                &KeyMatch { pairs, matching },
                &ChildScope {
                    conjuncts: others,
                    cols: Columns::single(Some(&child.qualifier)),
                },
                parent_filter,
                Shape::NotExists,
            )
        })();
        result.unwrap_or_else(|d| vec![Err(d)])
    }

    // ------------------------------------------------------------------------- EXCEPT

    /// One side of an `EXCEPT`: its table, the columns it selects in order, and its filter.
    fn except_side(&self, s: &SetExpr) -> Result<(Source, Vec<Column>, Predicate), Decline> {
        let sel = match s {
            SetExpr::Select(sel) => sel,
            SetExpr::Query(q) => match plain_query(q)? {
                SetExpr::Select(sel) => sel,
                _ => {
                    return no(
                        UnminedCode::UnsupportedSetOperation,
                        "a side of EXCEPT is not one select",
                    )
                }
            },
            _ => {
                return no(
                    UnminedCode::UnsupportedSetOperation,
                    "a side of EXCEPT is not one select",
                )
            }
        };
        select_basics(sel)?;
        if sel.group_by.is_some() || sel.having.is_some() {
            return no(
                UnminedCode::UnsupportedSelect,
                "a side of EXCEPT groups its rows",
            );
        }
        let source = self.single_source(sel)?;
        let cols = Columns::single(Some(&source.qualifier));
        let mut columns = Vec::new();
        for item in &sel.projection {
            let SelectItem::Expr { expr, .. } = item else {
                return no(
                    UnminedCode::UnsupportedProjection,
                    "`*` selects columns the query does not name, so they cannot be matched",
                );
            };
            columns.push(column_name(expr, &cols).map_err(|_| {
                Decline::new(
                    UnminedCode::UnsupportedProjection,
                    "a side of EXCEPT selects something that is not a plain column",
                )
            })?);
        }
        if columns.is_empty() {
            return no(UnminedCode::UnsupportedProjection, "no column is selected");
        }
        let filter = self.scope(sel, &source)?;
        Ok((source, columns, filter))
    }

    /// `child-select EXCEPT DISTINCT parent-select`: the child tuples with no null-safe equal
    /// among the parent tuples. `EXCEPT ALL`: the tuples the child has more often.
    fn except(&self, quantifier: SetQuantifier, left: &SetExpr, right: &SetExpr) -> Outcome {
        let (shape, bag) = match quantifier {
            SetQuantifier::Distinct => (Shape::ExceptDistinct, false),
            SetQuantifier::All => (Shape::ExceptAll, true),
            SetQuantifier::None => {
                return no(
                    UnminedCode::UnsupportedSetOperation,
                    "EXCEPT without DISTINCT or ALL",
                )
            }
        };
        let (child, child_columns, child_filter) = self.except_side(left)?;
        let (parent, parent_columns, parent_filter) = self.except_side(right)?;
        if child_columns.len() != parent_columns.len() {
            return no(
                UnminedCode::UnsupportedSetOperation,
                "the two sides of EXCEPT select different numbers of columns",
            );
        }
        let builder = Fact::inclusion(child.relation.as_str(), child_columns)
            .references(parent.relation.as_str(), parent_columns)
            .child_filter(child_filter)
            .parent_filter(parent_filter)
            // Set operations compare rows with IS NOT DISTINCT FROM.
            .matching(Matching::NullSafe);
        recognized(if bag { builder.bag() } else { builder }.build(), shape)
    }
}

// --------------------------------------------------------------------------- small readers

/// `NOT EXISTS (subquery)`: the subquery.
fn not_exists_query(e: &Expr) -> Option<&Query> {
    match e.unnested() {
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => match expr.unnested() {
            Expr::Exists(q) => Some(q),
            _ => None,
        },
        _ => None,
    }
}

/// `x NOT IN (subquery)` or `NOT (x IN (subquery))`.
fn is_not_in_subquery(e: &Expr) -> bool {
    match e.unnested() {
        Expr::InSubquery { negated, .. } => *negated,
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => matches!(expr.unnested(), Expr::InSubquery { negated: false, .. }),
        _ => false,
    }
}

/// The operands of an `OR` chain.
fn disjuncts(e: &Expr) -> Vec<&Expr> {
    match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Or,
            right,
        } => {
            let mut out = disjuncts(left);
            out.extend(disjuncts(right));
            out
        }
        other => vec![other],
    }
}

/// The columns of `a IS NULL [OR b IS NULL ...]`, or `None` when `e` is anything else.
fn null_test_columns(e: &Expr, cols: &Columns<'_>) -> Option<Vec<Column>> {
    let mut out = Vec::new();
    for d in disjuncts(e) {
        match d.unnested() {
            Expr::IsNull {
                expr,
                negated: false,
            } => out.push(column_name(expr, cols).ok()?),
            _ => return None,
        }
    }
    Some(dedupe(out))
}

/// `qualifier.column` of a column reference, lower-cased.
fn qualified_column(e: &Expr) -> Option<(String, Column)> {
    match e.unnested() {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => Some((
            parts[0].value.to_lowercase(),
            Column::new(parts[1].value.to_lowercase()),
        )),
        _ => None,
    }
}

/// `child.a = parent.b` (either way round): `(a, b)`.
fn key_pair(e: &Expr, child: &str, parent: &str) -> Option<(Column, Column)> {
    match correlation(e, child, parent)? {
        (c, p, Matching::Sql) => Some((c, p)),
        _ => None,
    }
}

/// `child.a = parent.b` ([`Matching::Sql`]) or `child.a IS NOT DISTINCT FROM parent.b`
/// ([`Matching::NullSafe`]), either way round: `(a, b, matching)`. `IS DISTINCT FROM` and every
/// other operator are not a match.
fn correlation(e: &Expr, child: &str, parent: &str) -> Option<(Column, Column, Matching)> {
    let (left, right, matching) = match e.unnested() {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => (left, right, Matching::Sql),
        Expr::IsDistinctFrom {
            left,
            right,
            negated: true,
        } => (left, right, Matching::NullSafe),
        _ => return None,
    };
    let (lq, lc) = qualified_column(left)?;
    let (rq, rc) = qualified_column(right)?;
    if lq == child && rq == parent {
        Some((lc, rc, matching))
    } else if lq == parent && rq == child {
        Some((rc, lc, matching))
    } else {
        None
    }
}

/// `column IS NOT NULL` (or `NOT (column IS NULL)`): the column.
fn not_null_test_column(e: &Expr, cols: &Columns<'_>) -> Option<Column> {
    match e.unnested() {
        Expr::IsNull {
            expr,
            negated: true,
        } => column_name(expr, cols).ok(),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => match expr.unnested() {
            Expr::IsNull {
                expr,
                negated: false,
            } => column_name(expr, cols).ok(),
            _ => None,
        },
        _ => None,
    }
}

/// Splits child conjuncts into the `key IS NOT NULL` guards on columns of `keys` (the columns
/// they guard) and everything else.
fn split_guards<'e>(
    conjuncts: &[&'e Expr],
    keys: &[Column],
    cols: &Columns<'_>,
) -> (Vec<Column>, Vec<&'e Expr>) {
    let mut guarded = Vec::new();
    let mut rest = Vec::new();
    for conjunct in conjuncts {
        match not_null_test_column(conjunct, cols) {
            Some(column) if keys.contains(&column) => guarded.push(column),
            _ => rest.push(*conjunct),
        }
    }
    (guarded, rest)
}

/// `parent.column IS NULL`: the column.
fn parent_is_null(e: &Expr, parent: &str) -> Option<Column> {
    match e.unnested() {
        Expr::IsNull {
            expr,
            negated: false,
        } => {
            let (q, c) = qualified_column(expr)?;
            (q == parent).then_some(c)
        }
        _ => None,
    }
}

struct AgreementClause {
    null_safe_pairs: Vec<(Column, Column)>,
    unguarded_neq_pairs: Vec<(Column, Column)>,
}

fn orient_pair(left: &Expr, right: &Expr, src: &str, ref_: &str) -> Option<(Column, Column)> {
    let (lq, lc) = qualified_column(left)?;
    let (rq, rc) = qualified_column(right)?;
    if lq == src && rq == ref_ {
        Some((lc, rc))
    } else if lq == ref_ && rq == src {
        Some((rc, lc))
    } else {
        None
    }
}

/// Parses `(s.c IS NULL AND r.d IS NOT NULL)` or `(s.c IS NOT NULL AND r.d IS NULL)`
/// returning `Some(((s_col, r_col), src_is_null))`.
fn null_mismatch_pair(e: &Expr, src: &str, ref_: &str) -> Option<((Column, Column), bool)> {
    let parts = split_and(e);
    let [a, b] = parts.as_slice() else {
        return None;
    };
    let read_nullness = |x: &Expr| -> Option<(String, Column, bool)> {
        match x.unnested() {
            Expr::IsNull { expr, negated } => {
                let (q, c) = qualified_column(expr)?;
                Some((q, c, !negated))
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => match expr.unnested() {
                Expr::IsNull {
                    expr,
                    negated: false,
                } => {
                    let (q, c) = qualified_column(expr)?;
                    Some((q, c, false))
                }
                _ => None,
            },
            _ => None,
        }
    };
    let (aq, ac, a_null) = read_nullness(a)?;
    let (bq, bc, b_null) = read_nullness(b)?;
    if a_null == b_null {
        return None;
    }
    if aq == src && bq == ref_ {
        Some(((ac, bc), a_null))
    } else if aq == ref_ && bq == src {
        Some(((bc, ac), b_null))
    } else {
        None
    }
}

/// Recognizes an OR-chain (or single comparison) of cross-table column disagreements:
/// - `s.c IS DISTINCT FROM r.c` or `NOT (s.c IS NOT DISTINCT FROM r.c)` -> null-safe pair
/// - `s.c != r.c` / `s.c <> r.c`: promoted to null-safe if BOTH `(s.c IS NULL AND r.c IS NOT NULL)`
///   and `(s.c IS NOT NULL AND r.c IS NULL)` appear in the same OR-chain; otherwise recorded in
///   `unguarded_neq_pairs` so the caller can require `IS NOT NULL` scope conjuncts on both sides
///   or decline cleanly.
///
/// Returns `None` if `e` contains no cross-table disagreement disjuncts at all (so it may be a
/// single-table scope filter or an unrelated clause).
fn parse_agreement_clause(
    e: &Expr,
    src: &str,
    ref_: &str,
) -> Option<Result<AgreementClause, Decline>> {
    let mut null_safe_pairs = Vec::new();
    let mut neq_pairs = Vec::new();
    let mut src_null_guards = std::collections::BTreeSet::new();
    let mut ref_null_guards = std::collections::BTreeSet::new();
    let mut saw_any = false;
    let mut saw_other = false;

    for d in disjuncts(e) {
        match d.unnested() {
            Expr::IsDistinctFrom {
                left,
                right,
                negated: false,
            } => {
                if let Some(pair) = orient_pair(left, right, src, ref_) {
                    null_safe_pairs.push(pair);
                    saw_any = true;
                } else {
                    saw_other = true;
                }
            }
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr,
            } => {
                if let Expr::IsDistinctFrom {
                    left,
                    right,
                    negated: true,
                } = expr.unnested()
                {
                    if let Some(pair) = orient_pair(left, right, src, ref_) {
                        null_safe_pairs.push(pair);
                        saw_any = true;
                    } else {
                        saw_other = true;
                    }
                } else {
                    saw_other = true;
                }
            }
            Expr::BinaryOp {
                left,
                op: BinaryOperator::NotEq,
                right,
            } => {
                if let Some(pair) = orient_pair(left, right, src, ref_) {
                    neq_pairs.push(pair);
                    saw_any = true;
                } else {
                    saw_other = true;
                }
            }
            _ => {
                if let Some((pair, src_is_null)) = null_mismatch_pair(d, src, ref_) {
                    if src_is_null {
                        src_null_guards.insert(pair);
                    } else {
                        ref_null_guards.insert(pair);
                    }
                    saw_any = true;
                } else {
                    saw_other = true;
                }
            }
        }
    }
    if !saw_any {
        return None;
    }
    if saw_other {
        return Some(no(
            UnminedCode::UnsupportedPredicate,
            "the disagreement condition mixes column comparisons with an unsupported disjunct",
        ));
    }
    let mut unguarded_neq_pairs = Vec::new();
    for pair in neq_pairs {
        let g1 = src_null_guards.remove(&pair);
        let g2 = ref_null_guards.remove(&pair);
        if g1 && g2 {
            null_safe_pairs.push(pair);
        } else if g1 || g2 {
            return Some(no(
                UnminedCode::UnsupportedPredicate,
                "`!=` or `<>` only guards one NULL direction, so NULL mismatches on the other side would be skipped",
            ));
        } else {
            unguarded_neq_pairs.push(pair);
        }
    }
    if !src_null_guards.is_empty() || !ref_null_guards.is_empty() {
        return Some(no(
            UnminedCode::UnsupportedPredicate,
            "a NULL-mismatch guard has no matching `!=` or `<>` column comparison",
        ));
    }
    Some(Ok(AgreementClause {
        null_safe_pairs,
        unguarded_neq_pairs,
    }))
}

fn top_level_conjuncts(p: &Predicate) -> std::collections::BTreeSet<Predicate> {
    let mut out = std::collections::BTreeSet::new();
    fn push(p: &Predicate, out: &mut std::collections::BTreeSet<Predicate>) {
        match p {
            Predicate::True => {}
            Predicate::And { operands } => {
                for o in operands {
                    push(o, out);
                }
            }
            other => {
                out.insert(other.clone());
            }
        }
    }
    push(p, &mut out);
    out
}
