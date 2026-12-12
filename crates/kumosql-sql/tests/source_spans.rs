//! The opt-in span sidecar: every span it gives is the exact text of its node, repeated
//! expressions stay apart, and what it cannot map is reported unavailable.

use kumosql_sql::ast::{walk_query, Visitor};
use kumosql_sql::*;

mod common;
use common::{PIPES, QUERIES, STATEMENTS};

/// The text of every expression of `sql`, in `Visitor` pre-order, or the reason it has none.
fn expr_texts(sql: &str) -> Vec<std::result::Result<String, SpanUnavailable>> {
    struct Texts<'a, 'b> {
        sql: &'a str,
        bound: &'b BoundSourceMap<'b>,
        out: Vec<std::result::Result<String, SpanUnavailable>>,
    }
    impl Visitor for Texts<'_, '_> {
        fn visit_expr(&mut self, expr: &Expr) {
            let text = self
                .bound
                .expr_span(expr)
                .map(|s| self.sql[s.start..s.end].to_string());
            self.out.push(text);
        }
    }
    let parsed = parse_query_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_query(&parsed.value);
    let mut texts = Texts {
        sql,
        bound: &bound,
        out: Vec::new(),
    };
    walk_query(&parsed.value, &mut texts);
    texts.out
}

fn all_texts(sql: &str) -> Vec<String> {
    expr_texts(sql)
        .into_iter()
        .map(|t| t.unwrap_or_else(|e| panic!("{e} in {sql}")))
        .collect()
}

fn select_of(query: &Query) -> &Select {
    match &query.body {
        SetExpr::Select(select) => select,
        other => panic!("not a plain select: {other:?}"),
    }
}

#[test]
fn recording_changes_no_parse_result() {
    for sql in QUERIES.iter().chain(PIPES).chain(STATEMENTS) {
        let (Ok(plain), Ok(spanned)) = (parse_statement(sql), parse_statement_with_spans(sql))
        else {
            continue;
        };
        assert_eq!(plain, spanned.value, "{sql}");
    }
    assert!(parse_query_with_spans("SELECT 1; SELECT 2").is_err());
    assert!(parse_query_with_spans("CREATE TABLE t (a INT64)").is_err());
    assert!(parse_expr_with_spans("a +").is_err());
}

#[test]
fn every_span_is_the_text_of_its_node_and_inside_its_parent() {
    struct Check<'a, 'b> {
        sql: &'a str,
        bound: &'b BoundSourceMap<'b>,
        available: usize,
        total: usize,
    }
    impl Visitor for Check<'_, '_> {
        fn visit_expr(&mut self, expr: &Expr) {
            self.total += 1;
            let Ok(span) = self.bound.expr_span(expr) else {
                return;
            };
            self.available += 1;
            let text = &self.sql[span.start..span.end];
            assert_eq!(
                parse_expr(text).as_ref(),
                Ok(expr),
                "{text:?} in {}",
                self.sql
            );
            let mut previous_end = span.start;
            for child in expr.children() {
                if let Ok(inner) = self.bound.expr_span(child) {
                    assert!(
                        span.start <= inner.start && inner.end <= span.end,
                        "child outside parent in {}",
                        self.sql
                    );
                    assert!(
                        previous_end <= inner.start,
                        "children out of source order in {}",
                        self.sql
                    );
                    previous_end = inner.end;
                }
            }
        }
    }
    let (mut available, mut total) = (0, 0);
    for sql in QUERIES.iter().chain(PIPES) {
        let Ok(parsed) = parse_statement_with_spans(sql) else {
            continue;
        };
        let bound = parsed.spans.bind_statement(&parsed.value);
        let mut check = Check {
            sql,
            bound: &bound,
            available: 0,
            total: 0,
        };
        ast::walk_statement(&parsed.value, &mut check);
        assert_eq!(bound.coverage(), (check.total, check.available));
        available += check.available;
        total += check.total;
    }
    assert!(total > 500, "the corpus is gone: {total}");
    // The gaps are the constructs listed in the module notes: lambda, named arguments, PIVOT keys.
    assert!(available * 100 >= total * 97, "{available} of {total}");
}

#[test]
fn constructs_with_a_known_gap_are_unavailable_not_wrong() {
    for (sql, gap) in [
        ("SELECT ARRAY_FILTER(arr, e -> e > 0) FROM t", "e -> e > 0"),
        (
            "SELECT GAP_FILL(TABLE t, ts_column => 'ts') FROM t",
            "ts_column => 'ts'",
        ),
    ] {
        let texts = expr_texts(sql);
        assert!(
            texts.iter().any(|t| t.is_err()),
            "{gap}: no unavailable node in {sql}"
        );
        // and the nodes around the gap keep exact spans
        assert!(texts.iter().any(|t| t.is_ok()), "{sql}");
        for text in texts.into_iter().flatten() {
            assert!(sql.contains(&text), "{text:?} is not source text of {sql}");
        }
    }
}

#[test]
fn repeated_identical_expressions_have_their_own_spans() {
    let sql = "SELECT a + 1 AS x, a + 1 AS y FROM t WHERE a + 1 > 0 AND a + 1 < 9";
    let parsed = parse_query_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_query(&parsed.value);
    let select = select_of(&parsed.value);

    let mut spans = Vec::new();
    for item in &select.projection {
        let SelectItem::Expr { expr, .. } = item else {
            panic!()
        };
        spans.push(bound.expr_span(expr).unwrap());
    }
    let Some(Expr::BinaryOp { left, right, .. }) = &select.where_clause else {
        panic!()
    };
    for side in [left, right] {
        let Expr::BinaryOp { left, .. } = &**side else {
            panic!()
        };
        spans.push(bound.expr_span(left).unwrap());
    }
    // The four `a + 1` are equal trees ...
    let texts: Vec<_> = spans.iter().map(|s| &sql[s.start..s.end]).collect();
    assert_eq!(texts, ["a + 1"; 4]);
    // ... at four different places, in source order.
    let starts: Vec<_> = spans.iter().map(|s| s.start).collect();
    assert_eq!(starts, [7, 19, 43, 57]);
    let keys: std::collections::HashSet<_> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, .. } => bound.expr_key(expr).unwrap(),
            _ => panic!(),
        })
        .collect();
    assert_eq!(keys.len(), 2);
}

#[test]
fn parenthesised_expressions_include_their_parentheses() {
    let sql = "SELECT ((a + 1)) * (a + 1), (SELECT MAX(x) FROM u), (a, b) FROM t";
    let texts = all_texts(sql);
    assert_eq!(
        texts[..8],
        [
            "((a + 1)) * (a + 1)",
            "((a + 1))",
            "(a + 1)",
            "a + 1",
            "a",
            "1",
            "(a + 1)",
            "a + 1",
        ]
    );
    assert!(texts.contains(&"(SELECT MAX(x) FROM u)".to_string()));
    assert!(texts.contains(&"MAX(x)".to_string()));
    assert!(texts.contains(&"(a, b)".to_string()));
}

#[test]
fn multi_byte_text_gives_byte_spans_on_char_boundaries() {
    let sql = "SELECT 'héllo wörld' AS `ünï`, `日本` + 1 AS `値`, 'héllo wörld' FROM `p.d.tablé` WHERE `日本` = '🙂'";
    let texts = all_texts(sql);
    assert!(texts.contains(&"'héllo wörld'".to_string()));
    assert!(texts.contains(&"`日本` + 1".to_string()));
    assert!(texts.contains(&"`日本` = '🙂'".to_string()));
    let parsed = parse_query_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_query(&parsed.value);
    let select = select_of(&parsed.value);
    let [first, _, third] = &select.projection[..] else {
        panic!()
    };
    let (SelectItem::Expr { expr: a, .. }, SelectItem::Expr { expr: b, .. }) = (first, third)
    else {
        panic!()
    };
    // equal strings, different bytes
    assert_eq!(a, b);
    let (a, b) = (bound.expr_span(a).unwrap(), bound.expr_span(b).unwrap());
    assert_eq!(a.len(), "'héllo wörld'".len());
    assert!(a.end < b.start);
    for span in [a, b] {
        assert!(sql.is_char_boundary(span.start) && sql.is_char_boundary(span.end));
    }
    let alias = bound.select_item(first).unwrap().alias.unwrap();
    assert_eq!(&sql[alias.start..alias.end], "`ünï`");
}

#[test]
fn nested_ctes_keep_the_same_expression_apart() {
    let sql = "WITH a AS (WITH b AS (SELECT x + 1 AS y FROM t) SELECT y + 1 AS y FROM b), \
               c AS (SELECT x + 1 AS y FROM t) \
               SELECT y + 1 AS y FROM a JOIN c USING (y)";
    let parsed = parse_query_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_query(&parsed.value);
    let with = parsed.value.with.as_ref().unwrap();
    let projection_span = |query: &Query| {
        let SelectItem::Expr { expr, .. } = &select_of(query).projection[0] else {
            panic!()
        };
        bound.expr_span(expr).unwrap()
    };
    let a = &with.ctes[0].query;
    let inner_b = &a.with.as_ref().unwrap().ctes[0].query;
    let c = &with.ctes[1].query;
    let spans = [
        projection_span(inner_b),
        projection_span(a),
        projection_span(c),
        projection_span(&parsed.value),
    ];
    let texts: Vec<_> = spans.iter().map(|s| &sql[s.start..s.end]).collect();
    assert_eq!(texts, ["x + 1", "y + 1", "x + 1", "y + 1"]);
    assert!(spans.windows(2).all(|w| w[0].end <= w[1].start));
    // each select item and alias too
    let alias = bound
        .select_item(&select_of(c).projection[0])
        .unwrap()
        .alias
        .unwrap();
    assert_eq!(&sql[alias.start..alias.end], "y");
    assert!(alias.start > spans[1].end);
    assert!(sql.matches("x + 1 AS y").count() == 2);
}

#[test]
fn aliases_and_stars_have_item_spans() {
    let sql = "SELECT a AS x, b y, t.* EXCEPT (c), * REPLACE (a + 1 AS a), COUNT(*) FROM t";
    let parsed = parse_query_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_query(&parsed.value);
    let items: Vec<_> = select_of(&parsed.value)
        .projection
        .iter()
        .map(|i| bound.select_item(i).unwrap())
        .collect();
    let text = |s: Span| &sql[s.start..s.end];
    assert_eq!(text(items[0].item), "a AS x");
    assert_eq!(text(items[0].alias.unwrap()), "x");
    assert_eq!(text(items[1].item), "b y");
    assert_eq!(text(items[1].alias.unwrap()), "y");
    assert_eq!(text(items[2].item), "t.* EXCEPT (c)");
    assert_eq!(items[2].alias, None);
    assert_eq!(text(items[3].item), "* REPLACE (a + 1 AS a)");
    assert_eq!(text(items[4].item), "COUNT(*)");
    // the qualifier of `t.*` and the REPLACE expression are expressions with spans
    let texts = all_texts(sql);
    assert!(texts.contains(&"t".to_string()));
    assert!(texts.contains(&"a + 1".to_string()));
}

#[test]
fn positional_parameters_are_separate_occurrences() {
    let sql = "SELECT ?, ? FROM t WHERE a = ? AND b IN (?, ?)";
    let texts = all_texts(sql);
    assert_eq!(texts.iter().filter(|t| *t == "?").count(), 5);
    let parsed = parse_query_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_query(&parsed.value);
    let select = select_of(&parsed.value);
    let starts: Vec<_> = select
        .projection
        .iter()
        .map(|item| match item {
            SelectItem::Expr { expr, .. } => bound.expr_span(expr).unwrap().start,
            _ => panic!(),
        })
        .collect();
    assert_eq!(starts, [7, 10]);
    let named = all_texts("SELECT @id, @id FROM t WHERE x = @id");
    assert_eq!(named.iter().filter(|t| *t == "@id").count(), 3);
}

#[test]
fn keys_survive_a_clone_but_nodes_of_other_trees_are_not_found() {
    let sql = "SELECT a + 1 AS x, a + 1 AS y FROM t";
    let parsed = parse_query_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_query(&parsed.value);
    let select = select_of(&parsed.value);
    let SelectItem::Expr { expr, .. } = &select.projection[1] else {
        panic!()
    };
    let key = bound.expr_key(expr).unwrap();
    let span = bound.expr_span(expr).unwrap();

    let clone = parsed.value.clone();
    // the clone's nodes are not the bound tree's
    let SelectItem::Expr { expr: cloned, .. } = &select_of(&clone).projection[1] else {
        panic!()
    };
    assert_eq!(bound.expr_span(cloned), Err(SpanUnavailable::NotInTree));
    assert_eq!(bound.expr_key(cloned), None);
    // bound again, it gives the same key and span
    let rebound = parsed.spans.bind_query(&clone);
    assert_eq!(rebound.expr_key(cloned), Some(key));
    assert_eq!(rebound.expr_span(cloned), Ok(span));
    assert_eq!(bound.span_of(key), Ok(span));
    assert_eq!(
        bound.span_of(ExprKey(10_000)),
        Err(SpanUnavailable::NotInTree)
    );
}

#[test]
fn a_rewritten_tree_loses_spans_instead_of_guessing() {
    let sql = "SELECT a + 1 AS x, b + 2 AS y FROM t WHERE c > 3";
    let parsed = parse_query_with_spans(sql).unwrap();
    let mut rewritten = parsed.value.clone();
    // change the second item's expression: `b + 2` becomes `b + 20`
    let SetExpr::Select(select) = &mut rewritten.body else {
        panic!()
    };
    let SelectItem::Expr { expr, .. } = &mut select.projection[1] else {
        panic!()
    };
    *expr = parse_expr("b + 20").unwrap();
    let bound = parsed.spans.bind_query(&rewritten);
    let select = select_of(&rewritten);
    let SelectItem::Expr { expr: first, .. } = &select.projection[0] else {
        panic!()
    };
    let SelectItem::Expr { expr: second, .. } = &select.projection[1] else {
        panic!()
    };
    assert_eq!(
        bound.expr_span(first).map(|s| &sql[s.start..s.end]),
        Ok("a + 1")
    );
    assert!(bound.expr_span(second).is_err());
    assert!(bound.select_item(&select.projection[1]).is_err());
    // nothing after the change maps to a wrong place: every span still holds its own text
    let texts: Vec<_> = (0..bound.coverage().0 as u32)
        .filter_map(|k| bound.span_of(ExprKey(k)).ok())
        .map(|s| &sql[s.start..s.end])
        .collect();
    assert!(!texts.contains(&"b + 20"));
    assert!(texts.iter().all(|t| sql.contains(t)));
}

#[test]
fn expressions_and_statements_bind_too() {
    let sql = "x  +  y";
    let parsed = parse_expr_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_expr(&parsed.value);
    let span = bound.expr_span(&parsed.value).unwrap();
    assert_eq!(&sql[span.start..span.end], "x  +  y");

    let sql = "CREATE VIEW v AS SELECT a + 1 AS x FROM t";
    let parsed = parse_statement_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_statement(&parsed.value);
    assert_eq!(bound.coverage().0, bound.coverage().1);
    let Statement::CreateView(view) = &parsed.value else {
        panic!()
    };
    let SelectItem::Expr { expr, .. } = &select_of(&view.query).projection[0] else {
        panic!()
    };
    let span = bound.expr_span(expr).unwrap();
    assert_eq!(&sql[span.start..span.end], "a + 1");
}

#[test]
fn comments_and_whitespace_stay_outside_spans() {
    let sql = "SELECT /* lead */ a  -- trail\n  + 1 /* x */ AS n FROM t";
    let texts = all_texts(sql);
    assert_eq!(texts[0], "a  -- trail\n  + 1");
    assert_eq!(texts[1], "a");
}

#[test]
fn a_union_of_identical_selects_maps_each_item() {
    let sql = "SELECT a + 1 AS x FROM t UNION ALL SELECT a + 1 AS x FROM t";
    let parsed = parse_query_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_query(&parsed.value);
    let SetExpr::SetOperation { left, right, .. } = &parsed.value.body else {
        panic!()
    };
    let item_of = |side: &SetExpr| match side {
        SetExpr::Select(s) => bound.select_item(&s.projection[0]).unwrap().item,
        _ => panic!(),
    };
    assert_eq!(item_of(left).start, 7);
    assert_eq!(item_of(right).start, 42);
}
