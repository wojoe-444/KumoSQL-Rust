//! Adversarial SQLX at the public scanner and restoration boundary.

use kumosql_sql::sqlx::{
    dynamic_sentinels, is_relation_reference, is_table_reference, mask_sqlx_by_content,
    restore_sqlx_after_rewrite, restore_sqlx_interpolations, sql_comment_spans, RefFunction,
    SqlxSectionKind,
};
use kumosql_sql::{
    looks_like_sqlx, mask_sqlx, parse_sqlx_config, parse_statements, restore_sqlx,
    split_sqlx_sections, MaskedSqlx,
};

fn round_trip(sql: &str) -> MaskedSqlx {
    let masked = mask_sqlx(sql).unwrap();
    for item in &masked.restorations {
        assert_eq!(&sql[item.span.start..item.span.end], item.original);
        assert!(!sql.contains(&item.token));
        assert_eq!(masked.masked.matches(&item.token).count(), 1);
    }
    assert_eq!(restore_sqlx(&masked, &masked.masked).unwrap(), sql);
    masked
}

#[test]
fn a_token_cannot_borrow_underscores_from_a_neighbor() {
    for sql in [
        "SELECT '__sqlx_token_000${x}'",
        "SELECT '__sqlx_token_000_${x}'",
        "SELECT '${x}sqlx_token_001__', ${y}",
        "SELECT '${x}_sqlx_token_001__', ${y}",
        "SELECT '${x}sqlx_token_002${y}', ${z}",
        "SELECT '${x}_sqlx_token_002_${y}', ${z}",
        "SELECT '${x}sqlx_token_000${y}'",
    ] {
        let masked = round_trip(sql);
        assert_eq!(
            restore_sqlx_after_rewrite(&masked, &masked.masked).unwrap(),
            sql
        );
    }
}

#[test]
fn overlapping_copies_in_rewritten_sql_are_ambiguous() {
    for original in ["${x}", "${ref('t')}"] {
        let masked = mask_sqlx(original).unwrap();
        let token = &masked.restorations[0].token;
        for shared in [1, 2] {
            let joined = format!("{token}{}", &token[shared..]);
            assert!(restore_sqlx(&masked, &joined).is_err(), "{joined}");
            assert!(restore_sqlx_after_rewrite(&masked, &joined).is_err());
        }
    }
}

#[test]
fn reserved_interiors_cover_long_ordinals_and_edited_gaps() {
    let occupied = (0..1000)
        .map(|n| format!("sqlx_token_{n:03}"))
        .collect::<Vec<_>>()
        .join(" ");
    let sql = format!("/*{occupied}*/ SELECT '${{x}}', ${{y}}");
    let masked = round_trip(&sql);
    assert_eq!(masked.restorations[0].token, "__sqlx_token_1000__");
    assert_eq!(masked.restorations[1].token, "__sqlx_token_1001__");
    let rewritten = masked
        .masked
        .replace("SELECT '", "SELECT 'é_")
        .replace("', ", "', 1 + ");
    let expected = format!("/*{occupied}*/ SELECT 'é_${{x}}', 1 + ${{y}}");
    assert_eq!(restore_sqlx(&masked, &rewritten).unwrap(), expected);
}

#[test]
fn sections_ignore_decoy_headers_and_preserve_exact_bytes() {
    let decoys = "/*\nconfig {\njs {\npre_operations {\npost_operations {\ninput 'a' {\n*/\nSELECT r'''é\nconfig {\n''', \"\"\"\njs {\n\"\"\"";
    assert!(!looks_like_sqlx(decoys));
    let sql = format!(
        r#"{decoys};
config {{ description: "", tags: ['', ``] }}
js {{
    let i = 2; i--; const v = i / 2;
    const pattern = /[}}/]\{{/g; // }}'
    const value = `${{`${{ {{x: "}}"}}.x }}`}}`;
}}
pre_operations {{ SELECT '}}', ${{when(true, "}}", "")}} -- }}
}}
post_operations {{ SELECT r'''}}''' /* }} */ }}
input "a{{b" {{ SELECT 1 # }} '
}}
SELECT ${{`text
config {{
${{ctx.self()}}`}}"#
    );
    let sections = split_sqlx_sections(&sql).unwrap();
    let mut end = 0;
    for part in &sections {
        assert_eq!(part.span.start, end);
        end = part.span.end;
        assert_eq!(&sql[part.span.start..end], part.text);
    }
    assert_eq!(end, sql.len());
    let blocks: Vec<_> = sections.iter().filter(|p| p.is_block()).collect();
    assert_eq!(blocks.len(), 5);
    assert_eq!(
        parse_sqlx_config(&blocks[0].text)
            .unwrap()
            .description
            .as_deref(),
        Some("")
    );
    assert_eq!(blocks[4].kind, SqlxSectionKind::Input("a{b".into()));
    assert_eq!(blocks[4].body(), " SELECT 1 # } '\n");
    round_trip(&sections.last().unwrap().text);
}

#[test]
fn javascript_delimiters_and_fake_calls_do_not_escape_their_context() {
    let sql = r#"SELECT ${when(
    /ref('fake')[}/]\//giu.test(value) && a / b > 0, // } ctx.self()
    `x ${`${ctx.ref('real')}`} ${ /* } */ ctx.self() } \${ref("escaped")}`,
    "")}, ${value / 2 /* } ref("ignored") */}, ${ref('last')}"#;
    let m = round_trip(sql);
    assert_eq!(m.restorations.len(), 3);
    assert_eq!(m.refs.len(), 4, "{:?}", m.refs);
    assert_eq!(m.refs[0].function, RefFunction::When);
    assert_eq!(m.refs[0].args.len(), 3);
    assert_eq!(m.refs[1].target().unwrap().name, "real");
    assert!(m.refs[1].nested && m.refs[2].nested);
    assert_eq!(m.refs[2].function, RefFunction::SelfRef);
    assert_eq!(m.refs[3].target().unwrap().name, "last");
    for bad in ["${ref('x')", "${foo([})}", "${`${a}` ", "${/* }", "${/[/}"] {
        assert!(mask_sqlx(bad).is_err(), "{bad}");
    }
}

#[test]
fn comments_raw_literals_hash_and_backticks_keep_their_own_rules() {
    let sql = r#"SELECT r'\'-- ${a}', rb"""/* ${b} */""", `${ctx.self()}`,
        'é ${when(true, "WHERE value", "")}' -- ${broken
        /* ${ref("fake")} */ # don't /* -- ${ref('active')}
        , ${ref('next')}"#;
    let comments: Vec<_> = sql_comment_spans(sql)
        .into_iter()
        .map(|(a, b)| &sql[a..b])
        .collect();
    assert_eq!(comments, ["-- ${broken", "/* ${ref(\"fake\")} */"]);
    let m = round_trip(sql);
    assert_eq!(m.restorations.len(), 6);
    assert!(!m.masked.contains("WHERE"));
    assert_eq!(
        m.refs
            .iter()
            .filter_map(|r| r.target().map(|t| t.name))
            .collect::<Vec<_>>(),
        ["active", "next"]
    );
}

#[test]
fn only_branch_boundaries_supply_synthetic_sql() {
    for (source, expected) in [
        ("${ref('where')}", "__sqlx_token_000__"),
        ("${ctx.resolve('order by')}", "__sqlx_token_000__"),
        ("${f('HAVING x')}", "__sqlx_token_000__"),
        (
            "${when(x, 'EXISTS (SELECT 1 WHERE a)', '')}",
            "__sqlx_token_000__",
        ),
        (
            "${when(check('WHERE', /[,}]/), `AND x IN (SELECT a FROM t WHERE b)`, ``)}",
            "AND __sqlx_token_000__",
        ),
        (
            "${ctx.when(true, '', 'QUALIFY x')}",
            "QUALIFY __sqlx_token_000__",
        ),
        ("${'order   by x'}", "ORDER BY __sqlx_token_000__"),
    ] {
        let m = round_trip(source);
        assert_eq!(m.masked, expected, "{source}");
        if m.restorations[0].whole {
            assert!(restore_sqlx(&m, "__sqlx_token_000__").is_err());
            assert!(restore_sqlx(&m, "OR __sqlx_token_000__").is_err());
        }
    }
    for empty in ["''", "\"\"", "``"] {
        let sql = format!("SELECT * FROM t WHERE 1 = 1 ${{when(incremental(), 'AND x', {empty})}}");
        let m = round_trip(&sql);
        parse_statements(&m.masked).unwrap();
        assert_eq!(
            restore_sqlx(&m, "SELECT * FROM t WHERE 1 = 1 and\n`__sqlx_token_000__`").unwrap(),
            sql
        );
        let m = round_trip(&format!(
            "SELECT * FROM t WHERE /* note */ ${{when(ok, 'x OR', {empty})}} y"
        ));
        assert!(m.masked.ends_with("__sqlx_token_000__ OR y"));
    }
}

#[test]
fn fragments_can_supply_their_own_whitespace() {
    for sql in [
        "SELECT * FROM t${' WHERE x'}",
        "SELECT * FROM t WHERE ${when(ok, /* } */ 'x AND ', '')}y",
        "SELECT * FROM t${when(ok, ' WHERE x', '')}${when(ok, ' AND y', '')}",
    ] {
        let m = round_trip(sql);
        assert!(m.restorations.iter().all(|item| item.whole));
        parse_statements(&m.masked).unwrap();
    }
    round_trip("SELECT `a`${operator}`b`");
}

#[test]
fn relation_count_changes_restore_every_copy_and_leave_existing_names_alone() {
    for call in [
        "${ref('t')}",
        "${resolve('s', 't')}",
        "${ref('p','s','t')}",
        "${ctx.ref({database:'p',schema:'s',name:'t'})}",
        "${ctx . resolve ({project:'p',dataset:'s',name:'t',})}",
        "${ctx.self()}",
        "${ self ( ) }",
    ] {
        assert!(
            is_table_reference(call) && is_relation_reference(call),
            "{call}"
        );
        let sql = format!("SELECT '__sqlx_token_000__' FROM {call}");
        let m = round_trip(&sql);
        assert!(m.opaque_tokens().is_empty());
        assert!(dynamic_sentinels(call).unwrap().is_empty());
        assert!(!mask_sqlx_by_content(call)
            .unwrap()
            .contains("__sqlx_token_"));
        let token = &m.restorations[0].token;
        assert_eq!(token, "__sqlx_token_001__");
        for copies in 0..=3 {
            let source = format!("SELECT * FROM `{token}`").repeat(copies);
            assert_eq!(
                restore_sqlx_after_rewrite(&m, &source).unwrap(),
                format!("SELECT * FROM {call}").repeat(copies)
            );
            assert_eq!(
                restore_sqlx_interpolations(&source, &m.restorations).is_ok(),
                copies == 1
            );
        }
    }
}

#[test]
fn computed_or_partial_calls_still_require_exactly_one_copy() {
    for expr in [
        "${ctx.ref(vars.table)}",
        "${ctx.self(x)}",
        "${ref(`${next()}`)}",
        "${ref({schema: v, name: 't'})}",
        "${ref('t') + ' OR true'}",
        "${ref({name:'t', extra: run()})}",
        "${notctx.ref('t')}",
        "${other.ctx.self()}",
        "${when(incremental(), 'x', '')}",
        "${ref('t', sideEffect())}",
    ] {
        let m = round_trip(expr);
        assert_eq!(m.opaque_tokens().len(), 1, "{expr}");
        assert!(restore_sqlx(&m, "").is_err());
        assert!(restore_sqlx(&m, &m.masked.repeat(2)).is_err());
        assert!(restore_sqlx_after_rewrite(&m, "").is_err());
        assert!(restore_sqlx_after_rewrite(&m, &m.masked.repeat(2)).is_err());
        if expr.contains("notctx") || expr.contains("other.ctx") {
            assert!(m.refs.is_empty());
        }
    }
}
