//! The opt-in span sidecar: every span it gives is the exact text of its node, repeated
//! expressions stay apart, and what it cannot map is reported unavailable.

use kumosql_sql::ast::{walk_query, Visitor};
use kumosql_sql::*;

use super::common;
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
            // lambdas and named arguments only parse as a function's argument
            let reparsed = match expr {
                Expr::Lambda { .. } | Expr::NamedArg { .. } => parse_expr(&format!("f({text})"))
                    .ok()
                    .and_then(|call| match call {
                        Expr::Function(function) => match function.args.into_iter().next() {
                            Some(FunctionArg::Expr(arg)) => Some(arg),
                            _ => None,
                        },
                        _ => None,
                    }),
                _ => parse_expr(text).ok(),
            };
            assert_eq!(reparsed.as_ref(), Some(expr), "{text:?} in {}", self.sql);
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
    // no gaps: the parser records every expression the tree holds
    assert_eq!(available, total);
}

#[test]
fn lambdas_and_named_arguments_have_their_own_spans() {
    // two equal lambdas and a lambda body equal to a plain argument: each is its own occurrence
    let sql = "SELECT ARRAY_FILTER(a, e -> e > 0), ARRAY_FILTER(a, e -> e > 0), \
               GAP_FILL(TABLE t, ts_column => 'ts', bucket_width => 'ts') FROM t";
    let at = |needle: &str, nth: usize| sql.match_indices(needle).nth(nth).unwrap().0;
    let spans: Vec<(String, usize)> = all_expr_spans(sql);
    for (text, start) in [
        ("e -> e > 0", at("e -> e > 0", 0)),
        ("e -> e > 0", at("e -> e > 0", 1)),
        ("ts_column => 'ts'", at("ts_column", 0)),
        ("bucket_width => 'ts'", at("bucket_width", 0)),
        ("'ts'", at("'ts'", 0)),
        ("'ts'", at("'ts'", 1)),
    ] {
        assert!(
            spans.contains(&(text.to_string(), start)),
            "{text:?}@{start} missing from {spans:?}"
        );
    }
    assert!(expr_texts(sql).iter().all(|t| t.is_ok()));
}

/// The text and start of every expression's span, in `Visitor` order.
fn all_expr_spans(sql: &str) -> Vec<(String, usize)> {
    let parsed = parse_statement_with_spans(sql).unwrap();
    let bound = parsed.spans.bind_statement(&parsed.value);
    struct Spans<'a, 'b> {
        sql: &'a str,
        bound: &'b BoundSourceMap<'b>,
        out: Vec<(String, usize)>,
    }
    impl Visitor for Spans<'_, '_> {
        fn visit_expr(&mut self, expr: &Expr) {
            let span = self
                .bound
                .expr_span(expr)
                .unwrap_or_else(|e| panic!("{e} for {} in {}", expr_to_sql(expr), self.sql));
            self.out
                .push((self.sql[span.start..span.end].to_string(), span.start));
        }
    }
    let mut spans = Spans {
        sql,
        bound: &bound,
        out: Vec::new(),
    };
    ast::walk_statement(&parsed.value, &mut spans);
    spans.out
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
    // an ordinal past the end of the tree has no key
    assert_eq!(bound.key_at(10_000), None);
    // and a key that is kept as a number and put back finds the same node
    assert_eq!(bound.key_at(key.ordinal()), Some(key));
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
        .filter_map(|k| bound.span_of(bound.key_at(k).unwrap()).ok())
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

// ---------------------------------------------------------------- exact positions

fn at(sql: &str, needle: &str, nth: usize) -> usize {
    sql.match_indices(needle).nth(nth).unwrap().0
}

fn spans(list: &[(&str, usize)]) -> Vec<(String, usize)> {
    list.iter().map(|(t, s)| (t.to_string(), *s)).collect()
}

fn select_mut(query: &mut Query) -> &mut Select {
    match &mut query.body {
        SetExpr::Select(select) => select,
        other => panic!("not a plain select: {other:?}"),
    }
}

fn item_expr(select: &Select, index: usize) -> &Expr {
    match &select.projection[index] {
        SelectItem::Expr { expr, .. } => expr,
        other => panic!("not an expression item: {other:?}"),
    }
}

#[test]
fn set_targets_and_values_keep_their_own_positions() {
    // a script SET holds its targets as expressions, equal to the value here
    assert_eq!(all_expr_spans("SET x = x"), spans(&[("x", 4), ("x", 8)]));
    assert_eq!(
        all_expr_spans("SET x = x + x"),
        spans(&[("x", 4), ("x + x", 8), ("x", 8), ("x", 12)])
    );
    assert_eq!(
        all_expr_spans("SET (a, b) = (a, b)"),
        spans(&[("a", 5), ("b", 8), ("(a, b)", 13), ("a", 14), ("b", 17)])
    );
    assert_eq!(
        all_expr_spans("SET (a, b) = (b, a)"),
        spans(&[("a", 5), ("b", 8), ("(b, a)", 13), ("b", 14), ("a", 17)])
    );
    assert_eq!(
        all_expr_spans("SET @@dataset_id = @@dataset_id"),
        spans(&[("@@dataset_id", 4), ("@@dataset_id", 19)])
    );
    // inside a block: the same, once per statement
    let block = "BEGIN SET c = c; SET c = c; END";
    assert_eq!(
        all_expr_spans(block),
        spans(&[("c", 10), ("c", 14), ("c", 21), ("c", 25)])
    );
}

#[test]
fn update_merge_and_pipe_assignments_map_only_their_values() {
    // their targets are paths, not expressions: only the values and conditions have spans
    let update = "UPDATE t SET x = x, y = x WHERE x = x";
    assert_eq!(
        all_expr_spans(update),
        spans(&[("x", 17), ("x", 24), ("x = x", 32), ("x", 32), ("x", 36)])
    );
    let merge = "MERGE t USING s ON t.k = s.k WHEN MATCHED THEN UPDATE SET x = x";
    let all = all_expr_spans(merge);
    assert_eq!(all.last(), Some(&("x".to_string(), merge.len() - 1)));
    assert_eq!(all.len(), 4); // `t.k = s.k`, `t.k`, `s.k` and the value
    let pipe = "FROM t |> SET x = x";
    assert_eq!(all_expr_spans(pipe), spans(&[("x", 18)]));
    // the tuple form is not accepted by UPDATE, with spans or without
    let tuple = "UPDATE t SET (a, b) = (a, b) WHERE true";
    let plain = parse_statement(tuple).unwrap_err();
    let recorded = parse_statement_with_spans(tuple).unwrap_err();
    assert_eq!(plain.to_string(), recorded.to_string());
}

#[test]
fn unpivot_aliases_do_not_take_the_place_of_an_equal_expression() {
    let sql = "SELECT k, v FROM t UNPIVOT(v FOR k IN (a AS 1, b AS 2)) ORDER BY 1";
    // the aliases `1` and `2` are not visited, so the `1` the tree holds is the ORDER BY one
    assert_eq!(
        all_expr_spans(sql),
        spans(&[("k", 7), ("v", 10), ("1", sql.len() - 1)])
    );
    let sql = "SELECT 1, 2 FROM t UNPIVOT(v FOR k IN (a AS 1, b AS 2)) ORDER BY 2, 1";
    let order = at(sql, "ORDER BY", 0);
    assert_eq!(
        all_expr_spans(sql),
        spans(&[("1", 7), ("2", 10), ("2", order + 9), ("1", order + 12)])
    );
    // and in a pipe
    let sql = "FROM t |> UNPIVOT(v FOR k IN (a AS 1)) |> WHERE 1 = 1";
    let filter = at(sql, "1 = 1", 0);
    assert_eq!(
        all_expr_spans(sql),
        spans(&[("1 = 1", filter), ("1", filter), ("1", filter + 4)])
    );
}

#[test]
fn pivot_expressions_follow_the_order_the_tree_visits_them() {
    // the tree visits the aggregates, the IN values, then the FOR column
    let sql = "SELECT * FROM t PIVOT(SUM(v) FOR k IN ('a', 'b')) WHERE x = 1";
    assert_eq!(
        all_expr_spans(sql),
        spans(&[
            ("SUM(v)", 22),
            ("v", 26),
            ("'a'", 39),
            ("'b'", 44),
            ("k", 33),
            ("x = 1", 56),
            ("x", 56),
            ("1", 60)
        ])
    );
    // equal expressions in all three places stay in their own
    let sql = "SELECT * FROM t PIVOT(k FOR k IN (k, 'b')) WHERE k = k";
    assert_eq!(&sql[22..23], "k"); // the aggregate
    assert_eq!(&sql[28..29], "k"); // the FOR column
    assert_eq!(&sql[34..35], "k"); // the first IN value
    assert_eq!(
        all_expr_spans(sql),
        spans(&[
            ("k", 22),
            ("k", 34),
            ("'b'", 37),
            ("k", 28),
            ("k = k", 49),
            ("k", 49),
            ("k", 53)
        ])
    );
    let sql = "FROM t |> PIVOT(SUM(v) FOR k IN ('a', 'b')) AS p";
    assert_eq!(
        all_expr_spans(sql),
        spans(&[
            ("SUM(v)", 16),
            ("v", 20),
            ("'a'", 33),
            ("'b'", 38),
            ("k", 27)
        ])
    );
}

#[test]
fn repeated_projections_are_placed_exactly() {
    assert_eq!(
        all_expr_spans("SELECT x, x FROM t"),
        spans(&[("x", 7), ("x", 10)])
    );
    assert_eq!(
        all_expr_spans("SELECT x, x, x FROM t WHERE x"),
        spans(&[("x", 7), ("x", 10), ("x", 13), ("x", 28)])
    );
}

#[test]
fn a_deleted_duplicate_projection_is_ambiguous_not_the_first_one() {
    let sql = "SELECT x, x FROM t";
    for removed in [0, 1] {
        let parsed = parse_query_with_spans(sql).unwrap();
        let mut rewritten = parsed.value.clone();
        select_mut(&mut rewritten).projection.remove(removed);
        let bound = parsed.spans.bind_query(&rewritten);
        let select = select_of(&rewritten);
        assert_eq!(
            bound.expr_span(item_expr(select, 0)),
            Err(SpanUnavailable::Ambiguous),
            "removed item {removed}"
        );
        assert_eq!(
            bound.select_item(&select.projection[0]),
            Err(SpanUnavailable::Ambiguous),
            "removed item {removed}"
        );
    }
}

#[test]
fn a_deletion_with_one_possible_place_keeps_every_other_span() {
    let sql = "SELECT x, y, x FROM t";
    let parsed = parse_query_with_spans(sql).unwrap();
    // (the item removed, what is left with where it stood)
    for (removed, left) in [
        (0, [("y", 10), ("x", 13)]),
        (1, [("x", 7), ("x", 13)]),
        (2, [("x", 7), ("y", 10)]),
    ] {
        let mut rewritten = parsed.value.clone();
        select_mut(&mut rewritten).projection.remove(removed);
        let bound = parsed.spans.bind_query(&rewritten);
        let select = select_of(&rewritten);
        for (index, (text, start)) in left.iter().enumerate() {
            let span = bound.expr_span(item_expr(select, index)).unwrap();
            assert_eq!((&sql[span.start..span.end], span.start), (*text, *start));
            let item = bound.select_item(&select.projection[index]).unwrap();
            assert_eq!(item.item, span);
        }
    }
}

#[test]
fn an_inserted_sibling_is_unavailable_and_never_displaces_another() {
    let sql = "SELECT x, y FROM t";
    let parsed = parse_query_with_spans(sql).unwrap();

    // a copy of `x`: either of the two `x` could be the inserted one
    let mut copied = parsed.value.clone();
    let first = select_of(&copied).projection[0].clone();
    select_mut(&mut copied).projection.insert(1, first);
    let bound = parsed.spans.bind_query(&copied);
    let select = select_of(&copied);
    for index in [0, 1] {
        assert_eq!(
            bound.expr_span(item_expr(select, index)),
            Err(SpanUnavailable::Ambiguous)
        );
        assert_eq!(
            bound.select_item(&select.projection[index]),
            Err(SpanUnavailable::Ambiguous)
        );
    }
    let y = bound.expr_span(item_expr(select, 2)).unwrap();
    assert_eq!((&sql[y.start..y.end], y.start), ("y", 10));

    // a new expression: it has no record, and the others keep theirs
    let mut inserted = parsed.value.clone();
    select_mut(&mut inserted).projection.insert(
        1,
        SelectItem::Expr {
            expr: parse_expr("z").unwrap(),
            alias: None,
        },
    );
    let bound = parsed.spans.bind_query(&inserted);
    let select = select_of(&inserted);
    assert_eq!(
        bound.expr_span(item_expr(select, 1)),
        Err(SpanUnavailable::NoSourceRecord)
    );
    assert_eq!(
        bound.select_item(&select.projection[1]),
        Err(SpanUnavailable::NoSourceRecord)
    );
    let (x, y) = (
        bound.expr_span(item_expr(select, 0)).unwrap(),
        bound.expr_span(item_expr(select, 2)).unwrap(),
    );
    assert_eq!((x.start, y.start), (7, 10));
}

#[test]
fn keys_of_another_bind_are_rejected_not_read_as_a_place_in_this_one() {
    let first = parse_query_with_spans("SELECT a, b FROM t").unwrap();
    let first_bound = first.spans.bind_query(&first.value);
    let key = first_bound
        .expr_key(item_expr(select_of(&first.value), 1))
        .unwrap();
    assert_eq!(first_bound.span_of(key).map(|s| s.start), Ok(10));

    // another tree
    let second = parse_query_with_spans("SELECT b, a FROM t").unwrap();
    let second_bound = second.spans.bind_query(&second.value);
    assert_eq!(second_bound.span_of(key), Err(SpanUnavailable::ForeignKey));
    // an equal tree from other text: same shape, different positions
    let spaced = parse_query_with_spans("SELECT a,   b FROM t").unwrap();
    assert_eq!(first.value, spaced.value);
    let spaced_bound = spaced.spans.bind_query(&spaced.value);
    assert_eq!(spaced_bound.span_of(key), Err(SpanUnavailable::ForeignKey));
    // an edited tree against the same map
    let mut edited = first.value.clone();
    select_mut(&mut edited).projection.remove(0);
    let edited_bound = first.spans.bind_query(&edited);
    assert_eq!(edited_bound.span_of(key), Err(SpanUnavailable::ForeignKey));
    // the same tree and map again accept it
    let copy = first.value.clone();
    let again = first.spans.bind_query(&copy);
    assert_eq!(again.span_of(key).map(|s| s.start), Ok(10));
    // keeping the number and putting it back is the caller vouching for the tree
    let vouched = spaced_bound.key_at(key.ordinal()).unwrap();
    assert_eq!(spaced_bound.span_of(vouched).map(|s| s.start), Ok(12));
}

#[test]
fn long_operator_chains_cost_linear_time_to_parse_and_bind() {
    // a deep tree needs a deep stack to walk and drop
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(|| {
            let started = std::time::Instant::now();
            let n = 12_000;
            let sql = format!("SELECT {} FROM t", vec!["a"; n].join(" + "));
            let parsed = parse_query_with_spans(&sql).unwrap();
            let bound = parsed.spans.bind_query(&parsed.value);
            assert_eq!(bound.coverage(), (2 * n - 1, 2 * n - 1));
            let root = bound
                .expr_span(item_expr(select_of(&parsed.value), 0))
                .unwrap();
            assert_eq!(
                (root.start, root.end),
                (7, 7 + sql[7..].find(" FROM").unwrap())
            );

            // distinct leaves, mixed operators, and an operand that is a subtree
            let n = 3_000;
            let terms: Vec<String> = (0..n).map(|i| format!("(c{i} = {i} AND d)")).collect();
            let sql = format!("SELECT {} FROM t", terms.join(" OR "));
            let parsed = parse_query_with_spans(&sql).unwrap();
            let bound = parsed.spans.bind_query(&parsed.value);
            assert_eq!(bound.coverage().0, bound.coverage().1);
            let Expr::BinaryOp { right, .. } = item_expr(select_of(&parsed.value), 0) else {
                panic!()
            };
            let span = bound.expr_span(right).unwrap();
            assert_eq!(
                &sql[span.start..span.end],
                format!("(c{} = {} AND d)", n - 1, n - 1)
            );
            assert_eq!(span.start, sql.rfind("(c").unwrap());

            // quadratic work at these sizes takes a minute or more in a debug build
            assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn spans_follow_the_tree_in_source_order_except_the_pivot_column() {
    // the tree visits the PIVOT `FOR` column after its `IN` values; nothing else is out of order
    struct Order<'a, 'b> {
        sql: &'a str,
        bound: &'b BoundSourceMap<'b>,
        last: usize,
    }
    impl Visitor for Order<'_, '_> {
        fn visit_expr(&mut self, expr: &Expr) {
            let span = self.bound.expr_span(expr).unwrap();
            assert!(span.start >= self.last, "out of order in {}", self.sql);
            self.last = span.start;
        }
    }
    let mut checked = 0;
    for sql in QUERIES.iter().chain(PIPES).chain(STATEMENTS) {
        let Ok(parsed) = parse_statement_with_spans(sql) else {
            continue;
        };
        if sql.contains("PIVOT(") {
            continue;
        }
        let bound = parsed.spans.bind_statement(&parsed.value);
        let mut order = Order {
            sql,
            bound: &bound,
            last: 0,
        };
        ast::walk_statement(&parsed.value, &mut order);
        checked += 1;
    }
    assert!(checked > 100, "{checked}");
}

#[test]
fn a_changed_expression_leaves_the_unchanged_ones_around_it_in_place() {
    let sql = "SELECT a + 1 AS x, a + 1 AS y FROM t WHERE b > 1";
    let parsed = parse_query_with_spans(sql).unwrap();
    let change_item = |query: &mut Query| {
        let SelectItem::Expr { expr, .. } = &mut select_mut(query).projection[0] else {
            panic!()
        };
        *expr = parse_expr("a + 2").unwrap();
    };
    let change_filter = |query: &mut Query| {
        select_mut(query).where_clause = Some(parse_expr("b > 2").unwrap());
    };

    // the first item changes: it has no span, the unchanged `a` inside it and the second item keep theirs
    let mut rewritten = parsed.value.clone();
    change_item(&mut rewritten);
    let bound = parsed.spans.bind_query(&rewritten);
    let select = select_of(&rewritten);
    let at_text = |e: &Expr| {
        bound
            .expr_span(e)
            .map(|s| (sql[s.start..s.end].to_string(), s.start))
    };
    assert_eq!(
        bound.expr_span(item_expr(select, 0)),
        Err(SpanUnavailable::AlignmentLost)
    );
    let Expr::BinaryOp { left: a, .. } = item_expr(select, 0) else {
        panic!()
    };
    assert_eq!(at_text(a), Ok(("a".to_string(), 7)));
    assert_eq!(at_text(item_expr(select, 1)), Ok(("a + 1".to_string(), 19)));
    assert!(bound.select_item(&select.projection[0]).is_err());
    let second = bound.select_item(&select.projection[1]).unwrap();
    assert_eq!(&sql[second.item.start..second.item.end], "a + 1 AS y");

    // the filter changes: the items are untouched, and so is the `b` in it
    let mut rewritten = parsed.value.clone();
    change_filter(&mut rewritten);
    let bound = parsed.spans.bind_query(&rewritten);
    let select = select_of(&rewritten);
    let items: Vec<_> = select
        .projection
        .iter()
        .map(|i| bound.select_item(i).unwrap().item.start)
        .collect();
    assert_eq!(items, [7, 19]);
    let filter = select.where_clause.as_ref().unwrap();
    assert_eq!(bound.expr_span(filter), Err(SpanUnavailable::AlignmentLost));
    let Expr::BinaryOp { left: b, .. } = filter else {
        panic!()
    };
    assert_eq!(bound.expr_span(b).map(|s| s.start), Ok(43));

    // both change: what lies between the two changes is only repeated text, so it is not placed
    // (or, if it is, it is placed exactly)
    let mut rewritten = parsed.value.clone();
    change_item(&mut rewritten);
    change_filter(&mut rewritten);
    let bound = parsed.spans.bind_query(&rewritten);
    let select = select_of(&rewritten);
    if let Ok(span) = bound.expr_span(item_expr(select, 1)) {
        assert_eq!((span.start, &sql[span.start..span.end]), (19, "a + 1"));
    }
    for index in [0, 1] {
        if let Ok(item) = bound.select_item(&select.projection[index]) {
            assert_eq!(item.item.start, [7, 19][index]);
        }
    }
    assert!(bound.expr_span(item_expr(select, 0)).is_err());
}
