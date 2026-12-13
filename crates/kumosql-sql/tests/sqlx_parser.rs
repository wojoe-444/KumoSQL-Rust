use kumosql_sql::parser::{
    parse_query_plain, parse_query_strict, parse_script, parse_statement_strict,
    parse_statements_strict,
};
use kumosql_sql::sqlx::{content_sentinel, mask_sqlx};
use kumosql_sql::{
    parse_expr, parse_expr_with_spans, parse_query, parse_query_with_spans, parse_statement,
    parse_statement_with_spans, parse_statements, query_to_sql, validate_readonly_query,
    SelectItem, SetExpr, Span, SqlError, Statement,
};

const MODEL: &str = r#"config { type: "incremental", description: "雪" }
js { const unused = { note: "é" }; }
SELECT ${amount} AS first_value, ${amount} + 1 AS other_value, t.id
FROM ${ref("inventory")} AS t JOIN ${self()} AS s ON s.id = t.id
${when(incremental(), "WHERE s.id > 10", "")};"#;

fn slice(sql: &str, span: Span) -> &str {
    &sql[span.start..span.end]
}

#[test]
fn full_model_has_one_consistent_tree_and_original_script_positions() {
    let query = parse_query(MODEL).unwrap();
    let stmt = Statement::Query(Box::new(query.clone()));
    assert_eq!(parse_statement(MODEL).unwrap(), stmt);
    assert_eq!(parse_statement_with_spans(MODEL).unwrap().value, stmt);
    assert_eq!(
        parse_statements(MODEL).unwrap(),
        std::slice::from_ref(&stmt)
    );
    let script = parse_script(MODEL).unwrap();
    assert_eq!(script.statements, [stmt]);
    let body = &MODEL[MODEL.find("SELECT").unwrap()..MODEL.len() - 1];
    assert_eq!(slice(MODEL, script.spans[0]), body);
    assert_eq!(script.roles.len(), script.tokens.len());
    for token in &script.tokens {
        assert_eq!(slice(MODEL, token.span), token.text);
        assert!(!token.span.is_empty());
    }
    let printed = query_to_sql(&query);
    for input in [r#"${ref("inventory")}"#, "${self()}", "${amount}"] {
        assert!(printed.contains(&content_sentinel(input)));
    }
    assert_ne!(
        query,
        parse_query(&MODEL.replace("inventory", "shipments")).unwrap()
    );
    assert_ne!(query, parse_query(&MODEL.replace("10", "11")).unwrap());
    assert!(!printed.contains("__sqlx_token_"));
}

#[test]
fn repeated_expressions_aliases_and_synthesized_clauses_use_original_ranges() {
    let parsed = parse_query_with_spans(MODEL).unwrap();
    assert_eq!(parsed.value, parse_query(MODEL).unwrap());
    let bound = parsed.spans.bind_query(&parsed.value);
    let SetExpr::Select(select) = &parsed.value.body else {
        panic!()
    };
    for (item, expected, alias) in [
        (&select.projection[0], "${amount}", Some("first_value")),
        (&select.projection[1], "${amount} + 1", Some("other_value")),
        (&select.projection[2], "t.id", None),
    ] {
        let SelectItem::Expr { expr, .. } = item else {
            panic!()
        };
        let spans = bound.select_item(item).unwrap();
        assert_eq!(slice(MODEL, bound.expr_span(expr).unwrap()), expected);
        assert_eq!(spans.alias.map(|s| slice(MODEL, s)), alias);
        assert_eq!(spans.item.start, MODEL.find(expected).unwrap());
    }
    let predicate = select.where_clause.as_ref().unwrap();
    assert_eq!(
        slice(MODEL, bound.expr_span(predicate).unwrap()),
        r#"${when(incremental(), "WHERE s.id > 10", "")}"#
    );
    let sql = " ${amount} + 2";
    let expr = parse_expr_with_spans(sql).unwrap();
    assert_eq!(expr.value, parse_expr(sql).unwrap());
    let bound = expr.spans.bind_expr(&expr.value);
    assert_eq!(
        slice(sql, bound.expr_span(&expr.value).unwrap()),
        sql.trim()
    );
}

#[test]
fn multi_statement_and_errors_keep_offsets_after_masks() {
    let script = format!("{MODEL}\r\nSELECT ${{x}};");
    let parsed = parse_script(&script).unwrap();
    assert_eq!(slice(&script, parsed.spans[1]), "SELECT ${x}");
    assert_eq!(parse_statements(&script).unwrap().len(), 2);
    assert!(parse_statement(&script).is_err());
    assert!(parse_query_with_spans(&script).is_err());
    for (suffix, bad) in [("SELECT ${x} + )", ")"), ("SELECT ${x}, 'oops", "'oops")] {
        let sql = format!("{MODEL}\n{suffix}");
        let error = parse_query_with_spans(&sql).unwrap_err();
        let span = error.span().unwrap();
        assert_eq!(span.start, sql.rfind(bad).unwrap());
        assert!(matches!(
            error,
            SqlError::Lex { line: 6, .. } | SqlError::Parse { line: 6, .. }
        ));
    }
}

#[test]
fn quoted_lineage_symbols_are_not_masked_a_second_time() {
    let sql = r#"SELECT `${threshold}`, '${unfinished' FROM `${ref("orders")}` -- ${ignored}"#;
    let plain = parse_query_plain(sql).unwrap();
    assert_eq!(parse_query(sql).unwrap(), plain);
    assert_eq!(parse_query_with_spans(sql).unwrap().value, plain);
    assert_eq!(
        parse_script(sql).unwrap().statements,
        [Statement::Query(Box::new(plain))]
    );
    assert!(parse_query_strict(sql).is_err());

    // A real SQLX model still interpolates inside quoted names and literals.
    for model in [
        "config {}\nSELECT '${unit}' FROM `events_${suffix}`",
        "SELECT '${unit}', ${amount} FROM `events_${suffix}`",
    ] {
        let printed = query_to_sql(&parse_query(model).unwrap());
        for marker in ["${unit}", "${suffix}"] {
            assert!(printed.contains(&content_sentinel(marker)), "{printed}");
        }
    }
}

#[test]
fn plain_query_round_trips_literal_templates_without_authorizing_execution() {
    let sql = "SELECT '${name}' AS label, '${unfinished' AS text";
    let query = parse_query_plain(sql).unwrap();
    let printed = query_to_sql(&query);
    assert!(printed.contains("${name}") && printed.contains("${unfinished"));
    assert_eq!(parse_query_plain(&printed).unwrap(), query);
    assert!(parse_query_strict(sql).is_err());
    assert!(parse_query_plain("SELECT * FROM ${self()}").is_err());
    assert!(parse_query_plain("SELECT 1; SELECT 2").is_err());
}

#[test]
fn strict_paths_reject_templates_and_both_placeholder_forms() {
    let printed = query_to_sql(&parse_query(MODEL).unwrap());
    let masked = mask_sqlx("SELECT * FROM ${self()}").unwrap();
    for sql in [
        MODEL,
        "config {}\nSELECT 1",
        "js { const x = 2; }\nSELECT 1",
        "SELECT * FROM ${ref('data')}",
        "SELECT '${privateValue}'",
        "SELECT * FROM `__SQLX_TOKEN_301__`",
        &printed,
        &masked.masked,
    ] {
        assert!(parse_statements_strict(sql).is_err());
        assert!(parse_statement_strict(sql).is_err());
        assert!(parse_query_strict(sql).is_err());
        let err = validate_readonly_query(sql).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the query must be exactly one read-only SELECT statement"
        );
    }
    let sql = "SELECT 1 AS real_column -- ${ignored}";
    assert_eq!(parse_query_strict(sql).unwrap(), parse_query(sql).unwrap());
    validate_readonly_query(sql).unwrap();
}

#[test]
fn source_tokens_survive_quoted_templates_and_generated_connectives() {
    for sql in [
        "SELECT * FROM t${' WHERE x'}${' AND y'}LIMIT 1",
        r#"SELECT 'a ${unit} b ${name}', `a_${suffix}` FROM ${self()}"#,
        r#"SELECT x FROM t WHERE x > 1 ${when(incremental(), "AND y > 2", "")} ORDER BY x"#,
        r#"SELECT x FROM t WHERE ${when(incremental(), "y > 2 AND")} x > 1"#,
    ] {
        let script = parse_script(sql).unwrap();
        assert_eq!(slice(sql, script.spans[0]), sql);
        assert_eq!(script.tokens.len(), script.roles.len());
        for token in script.tokens {
            assert!(!token.span.is_empty());
            assert_eq!(slice(sql, token.span), token.text);
        }
        let query = parse_query_with_spans(sql).unwrap().value;
        assert_eq!(script.statements, [Statement::Query(Box::new(query))]);
    }
}

#[test]
fn invalid_escape_span_survives_sqlx_masking() {
    for ch in ['é', '水', '🦀'] {
        let source = format!("config {{ name: 'λ' }}\nSELECT ${{amount}}, 'λ\\{ch}'");
        let err = parse_script(&source).unwrap_err();
        let span = err.span().unwrap();
        assert_eq!(slice(&source, span), format!("\\{ch}"));
        assert_eq!(err.message(), "invalid escape sequence");
    }
}

#[test]
fn an_identifier_cannot_impersonate_a_template_in_the_same_tree() {
    let forged = content_sentinel("${amount}").to_uppercase();
    let sql = format!("SELECT {forged}, ${{amount}}");
    assert!(matches!(parse_query(&sql), Err(SqlError::Sqlx(_))));
}
