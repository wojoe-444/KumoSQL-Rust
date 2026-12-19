//! Parse real-world BigQuery SQL, print it, and parse it again: the trees must be equal.

use kumosql_sql::ast::*;
use kumosql_sql::parser::{parse_expr, parse_query, parse_statement, parse_statements};
use kumosql_sql::printer::{expr_to_sql, statements_to_sql, to_sql, to_sql_compact};

use super::common;
use common::{PIPES, QUERIES, STATEMENTS};

fn round_trip(sql: &str) {
    let statements =
        parse_statements(sql).unwrap_or_else(|e| panic!("parse failed for {sql:?}: {e}"));
    assert!(!statements.is_empty(), "no statements in {sql:?}");
    for statement in &statements {
        for printed in [to_sql(statement), to_sql_compact(statement)] {
            let again = parse_statement(&printed)
                .unwrap_or_else(|e| panic!("re-parse failed for {printed:?} (from {sql:?}): {e}"));
            assert_eq!(
                &again, statement,
                "round trip changed the tree:\n{printed}\nfrom\n{sql}"
            );
            assert_eq!(
                to_sql(&again),
                to_sql(statement),
                "printing is not deterministic"
            );
        }
    }
    let joined = statements_to_sql(&statements);
    assert_eq!(parse_statements(&joined).unwrap(), statements);
}

#[test]
fn round_trips_queries() {
    for sql in QUERIES {
        round_trip(sql);
    }
}

#[test]
fn round_trips_pipe_syntax() {
    for sql in PIPES {
        round_trip(sql);
    }
}

#[test]
fn round_trips_statements() {
    for sql in STATEMENTS {
        round_trip(sql);
    }
}

#[test]
fn round_trips_a_script() {
    round_trip(
        "DECLARE n INT64 DEFAULT 0;\n\
         CREATE TEMP TABLE staged AS SELECT id, v FROM `p.d.src` WHERE v > 0;\n\
         BEGIN\n\
           IF (SELECT COUNT(*) FROM staged) > 0 THEN\n\
             MERGE `p.d.dst` d USING staged s ON d.id = s.id\n\
             WHEN MATCHED THEN UPDATE SET v = s.v\n\
             WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);\n\
           END IF;\n\
         EXCEPTION WHEN ERROR THEN\n\
           SELECT @@error.message;\n\
         END;\n\
         SELECT * FROM `p.d.dst`;",
    );
}

#[test]
fn raw_fallback_keeps_text() {
    let stmts = parse_statements("GRANT `roles/x` ON TABLE d.t TO 'user:a@b.c'; SELECT 1").unwrap();
    assert_eq!(stmts.len(), 2);
    assert_eq!(
        stmts[0],
        Statement::Raw("GRANT `roles/x` ON TABLE d.t TO 'user:a@b.c'".into())
    );
}

#[test]
fn structure_of_a_pipe_query() {
    let q = parse_query("FROM t |> WHERE x > 1 |> AGGREGATE COUNT(*) AS n GROUP BY k").unwrap();
    assert!(q.is_pipe());
    assert!(matches!(q.body, SetExpr::From(_)));
    assert_eq!(q.pipes.len(), 2);
    assert!(matches!(&q.pipes[1], PipeOperator::Aggregate { group_by, .. } if group_by.len() == 1));
}

#[test]
fn backticked_path_splits_into_parts() {
    let q = parse_query("SELECT * FROM `my-proj.ds.tbl` JOIN other.t2 USING (id)").unwrap();
    let tables = q.referenced_tables();
    assert_eq!(tables.len(), 2);
    assert_eq!(tables[0].project.as_deref(), Some("my-proj"));
    assert_eq!(tables[0].dataset.as_deref(), Some("ds"));
    assert_eq!(tables[0].name, "tbl");
    assert_eq!(tables[1].dotted(), "other.t2");
}

#[test]
fn referenced_tables_skip_ctes_in_scope() {
    let q = parse_query(
        "WITH a AS (SELECT * FROM a), b AS (SELECT * FROM a) SELECT * FROM b JOIN c USING (k) WHERE x IN (SELECT x FROM d)",
    )
    .unwrap();
    // the first CTE named `a` reads the real table a; later references are to the CTE
    let names: Vec<String> = q.referenced_tables().iter().map(|t| t.dotted()).collect();
    assert_eq!(names, vec!["a", "c", "d"]);
    let r = parse_query("WITH RECURSIVE r AS (SELECT 1 UNION ALL SELECT * FROM r) SELECT * FROM r")
        .unwrap();
    assert!(r.referenced_tables().is_empty());
}

#[test]
fn precedence_is_bigquery_precedence() {
    let e = parse_expr("a OR b AND NOT c = d + e * f").unwrap();
    assert_eq!(expr_to_sql(&e), "a OR b AND NOT c = d + e * f");
    let Expr::BinaryOp {
        op: BinaryOperator::Or,
        right,
        ..
    } = &e
    else {
        panic!()
    };
    let Expr::BinaryOp {
        op: BinaryOperator::And,
        right,
        ..
    } = right.as_ref()
    else {
        panic!()
    };
    let Expr::UnaryOp {
        op: UnaryOperator::Not,
        expr,
    } = right.as_ref()
    else {
        panic!()
    };
    assert!(matches!(
        expr.as_ref(),
        Expr::BinaryOp {
            op: BinaryOperator::Eq,
            ..
        }
    ));
    // || binds like *
    let e = parse_expr("a || b + c").unwrap();
    assert!(matches!(
        e,
        Expr::BinaryOp {
            op: BinaryOperator::Plus,
            ..
        }
    ));
    let e = parse_expr("x BETWEEN 1 AND 2 AND y").unwrap();
    assert!(matches!(
        e,
        Expr::BinaryOp {
            op: BinaryOperator::And,
            ..
        }
    ));
}

#[test]
fn printer_adds_needed_parentheses() {
    let e = Expr::binary(
        Expr::binary(Expr::ident("a"), BinaryOperator::Plus, Expr::ident("b")),
        BinaryOperator::Multiply,
        Expr::ident("c"),
    );
    assert_eq!(expr_to_sql(&e), "(a + b) * c");
    let e = Expr::binary(
        Expr::ident("a"),
        BinaryOperator::Minus,
        Expr::binary(Expr::ident("b"), BinaryOperator::Minus, Expr::ident("c")),
    );
    assert_eq!(expr_to_sql(&e), "a - (b - c)");
    let e = Expr::UnaryOp {
        op: UnaryOperator::Not,
        expr: Box::new(Expr::binary(
            Expr::ident("a"),
            BinaryOperator::Or,
            Expr::ident("b"),
        )),
    };
    assert_eq!(expr_to_sql(&e), "NOT (a OR b)");
}

#[test]
fn walks_and_classifies() {
    let s = parse_statement("SELECT a FROM t WHERE b IN (SELECT c FROM u)").unwrap();
    let mut selects = 0;
    s.walk_selects(|_| selects += 1);
    assert_eq!(selects, 2);
    let mut idents = 0;
    s.walk_exprs(|e| {
        if matches!(e, Expr::Identifier(_)) {
            idents += 1
        }
    });
    assert_eq!(idents, 3);
    assert!(!s.contains_dml_or_ddl());
    assert!(parse_statement("DELETE FROM t WHERE TRUE")
        .unwrap()
        .contains_dml_or_ddl());
    assert!(parse_statement("BEGIN SELECT 1; END")
        .unwrap()
        .contains_dml_or_ddl());
}

#[test]
fn errors_point_at_the_problem() {
    let err = parse_statement("SELECT a FROM WHERE").unwrap_err();
    let text = err.to_string();
    assert!(text.contains("line 1"), "{text}");
    assert!(parse_statements("SELECT 1 SELECT 2").is_err());
    assert!(parse_statements("SELECT (1").is_err());
    assert!(parse_statements("SELECT * FROM t WHERE").is_err());
    assert!(parse_statements("INSERT INTO").is_err());
    assert!(parse_statements("MERGE t USING s ON TRUE").is_err());
}

#[test]
fn trailing_semicolons_and_comments() {
    let stmts = parse_statements("SELECT 1; -- done\n;;").unwrap();
    assert_eq!(stmts.len(), 1);
    let stmts = parse_statements("/* lead */ SELECT 1 # tail").unwrap();
    assert_eq!(stmts.len(), 1);
}

#[test]
fn deeply_nested_input_is_an_error_not_a_crash() {
    let sql = format!("SELECT {}1{}", "(".repeat(500), ")".repeat(500));
    assert!(parse_statement(&sql).is_err());
}

#[test]
fn named_constructs_have_their_own_nodes() {
    let e = parse_expr("name LIKE ALL UNNEST(patterns)").unwrap();
    assert!(matches!(
        e,
        Expr::LikeQuantified {
            quantifier: LikeQuantifier::All,
            patterns: LikePatterns::Unnest(_),
            negated: false,
            ..
        }
    ));
    let e = parse_expr("WITH(a AS 1, b AS a + 1, a * b)").unwrap();
    let Expr::ScalarWith { bindings, .. } = e else {
        panic!("{e:?}")
    };
    assert_eq!(bindings.len(), 2);
    assert!(matches!(
        parse_expr("SAFE_CAST(x AS INT64)").unwrap(),
        Expr::Cast {
            safe: true,
            data_type: DataType::Int64,
            ..
        }
    ));
    assert!(matches!(
        parse_expr("arr[SAFE_ORDINAL(1)]").unwrap(),
        Expr::Subscript {
            kind: SubscriptKind::SafeOrdinal,
            ..
        }
    ));
    assert!(matches!(
        parse_expr("x IN UNNEST(a)").unwrap(),
        Expr::InUnnest { .. }
    ));
    assert!(
        matches!(parse_expr("@p").unwrap(), Expr::Parameter(Parameter::Named(ref n)) if n == "p")
    );
    assert!(matches!(
        parse_expr("INTERVAL 3 DAY").unwrap(),
        Expr::Literal(Literal::Interval(_))
    ));
    assert!(matches!(
        parse_expr("JSON '{}'").unwrap(),
        Expr::Literal(Literal::Json(_))
    ));
    let Expr::Function(f) =
        parse_expr("ARRAY_AGG(DISTINCT x IGNORE NULLS ORDER BY y LIMIT 5) OVER (PARTITION BY k)")
            .unwrap()
    else {
        panic!()
    };
    assert!(f.distinct && f.limit.is_some() && f.over.is_some());
    assert_eq!(f.null_treatment, Some(NullTreatment::IgnoreNulls));

    let Statement::Merge(m) = parse_statement(
        "MERGE t USING s ON t.k = s.k WHEN MATCHED THEN DELETE WHEN NOT MATCHED BY TARGET THEN INSERT ROW WHEN NOT MATCHED BY SOURCE THEN DELETE",
    )
    .unwrap() else {
        panic!()
    };
    let kinds: Vec<MergeMatch> = m.clauses.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        vec![
            MergeMatch::Matched,
            MergeMatch::NotMatchedByTarget,
            MergeMatch::NotMatchedBySource
        ]
    );

    let Statement::CreateTable(c) =
        parse_statement("CREATE OR REPLACE TEMP TABLE IF NOT EXISTS t PARTITION BY d CLUSTER BY a OPTIONS(x = 1) AS SELECT 1 AS d, 2 AS a")
            .unwrap()
    else {
        panic!()
    };
    assert!(
        c.or_replace
            && c.temporary
            && c.if_not_exists
            && c.partition_by.is_some()
            && c.cluster_by.len() == 1
    );
    assert_eq!(c.options.len(), 1);
    assert!(c.query.is_some());

    let q = parse_query(
        "SELECT * FROM t FOR SYSTEM_TIME AS OF CURRENT_TIMESTAMP() TABLESAMPLE SYSTEM (1 PERCENT)",
    )
    .unwrap();
    let SetExpr::Select(s) = &q.body else {
        panic!()
    };
    assert!(matches!(
        &s.from[0].relation,
        TableFactor::Table {
            system_time: Some(_),
            sample: Some(_),
            ..
        }
    ));

    let q = parse_query("SELECT a, b, FROM t").unwrap();
    let SetExpr::Select(s) = &q.body else {
        panic!()
    };
    assert_eq!(
        s.projection.len(),
        2,
        "a trailing comma before FROM is allowed"
    );

    let Statement::BeginEnd {
        exception: Some(handler),
        ..
    } = parse_statement("BEGIN SELECT 1; EXCEPTION WHEN ERROR THEN SELECT 2; END").unwrap()
    else {
        panic!()
    };
    assert_eq!(handler.len(), 1);
}

// ------------------------------------------------------------------ MATCH_RECOGNIZE and ALIGN

const MATCH_RECOGNIZE: &[&str] = &[
    "FROM t |> MATCH_RECOGNIZE(\n  PARTITION BY b\n  ORDER BY a\n  MEASURES MAX(up.a) AS hi, CLASSIFIER() AS who, FIRST(c) AS first_c,\n           ARRAY_AGG(MATCH_ROW_NUMBER()) AS row_numbers\n  PATTERN (up down*)\n  DEFINE up AS a > 0, down AS a < 0\n)",
    "SELECT * FROM Employees MATCH_RECOGNIZE(PARTITION BY dept_id ORDER BY emp_id MEASURES MAX(salary) AS top, COUNT(*) AS n PATTERN (a b) DEFINE a AS age > 1, b AS age < 1) AS m",
    "SELECT * FROM t MATCH_RECOGNIZE (ORDER BY ts DESC NULLS LAST MEASURES MATCH_NUMBER() AS m AFTER MATCH SKIP TO NEXT ROW PATTERN (^ (a | b){2,} c?? d{,3} e{1,4}? f{2}) DEFINE a AS x = 1 OPTIONS (use_longest_match = TRUE))",
    "SELECT * FROM t MATCH_RECOGNIZE (ORDER BY ts MEASURES COUNT(*) AS n AFTER MATCH SKIP PAST LAST ROW PATTERN (() | a+))",
    "FROM t |> MATCH_RECOGNIZE (ORDER BY a MEASURES LAST(a) AS z PATTERN ((a b)+ | c*)) AS r |> SELECT z",
];

const ALIGN: &[&str] = &[
    "FROM m |> ALIGN (TIMESTAMP ts PERIOD INTERVAL 1 MINUTE ORIGIN EPOCH PARTITION BY job\n  METRICS SUM(n) WITHIN (1 PERIOD PRECEDING) AS total)",
    "SELECT * FROM Series ALIGN (TIMESTAMP ts AS bucket PERIOD INTERVAL 1 MINUTE ORIGIN EPOCH)",
    "SELECT * FROM Series ALIGN (TIMESTAMP ts PERIOD INTERVAL 1 MINUTE ORIGIN EPOCH PARTITION BY job AS j METRICS CONCAT(j, 'x') AS m, MAX(aligned_timestamp) WITHIN (1 PERIOD) AS t) AS s",
    "FROM m |> ALIGN (PERIOD INTERVAL 5 SECOND ORIGIN TIMESTAMP '2024-01-01 00:00:00+00' OUTPUT LAST_VALUE METRICS AVG(v) AS v)",
];

#[test]
fn round_trips_match_recognize_and_align() {
    for sql in MATCH_RECOGNIZE.iter().chain(ALIGN) {
        round_trip(sql);
    }
}

#[test]
fn match_recognize_is_parsed_into_its_clauses() {
    let q = parse_query(MATCH_RECOGNIZE[0]).unwrap();
    let PipeOperator::MatchRecognize { spec, alias } = &q.pipes[0] else {
        panic!("{:?}", q.pipes);
    };
    assert!(alias.is_none());
    assert_eq!(spec.partition_by.len(), 1);
    assert_eq!(spec.order_by.len(), 1);
    let names: Vec<&str> = spec
        .measures
        .iter()
        .map(|(_, a)| a.value.as_str())
        .collect();
    assert_eq!(names, ["hi", "who", "first_c", "row_numbers"]);
    let vars: Vec<String> = spec.variables().into_iter().map(|i| i.value).collect();
    assert_eq!(vars, ["up", "down"]);
    assert_eq!(
        spec.pattern,
        RowPattern::Concat(vec![
            RowPattern::Symbol(Ident::new("up")),
            RowPattern::Quantified {
                pattern: Box::new(RowPattern::Symbol(Ident::new("down"))),
                quantifier: PatternQuantifier::ZeroOrMore,
                reluctant: false,
            },
        ])
    );

    let q = parse_query(MATCH_RECOGNIZE[2]).unwrap();
    let Some(SetExpr::Select(select)) = Some(&q.body) else {
        panic!()
    };
    let TableFactor::MatchRecognize { spec, .. } = &select.from[0].relation else {
        panic!("{:?}", select.from);
    };
    assert_eq!(spec.after_match, Some(AfterMatchSkip::ToNextRow));
    assert_eq!(spec.options.len(), 1);
    let RowPattern::Concat(items) = &spec.pattern else {
        panic!("{:?}", spec.pattern)
    };
    assert_eq!(items[0], RowPattern::Start);
    assert!(matches!(
        &items[1],
        RowPattern::Quantified {
            quantifier: PatternQuantifier::Range {
                min: Some(2),
                max: None
            },
            reluctant: false,
            ..
        }
    ));
    assert!(matches!(
        &items[2],
        RowPattern::Quantified {
            quantifier: PatternQuantifier::ZeroOrOne,
            reluctant: true,
            ..
        }
    ));
    assert!(matches!(
        &items[4],
        RowPattern::Quantified {
            quantifier: PatternQuantifier::Range {
                min: Some(1),
                max: Some(4)
            },
            reluctant: true,
            ..
        }
    ));
    assert!(matches!(
        &items[5],
        RowPattern::Quantified {
            quantifier: PatternQuantifier::Exactly(2),
            ..
        }
    ));
}

#[test]
fn align_is_parsed_into_its_clauses() {
    let q = parse_query(ALIGN[2]).unwrap();
    let SetExpr::Select(select) = &q.body else {
        panic!()
    };
    let TableFactor::Align { spec, alias, .. } = &select.from[0].relation else {
        panic!("{:?}", select.from);
    };
    assert_eq!(alias.as_ref().unwrap().value, "s");
    assert_eq!(spec.timestamp.as_ref().unwrap().value, "ts");
    assert_eq!(spec.output_timestamp_name(), "ts");
    assert_eq!(spec.partition_by[0].alias.as_ref().unwrap().value, "j");
    assert_eq!(spec.metrics.len(), 2);
    assert_eq!(spec.metrics[0].within, None);
    assert_eq!(spec.metrics[1].within.as_deref(), Some("1 PERIOD"));
    let q = parse_query(ALIGN[1]).unwrap();
    let SetExpr::Select(select) = &q.body else {
        panic!()
    };
    let TableFactor::Align { spec, .. } = &select.from[0].relation else {
        panic!()
    };
    assert_eq!(spec.output_timestamp_name(), "bucket");
    assert_eq!(spec.output.as_deref(), None);
    let q = parse_query(ALIGN[3]).unwrap();
    let PipeOperator::Align { spec, .. } = &q.pipes[0] else {
        panic!()
    };
    assert_eq!(spec.output.as_deref(), Some("LAST_VALUE"));
    assert_eq!(spec.output_timestamp_name(), "timestamp");
}

#[test]
fn malformed_match_recognize_and_align_do_not_parse() {
    for sql in [
        "SELECT * FROM t MATCH_RECOGNIZE (MEASURES COUNT(*) AS n PATTERN (a))",
        "SELECT * FROM t MATCH_RECOGNIZE (ORDER BY a MEASURES COUNT(*) n PATTERN (a))",
        "SELECT * FROM t MATCH_RECOGNIZE (ORDER BY a MEASURES COUNT(*) AS n PATTERN (a{3,1}))",
        "SELECT * FROM t MATCH_RECOGNIZE (ORDER BY a MEASURES COUNT(*) AS n ONE ROW PER MATCH PATTERN (a))",
        "SELECT * FROM t MATCH_RECOGNIZE (ORDER BY a MEASURES COUNT(*) AS n PATTERN (a) SUBSET s = (a))",
        "SELECT * FROM t ALIGN (TIMESTAMP ts ORIGIN EPOCH)",
        "SELECT * FROM t ALIGN (PERIOD INTERVAL 1 MINUTE METRICS x WITHIN (1 PERIOD) AS y)",
    ] {
        assert!(parse_statement(sql).is_err(), "{sql}");
    }
    // the words stay ordinary aliases and names elsewhere
    round_trip("SELECT align, match_recognize FROM t AS align");
}

#[test]
fn both_walkers_visit_sample_sizes_and_pattern_collations_once() {
    for sql in [
        "SELECT * FROM t TABLESAMPLE SYSTEM (@p PERCENT)",
        "SELECT * FROM (SELECT 1) TABLESAMPLE SYSTEM (@p PERCENT)",
        "FROM t |> MATCH_RECOGNIZE (ORDER BY a COLLATE @p MEASURES COUNT(*) AS n PATTERN (x))",
    ] {
        let mut q = parse_query(sql).unwrap();
        let mut count = 0;
        q.walk_exprs(|e| count += usize::from(matches!(e, Expr::Parameter(_))));
        assert_eq!(count, 1, "{sql}");
        let mut changed = 0;
        walk_query_exprs_mut(&mut q, &mut |e| {
            if matches!(e, Expr::Parameter(_)) {
                changed += 1;
                *e = parse_expr("1").unwrap();
            }
        });
        assert_eq!(changed, 1, "{sql}");
        assert_eq!(q, parse_query(&sql.replace("@p", "1")).unwrap());
    }
}

#[test]
fn nested_physical_reads() {
    for sql in [
        "SELECT 1 LIMIT (SELECT a FROM hidden)",
        "SELECT 1 LIMIT 5 OFFSET (SELECT a FROM hidden)",
        "SELECT 1 ORDER BY 1 COLLATE (SELECT a FROM hidden)",
        "SELECT * FROM t FOR SYSTEM_TIME AS OF (SELECT a FROM hidden)",
        "SELECT * FROM t TABLESAMPLE SYSTEM ((SELECT a FROM hidden) PERCENT)",
        "SELECT * FROM (SELECT 1) TABLESAMPLE SYSTEM ((SELECT a FROM hidden) PERCENT)",
        "SELECT 1 GROUP BY ROLLUP((SELECT a FROM hidden))",
        "SELECT 1 GROUP BY GROUPING SETS (CUBE((SELECT a FROM hidden)))",
        "SELECT 1 WINDOW w AS (ORDER BY (SELECT a FROM hidden))",
        "SELECT SUM(1) OVER (PARTITION BY (SELECT a FROM hidden))",
        "SELECT SUM(1) OVER (ORDER BY a ROWS BETWEEN 5 PRECEDING AND (SELECT a FROM hidden) FOLLOWING) FROM t",
        "SELECT ARRAY_AGG(a ORDER BY (SELECT a FROM hidden)) FROM t",
        "SELECT ARRAY_AGG(a LIMIT (SELECT a FROM hidden)) FROM t",
        "SELECT CAST(x AS STRING FORMAT (SELECT a FROM hidden))",
        "SELECT EXTRACT(YEAR FROM ts AT TIME ZONE (SELECT a FROM hidden))",
        "SELECT INTERVAL (SELECT a FROM hidden) DAY",
        "SELECT (SELECT AS STRUCT a FROM hidden).*",
        "FROM t |> SELECT * REPLACE ((SELECT a FROM hidden) AS a)",
        "FROM t |> ORDER BY (SELECT a FROM hidden)",
        "FROM t |> LIMIT 2 OFFSET (SELECT a FROM hidden)",
        "FROM t |> TABLESAMPLE SYSTEM ((SELECT a FROM hidden) PERCENT)",
        "FROM t |> ASSERT EXISTS(SELECT a FROM hidden)",
        "FROM t |> ASSERT TRUE, (SELECT a FROM hidden)",
        "FROM t |> MATCH_RECOGNIZE (ORDER BY a MEASURES (SELECT a FROM hidden) AS n PATTERN (x))",
        "FROM t |> UNPIVOT (v FOR k IN (a AS (SELECT a FROM hidden)))",
        "SELECT * FROM t PIVOT (SUM((SELECT a FROM hidden)) FOR a IN (1))",
        "FROM t |> PIVOT (SUM(a) FOR a IN ((SELECT a FROM hidden)))",
        "SELECT * FROM t UNPIVOT (v FOR k IN (a AS (SELECT a FROM hidden)))",
        "SELECT * FROM t MATCH_RECOGNIZE (ORDER BY (SELECT a FROM hidden) MEASURES COUNT(*) AS n PATTERN (x))",
        "FROM t |> ALIGN (PERIOD INTERVAL 1 MINUTE METRICS SUM((SELECT a FROM hidden)) AS n)",
        "SELECT * FROM t ALIGN (PERIOD INTERVAL 1 MINUTE PARTITION BY (SELECT a FROM hidden) AS n)",
        "SELECT * FROM tvf(TABLE hidden)",
        "SELECT * FROM t WHERE EXISTS (SELECT * FROM hidden)",
    ] {
        let mut q = parse_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let count = q.referenced_tables().iter().filter(|t| t.name == "hidden").count();
        assert_eq!(count, 1, "{sql}");
        let mut seen = 0;
        q.visit_tables_mut(&mut |factor, local| {
            if let TableFactor::Table { name, .. } = factor {
                if name.dotted() == "hidden" {
                    assert!(!local);
                    seen += 1;
                    *name = ObjectName::new(["renamed"]);
                }
            }
        });
        assert_eq!(seen, 1, "{sql}");
        assert_eq!(q, parse_query(&sql.replace("hidden","renamed")).unwrap(), "{sql}");
    }
}
