//! Source-preserving fixes for three SQLFluff style rules, read with the KumoSQL parser.
//!
//! * `AM05` (`fully_qualify_join_types = inner`): a bare `JOIN` becomes `INNER JOIN`. `NATURAL JOIN`
//!   is left alone.
//! * `ST09` (`preferred_first_table_in_join_clause = earlier`): in a join's `ON`, a comparison of
//!   two qualified columns (`b.x = a.x`) whose left source comes later in the `FROM` than its right
//!   one has its operands swapped, and `<`, `<=`, `>`, `>=` turned around. Only comparisons reached
//!   through `AND`, `OR` and parentheses are looked at, and a select whose sources share a name is
//!   left alone.
//! * `AM06` (`group_by_and_order_by_style = consistent`): the statement's `GROUP BY` and `ORDER BY`
//!   references (window and aggregate `ORDER BY` excluded) all take the style the first one has. A
//!   position becomes the column it points at, and a column becomes its position, only where the
//!   select list makes that certain (see [`am06`]); one reference that cannot be converted leaves
//!   the whole statement unchanged.
//!
//! Every fix edits only the bytes it changes, so comments and layout stay as written, and the
//! result is parsed again and compared with the input's tree before it is returned.

use std::collections::HashMap;

use kumosql_sql::ast::*;
use kumosql_sql::parser::{parse_script, TokenRole};
use kumosql_sql::token::{tokenize_with_trivia, Punct, Span, TokenKind};
use kumosql_sql::{parse_statement, parse_statement_with_spans, BoundSourceMap};

/// Apply the fix for `rule` to one statement. `None` when the rule is not one of these three, the
/// SQL does not parse, nothing needs fixing, or the fix cannot be made with certainty.
pub(super) fn apply(sql: &str, rule: &str) -> Option<String> {
    match rule.to_ascii_uppercase().as_str() {
        "AM05" => am05(sql),
        "ST09" => st09(sql),
        "AM06" => am06(sql),
        _ => None,
    }
}

use super::splice;

/// `upper`, `lower` or capitalised, following how `like` is written.
fn same_case(word: &str, like: &str) -> String {
    if like.chars().all(|c| !c.is_ascii_lowercase()) {
        word.to_ascii_uppercase()
    } else if like.chars().all(|c| !c.is_ascii_uppercase()) {
        word.to_ascii_lowercase()
    } else {
        let lower = word.to_ascii_lowercase();
        let mut chars = lower.chars();
        chars
            .next()
            .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
            .unwrap_or_default()
    }
}

// ------------------------------------------------------------------------ AM05

fn am05(sql: &str) -> Option<String> {
    let script = parse_script(sql).ok()?;
    if script.statements.len() != 1 {
        return None;
    }
    let mut edits = Vec::new();
    for (i, token) in script.tokens.iter().enumerate() {
        if !token.is_keyword("JOIN") || script.roles[i] != TokenRole::Keyword {
            continue;
        }
        let qualified = i.checked_sub(1).is_some_and(|p| {
            [
                "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "OUTER", "NATURAL",
            ]
            .iter()
            .any(|k| script.tokens[p].is_keyword(k))
        });
        if !qualified {
            let at = Span::new(token.span.start, token.span.start);
            edits.push((at, format!("{} ", same_case("INNER", &token.text))));
        }
    }
    let fixed = splice(sql, edits)?;
    (parse_statement(&fixed).ok()? == script.statements.into_iter().next()?).then_some(fixed)
}

// ------------------------------------------------------------------------ ST09

fn flipped(op: BinaryOperator) -> Option<BinaryOperator> {
    Some(match op {
        BinaryOperator::Eq => BinaryOperator::Eq,
        BinaryOperator::NotEq => BinaryOperator::NotEq,
        BinaryOperator::Lt => BinaryOperator::Gt,
        BinaryOperator::Gt => BinaryOperator::Lt,
        BinaryOperator::LtEq => BinaryOperator::GtEq,
        BinaryOperator::GtEq => BinaryOperator::LtEq,
        _ => return None,
    })
}

fn punct_text(op: BinaryOperator, written: Punct) -> &'static str {
    match (op, written) {
        (BinaryOperator::NotEq, Punct::LtGt) => "<>",
        _ => op.as_str(),
    }
}

/// The FROM item names in source order; `None` when two share a name.
fn source_order(from: &[TableWithJoins]) -> Option<HashMap<String, usize>> {
    fn twj(t: &TableWithJoins, out: &mut Vec<String>) {
        factor(&t.relation, out);
        for join in &t.joins {
            factor(&join.relation, out);
        }
    }
    fn factor(f: &TableFactor, out: &mut Vec<String>) {
        match f {
            TableFactor::NestedJoin { table, alias: None } => twj(table, out),
            _ => out.extend(crate::cleanup::factor_name(f).map(|name| name.to_ascii_lowercase())),
        }
    }
    let mut names = Vec::new();
    for t in from {
        twj(t, &mut names);
    }
    let mut order = HashMap::new();
    for (i, name) in names.into_iter().enumerate() {
        if order.insert(name, i).is_some() {
            return None;
        }
    }
    Some(order)
}

fn st09_join_conditions<'a>(t: &'a TableWithJoins, out: &mut Vec<&'a Expr>) {
    let nested = |f: &'a TableFactor, out: &mut Vec<&'a Expr>| {
        if let TableFactor::NestedJoin { table, .. } = f {
            st09_join_conditions(table, out);
        }
    };
    nested(&t.relation, out);
    for join in &t.joins {
        nested(&join.relation, out);
        if let JoinConstraint::On(on) = &join.constraint {
            out.push(on);
        }
    }
}

fn st09_compare<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Nested(inner) => st09_compare(inner, out),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And | BinaryOperator::Or,
            right,
        } => {
            st09_compare(left, out);
            st09_compare(right, out);
        }
        Expr::BinaryOp { .. } => out.push(expr),
        _ => {}
    }
}

fn qualifier(expr: &Expr) -> Option<String> {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            Some(parts[0].value.to_ascii_lowercase())
        }
        _ => None,
    }
}

fn st09_edits(
    sql: &str,
    select: &Select,
    bound: &BoundSourceMap<'_>,
    tokens: &[kumosql_sql::Token],
    edits: &mut Vec<(Span, String)>,
) {
    let Some(order) = source_order(&select.from) else {
        return;
    };
    let mut conditions = Vec::new();
    for t in &select.from {
        st09_join_conditions(t, &mut conditions);
    }
    let mut comparisons = Vec::new();
    for on in conditions {
        st09_compare(on, &mut comparisons);
    }
    for cmp in comparisons {
        let Expr::BinaryOp { left, op, right } = cmp else {
            continue;
        };
        let Some(new_op) = flipped(*op) else { continue };
        let (Some(l), Some(r)) = (qualifier(left), qualifier(right)) else {
            continue;
        };
        let (Some(li), Some(ri)) = (order.get(&l), order.get(&r)) else {
            continue;
        };
        if li <= ri {
            continue;
        }
        let (Ok(ls), Ok(rs)) = (bound.expr_span(left), bound.expr_span(right)) else {
            continue;
        };
        // The operator is the one significant token between the operands.
        let between: Vec<_> = tokens
            .iter()
            .filter(|t| t.span.start >= ls.end && t.span.end <= rs.start && !t.is_trivia())
            .collect();
        let [operator] = between.as_slice() else {
            continue;
        };
        let TokenKind::Punct(written) = operator.kind else {
            continue;
        };
        let middle = format!(
            "{}{}{}",
            &sql[ls.end..operator.span.start],
            punct_text(new_op, written),
            &sql[operator.span.end..rs.start]
        );
        let text = format!(
            "{}{middle}{}",
            &sql[rs.start..rs.end],
            &sql[ls.start..ls.end]
        );
        edits.push((Span::new(ls.start, rs.end), text));
    }
}

/// Put every comparison of two qualified columns in one order, so a tree and its ST09 fix compare
/// equal.
fn canonical_comparisons(statement: &mut Statement) {
    walk_statement_exprs_mut(statement, &mut |expr| {
        if let Expr::BinaryOp { left, op, right } = expr {
            if let (Some(new_op), Some(_), Some(_)) =
                (flipped(*op), qualifier(left), qualifier(right))
            {
                if kumosql_sql::expr_to_sql(left) > kumosql_sql::expr_to_sql(right) {
                    std::mem::swap(left, right);
                    *op = new_op;
                }
            }
        }
    });
}

fn st09(sql: &str) -> Option<String> {
    let parsed = parse_statement_with_spans(sql).ok()?;
    let tokens = tokenize_with_trivia(sql).ok()?;
    let bound = parsed.spans.bind_statement(&parsed.value);
    let mut edits = Vec::new();
    parsed
        .value
        .walk_selects(|select| st09_edits(sql, select, &bound, &tokens, &mut edits));
    let fixed = splice(sql, edits)?;
    let mut expected = parsed.value.clone();
    let mut got = parse_statement(&fixed).ok()?;
    canonical_comparisons(&mut expected);
    canonical_comparisons(&mut got);
    (got == expected).then_some(fixed)
}

// ------------------------------------------------------------------------ AM06

/// One GROUP BY or ORDER BY reference, with what it would become in the other style.
struct Slot {
    span: Span,
    implicit: bool,
    /// The column text (for a position) or the position (for a column), when certain.
    converted: Option<String>,
}

/// `Some(position)` for an integer literal (`Some(None)` when it is not a usable number).
fn position(expr: &Expr) -> Option<Option<usize>> {
    match expr {
        Expr::Literal(Literal::Int(text)) => Some(text.parse().ok()),
        _ => None,
    }
}

fn is_column(expr: &Expr) -> bool {
    matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
}

fn aliases(select: &Select) -> impl Iterator<Item = (usize, &Ident)> {
    select
        .projection
        .iter()
        .enumerate()
        .filter_map(|(i, item)| match item {
            SelectItem::Expr {
                alias: Some(alias), ..
            } => Some((i, alias)),
            _ => None,
        })
}

fn text_of(sql: &str, span: Span) -> String {
    sql[span.start..span.end].to_string()
}

/// Text that names column `n` (1-based) of `select`, for a GROUP BY or an ORDER BY.
fn explicit_text(
    sql: &str,
    select: &Select,
    bound: &BoundSourceMap<'_>,
    n: usize,
    group_by: bool,
) -> Option<String> {
    let item = select.projection.get(n.checked_sub(1)?)?;
    let SelectItem::Expr { expr, alias } = item else {
        return None;
    };
    if group_by {
        // Group by the column itself; skip a name a SELECT alias could also claim.
        let first = match expr {
            Expr::Identifier(ident) => ident,
            Expr::CompoundIdentifier(parts) => parts.first()?,
            _ => return None,
        };
        if aliases(select).any(|(_, a)| a.value.eq_ignore_ascii_case(&first.value)) {
            return None;
        }
        return Some(text_of(sql, bound.expr_span(expr).ok()?));
    }
    // ORDER BY: the output column's name, which must be unique.
    let name = item.output_name()?;
    let same = select
        .projection
        .iter()
        .filter(|other| {
            other
                .output_name()
                .is_some_and(|other| other.eq_ignore_ascii_case(&name))
        })
        .count();
    if same != 1 {
        return None;
    }
    match alias {
        Some(_) => Some(text_of(sql, bound.select_item(item).ok()?.alias?)),
        None if is_column(expr) => Some(text_of(sql, bound.expr_span(expr).ok()?)),
        None => None,
    }
}

/// The position (1-based) of the column `expr` names in `select`.
fn implicit_position(select: &Select, expr: &Expr, group_by: bool) -> Option<usize> {
    let by_expr = select
        .projection
        .iter()
        .position(|item| matches!(item, SelectItem::Expr { expr: e, .. } if e == expr));
    let Expr::Identifier(name) = expr else {
        return by_expr.map(|i| i + 1);
    };
    let by_name: Vec<usize> = if group_by {
        aliases(select)
            .filter(|(_, a)| a.value.eq_ignore_ascii_case(&name.value))
            .map(|(i, _)| i)
            .collect()
    } else {
        select
            .projection
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                item.output_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(&name.value))
            })
            .map(|(i, _)| i)
            .collect()
    };
    match by_name.as_slice() {
        [] => by_expr.map(|i| i + 1),
        // One output column has this name. In a GROUP BY the alias must also be the column's own
        // expression, as a GROUP BY name can mean a source column instead.
        [i] if !group_by || by_expr == Some(*i) => Some(i + 1),
        _ => None,
    }
}

struct SlotCollector<'s, 'a> {
    sql: &'s str,
    bound: &'s BoundSourceMap<'a>,
    slots: Vec<Slot>,
    failed: bool,
}

impl SlotCollector<'_, '_> {
    fn push(&mut self, expr: &Expr, select: Option<&Select>, group_by: bool, grouping_set: bool) {
        let Ok(span) = self.bound.expr_span(expr) else {
            self.failed = true;
            return;
        };
        let usable = select.filter(|s| {
            !grouping_set && s.select_as.is_none() && !s.projection.iter().any(SelectItem::is_star)
        });
        let (implicit, converted) = match position(expr) {
            Some(n) => (
                true,
                usable
                    .zip(n)
                    .and_then(|(s, n)| explicit_text(self.sql, s, self.bound, n, group_by)),
            ),
            None => (
                false,
                usable
                    .and_then(|s| implicit_position(s, expr, group_by))
                    .map(|n| n.to_string()),
            ),
        };
        self.slots.push(Slot {
            span,
            implicit,
            converted,
        });
    }

    fn group_item(&mut self, item: &GroupByItem, select: &Select, nested: bool) {
        match item {
            GroupByItem::Expr(e) => self.push(e, Some(select), true, nested),
            GroupByItem::Rollup(es) | GroupByItem::Cube(es) => {
                for e in es {
                    self.push(e, Some(select), true, true);
                }
            }
            GroupByItem::GroupingSets(items) => {
                for i in items {
                    self.group_item(i, select, true);
                }
            }
            GroupByItem::Empty => {}
        }
    }
}

impl Visitor for SlotCollector<'_, '_> {
    fn visit_select(&mut self, select: &Select) {
        if let Some(GroupBy::Items(items)) = &select.group_by {
            for item in items {
                self.group_item(item, select, false);
            }
        }
    }

    fn visit_query(&mut self, query: &Query) {
        let select = match &query.body {
            SetExpr::Select(s) => Some(&**s),
            _ => None,
        };
        for o in &query.order_by {
            self.push(&o.expr, select, false, false);
        }
    }
}

/// What an AM06 fix must leave alone: every select with its plain GROUP BY references blanked,
/// and the number of each query's ORDER BY items.
#[derive(Default, PartialEq)]
struct Shape {
    selects: Vec<Select>,
    order_by_lengths: Vec<usize>,
}

impl Visitor for Shape {
    fn visit_select(&mut self, select: &Select) {
        let mut select = select.clone();
        if let Some(GroupBy::Items(items)) = &mut select.group_by {
            for item in items.iter_mut() {
                if let GroupByItem::Expr(_) = item {
                    *item = GroupByItem::Empty;
                }
            }
        }
        self.selects.push(select);
    }

    fn visit_query(&mut self, query: &Query) {
        self.order_by_lengths.push(query.order_by.len());
    }
}

fn shape(statement: &Statement) -> Shape {
    let mut s = Shape::default();
    walk_statement(statement, &mut s);
    s
}

/// Converts every reference whose style differs from the first one's.
///
/// A position becomes, in a GROUP BY, the column reference the select item is (not an expression,
/// and not when a SELECT alias shares its first name); in an ORDER BY, the item's alias, or its
/// column reference when it has none, provided no other output column has that name. A column
/// becomes its position when it equals a select item's expression, or (as a bare name) is the one
/// output column with that name; in a GROUP BY a name that is also a SELECT alias converts only
/// when that alias is the item's own column. Nothing converts against a select list with a `*`, a
/// `SELECT AS`, a set operation's ORDER BY, or inside `ROLLUP`, `CUBE` and `GROUPING SETS`.
fn am06(sql: &str) -> Option<String> {
    let parsed = parse_statement_with_spans(sql).ok()?;
    let bound = parsed.spans.bind_statement(&parsed.value);
    let mut collector = SlotCollector {
        sql,
        bound: &bound,
        slots: Vec::new(),
        failed: false,
    };
    walk_statement(&parsed.value, &mut collector);
    if collector.failed {
        return None;
    }
    let mut slots = collector.slots;
    slots.sort_by_key(|slot| slot.span.start);
    let target = slots.first()?.implicit;
    let mut edits = Vec::new();
    for slot in slots.into_iter().filter(|slot| slot.implicit != target) {
        edits.push((slot.span, slot.converted?));
    }
    let fixed = splice(sql, edits)?;
    (shape(&parse_statement(&fixed).ok()?) == shape(&parsed.value)).then_some(fixed)
}

#[cfg(test)]
mod tests {
    use super::apply;

    fn fix(sql: &str, rule: &str) -> Option<String> {
        apply(sql, rule)
    }

    #[test]
    fn unknown_rule_or_bad_sql_is_none() {
        assert_eq!(fix("SELECT * FROM a JOIN b ON a.x = b.x", "LT01"), None);
        assert_eq!(fix("SELECT FROM JOIN", "AM05"), None);
    }

    #[test]
    fn am05_qualifies_bare_join() {
        assert_eq!(
            fix("SELECT * FROM a JOIN b ON a.x = b.x", "AM05").as_deref(),
            Some("SELECT * FROM a INNER JOIN b ON a.x = b.x")
        );
        assert_eq!(
            fix("select * from a\n  join /* c */ b using (x)", "am05").as_deref(),
            Some("select * from a\n  inner join /* c */ b using (x)")
        );
        assert_eq!(
            fix(
                "SELECT * FROM a Join b ON a.x = b.x LEFT JOIN c ON c.x = a.x JOIN d USING (x)",
                "AM05"
            )
            .as_deref(),
            Some("SELECT * FROM a Inner Join b ON a.x = b.x LEFT JOIN c ON c.x = a.x INNER JOIN d USING (x)")
        );
    }

    #[test]
    fn am05_fixes_joins_in_subqueries() {
        assert_eq!(
            fix(
                "WITH c AS (SELECT * FROM a JOIN b USING (x)) SELECT * FROM c",
                "AM05"
            )
            .as_deref(),
            Some("WITH c AS (SELECT * FROM a INNER JOIN b USING (x)) SELECT * FROM c")
        );
    }

    #[test]
    fn am05_leaves_qualified_joins() {
        for sql in [
            "SELECT * FROM a INNER JOIN b ON a.x = b.x",
            "SELECT * FROM a LEFT JOIN b ON a.x = b.x",
            "SELECT * FROM a LEFT OUTER JOIN b ON a.x = b.x",
            "SELECT * FROM a FULL OUTER JOIN b ON a.x = b.x",
            "SELECT * FROM a CROSS JOIN b",
            "SELECT * FROM a NATURAL JOIN b",
            "SELECT 'a JOIN b' AS `join` FROM t -- JOIN",
        ] {
            assert_eq!(fix(sql, "AM05"), None, "{sql}");
        }
    }

    #[test]
    fn st09_puts_earlier_table_first() {
        assert_eq!(
            fix("SELECT * FROM a JOIN b ON b.x = a.x", "ST09").as_deref(),
            Some("SELECT * FROM a JOIN b ON a.x = b.x")
        );
        assert_eq!(
            fix(
                "SELECT * FROM foo AS f\nLEFT JOIN bar AS b\n  ON b.id = /* key */ f.id\n  AND (b.ts >= f.start OR b.n < f.n)",
                "ST09"
            )
            .as_deref(),
            Some("SELECT * FROM foo AS f\nLEFT JOIN bar AS b\n  ON f.id = /* key */ b.id\n  AND (f.start <= b.ts OR f.n > b.n)")
        );
        assert_eq!(
            fix("SELECT * FROM `p.d.a` JOIN `p.d.b` ON b.x <> a.x", "ST09").as_deref(),
            Some("SELECT * FROM `p.d.a` JOIN `p.d.b` ON a.x <> b.x")
        );
    }

    #[test]
    fn st09_uses_from_order_across_joins() {
        assert_eq!(
            fix(
                "SELECT * FROM a JOIN b ON a.x = b.x JOIN c ON c.y = b.y AND a.z = c.z",
                "ST09"
            )
            .as_deref(),
            Some("SELECT * FROM a JOIN b ON a.x = b.x JOIN c ON b.y = c.y AND a.z = c.z")
        );
        assert_eq!(
            fix(
                "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM a JOIN b ON b.x = a.x)",
                "ST09"
            )
            .as_deref(),
            Some("SELECT * FROM t WHERE EXISTS (SELECT 1 FROM a JOIN b ON a.x = b.x)")
        );
    }

    #[test]
    fn st09_leaves_what_it_cannot_order() {
        for sql in [
            "SELECT * FROM a JOIN b ON a.x = b.x",
            "SELECT * FROM a JOIN b ON b.x = 1",
            "SELECT * FROM a JOIN b ON b.x + 1 = a.x",
            "SELECT * FROM a JOIN b ON f(b.x, a.x)",
            "SELECT * FROM a JOIN b ON b.x = outer_t.x",
            "SELECT * FROM a AS t JOIN b AS t ON t.x = t.y",
            "SELECT * FROM a JOIN b ON NOT (b.x = a.x)",
        ] {
            assert_eq!(fix(sql, "ST09"), None, "{sql}");
        }
    }

    #[test]
    fn am06_converts_to_first_style() {
        // Explicit first: positions become columns.
        assert_eq!(
            fix(
                "SELECT a, b, SUM(c) FROM t GROUP BY a, 2 ORDER BY 1",
                "AM06"
            )
            .as_deref(),
            Some("SELECT a, b, SUM(c) FROM t GROUP BY a, b ORDER BY a")
        );
        // Implicit first: columns become positions.
        assert_eq!(
            fix(
                "SELECT a, t.b AS bb, SUM(c) AS s FROM t GROUP BY 1, t.b ORDER BY s DESC",
                "AM06"
            )
            .as_deref(),
            Some("SELECT a, t.b AS bb, SUM(c) AS s FROM t GROUP BY 1, 2 ORDER BY 3 DESC")
        );
    }

    #[test]
    fn am06_order_by_uses_alias() {
        assert_eq!(
            fix(
                "SELECT t.a AS x, b FROM t ORDER BY b, /* keep */ 1 DESC",
                "AM06"
            )
            .as_deref(),
            Some("SELECT t.a AS x, b FROM t ORDER BY b, /* keep */ x DESC")
        );
    }

    #[test]
    fn am06_spans_the_whole_statement() {
        assert_eq!(
            fix(
                "WITH c AS (SELECT a, COUNT(*) AS n FROM t GROUP BY a) SELECT a, n FROM c ORDER BY 2",
                "AM06"
            )
            .as_deref(),
            Some("WITH c AS (SELECT a, COUNT(*) AS n FROM t GROUP BY a) SELECT a, n FROM c ORDER BY n")
        );
    }

    #[test]
    fn am06_leaves_consistent_or_uncertain() {
        for sql in [
            "SELECT a, b FROM t GROUP BY 1, 2 ORDER BY 1",
            "SELECT a, b FROM t GROUP BY a, b ORDER BY a",
            "SELECT a FROM t",
            // A position whose column is an expression.
            "SELECT a, b + 1 FROM t GROUP BY a, 2",
            // An alias that shadows the column a GROUP BY would name.
            "SELECT b AS a, a AS c FROM t GROUP BY b, 2",
            // A star hides positions.
            "SELECT *, a FROM t GROUP BY a ORDER BY 2",
            // A column not in the select list has no position.
            "SELECT a FROM t GROUP BY 1 ORDER BY b",
            // A set operation's ORDER BY.
            "SELECT a FROM t GROUP BY a UNION ALL SELECT a FROM u ORDER BY 1",
            // ROLLUP is not converted.
            "SELECT a, b FROM t GROUP BY ROLLUP(1, b)",
            // Duplicate output names.
            "SELECT a, b AS a FROM t GROUP BY a, b ORDER BY 1",
        ] {
            assert_eq!(fix(sql, "AM06"), None, "{sql}");
        }
    }

    #[test]
    fn am06_ignores_window_order_by() {
        assert_eq!(
            fix(
                "SELECT a, ROW_NUMBER() OVER (ORDER BY b) AS r FROM t ORDER BY 1",
                "AM06"
            ),
            None
        );
    }
}
