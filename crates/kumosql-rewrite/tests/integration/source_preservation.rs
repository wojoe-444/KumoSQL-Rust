//! Synthetic regressions for edits across trivia, SQLX sections and rule passes.

use kumosql_rewrite::{apply_rule, apply_rules, canonical_rule_order, check_idempotence};
use kumosql_sql::{mask_sqlx, parse_statements, token::comments};

fn comment_texts(sql: &str) -> Vec<String> {
    comments(sql).unwrap().into_iter().map(|c| c.text).collect()
}

#[test]
fn inlining_keeps_the_projection_comment_out_of_join_inputs() {
    let source = "WITH unused AS (\n  SELECT id, flag FROM `p.d.t0`\n),\n\
        a AS (\n  SELECT id, flag FROM `p.d.t1`\n),\n\
        b AS (\n  SELECT id, flag FROM a AS src\n),\n\
        c AS (\n  SELECT\n    id,\n    flag,\n  FROM `p.d.t3`\n),\n\
        d AS (\n  SELECT\n    x.id,\n    x.flag, -- note\n  FROM b AS x JOIN c AS y ON x.id = y.id\n)\n\
        SELECT\n  id,\n  flag,\nFROM d";
    for note in ["-- note", "# note", "/* note */"] {
        let sql = source.replace("-- note", note);
        let result = apply_rule("inline_single_use_ctes", &sql).unwrap();
        assert!(result.rule_success && result.changes == 4, "{result:?}");
        assert_eq!(comment_texts(&result.sql), [note]);
        let (before, after) = result.sql.split_once(note).unwrap();
        assert!(before.trim_end().ends_with("x.flag"), "{}", result.sql);
        assert!(after.trim_start().starts_with("FROM ("), "{}", result.sql);
    }
}

#[test]
fn adjacent_anchors_preserve_the_original_spacing() {
    let query = "SELECT\n  id    -- identifier\n  FROM   t /* source */";
    let source = format!("{query} WHERE TRUE");
    let result = apply_rule("remove_trivial_predicates", &source).unwrap();
    assert_eq!(result.sql.trim_end(), query);
}

#[test]
fn removing_a_predicate_keeps_both_comments_in_the_cte() {
    let sql = "WITH c AS (\n  SELECT a\n  FROM t -- note\n  WHERE 1 = 1\n  -- trailing\n)\nSELECT a FROM c";
    let result = apply_rule("remove_trivial_predicates", sql).unwrap();
    assert!(
        result.rule_success && !result.sql.contains("WHERE"),
        "{result:?}"
    );
    assert_eq!(comment_texts(&result.sql), ["-- note", "-- trailing"]);
    let (cte, _) = result.sql.split_once(')').unwrap();
    assert_eq!(comment_texts(cte), ["-- note", "-- trailing"]);
}

#[test]
fn edits_keep_order_multiplicity_and_line_boundaries() {
    for (rule, source) in [
        ("remove_unused_ctes", "WITH /* same */ dead AS (SELECT -- π\r\n 1 /* same */ AS x # gone\n) SELECT 2; -- end"),
        ("deduplicate_ctes", "WITH a AS (SELECT 1 AS x), -- second\n b AS (SELECT /* marker */ 1 AS x # tail\n) SELECT x FROM b"),
        ("inline_single_use_ctes", "WITH a AS (SELECT -- nested\n x /* inner */ FROM t) SELECT /* outer */ x FROM -- before\n a"),
        ("lift_subqueries", "SELECT /* outer */ s.x FROM (SELECT -- inner\n x FROM t # tail\n) AS s"),
        ("remove_trivial_predicates", "SELECT 1 WHERE /* a */ TRUE -- b\n AND /* c */ TRUE; SELECT 2 WHERE # d\n TRUE;"),
        ("remove_redundant_parentheses", "SELECT a / (/* divisor */ b) AS x, a - (-- subtract\n b) AS y, ('-- literal') AS z FROM t"),
    ] {
        let result = apply_rule(rule, source).unwrap();
        assert!(result.rule_success && result.changes > 0, "{rule}: {result:?}");
        assert_eq!(comment_texts(&result.sql), comment_texts(source), "{rule}: {}", result.sql);
        assert_eq!(parse_statements(&result.sql).unwrap().len(), parse_statements(source).unwrap().len());
    }
}

#[test]
fn every_token_boundary_can_hold_trivia_during_a_structural_edit() {
    let sql = "WITH a AS (SELECT x FROM t WHERE TRUE), b AS (SELECT x FROM t WHERE TRUE) \
        SELECT x FROM b WHERE x > 1 ORDER BY x;";
    let mut annotated = String::new();
    for (i, token) in kumosql_sql::tokenize(sql).unwrap().iter().enumerate() {
        annotated.push_str(&token.text);
        match i % 3 {
            0 => annotated.push_str(" /* repeat */ "),
            1 => annotated.push_str(&format!(" -- {i}\r\n")),
            _ => annotated.push_str(&format!(" # {i}\n")),
        }
    }
    for rule in [
        "remove_unused_ctes",
        "deduplicate_ctes",
        "remove_trivial_predicates",
        "inline_single_use_ctes",
    ] {
        let clean = apply_rule(rule, sql).unwrap();
        let edited = apply_rule(rule, &annotated).unwrap();
        assert!(edited.rule_success && edited.changes > 0, "{edited:?}");
        assert_eq!(
            comment_texts(&edited.sql),
            comment_texts(&annotated),
            "{rule}"
        );
        assert_eq!(
            parse_statements(&edited.sql).unwrap(),
            parse_statements(&clean.sql).unwrap(),
            "{rule}"
        );
    }
}

#[test]
fn drops_only_the_removed_relations_and_keeps_sqlx_sections() {
    for relation in [r#"${ref("unused")}"#, r#"${ref("s", "t")}"#] {
        let dead = format!("WITH unused AS (SELECT x FROM {relation}) SELECT 1 AS x");
        let result = apply_rule("remove_unused_ctes", &dead).unwrap();
        assert!(result.rule_success, "{result:?}");
        assert_eq!(result.sql, "SELECT 1 AS x");
    }

    let source = "config { type: 'view' }\r\n\r\n  WITH dead AS (SELECT x FROM ${self()}), \
        gone AS (SELECT x FROM ${resolve('gone')}) SELECT x FROM ${ref('kept')}\r\n";
    let result = apply_rule("remove_unused_ctes", source).unwrap();
    assert!(result.rule_success, "{result:?}");
    assert_eq!(
        result.sql,
        "config { type: 'view' }\r\n\r\n  SELECT x FROM ${ref('kept')}\r\n"
    );
    assert_eq!(result.changes, 2);
}

#[test]
fn identical_sqlx_relations_deduplicate_but_distinct_ones_do_not() {
    let sql = "WITH a AS (SELECT x FROM ${ref('t')}), b AS (SELECT /* keep */ x FROM ${ref('t')}) SELECT x FROM b";
    let result = apply_rule("deduplicate_ctes", sql).unwrap();
    assert!(result.rule_success && result.changes == 1, "{result:?}");
    assert_eq!(result.sql.matches("${ref('t')}").count(), 1);
    assert_eq!(result.sql.matches("/* keep */").count(), 1);
    assert!(!result.sql.contains("__sqlx_token_"));
    let different = sql.replacen("${ref('t')}", "${ref('other')}", 1);
    assert_eq!(
        apply_rule("deduplicate_ctes", &different).unwrap().sql,
        different
    );
}

#[test]
fn shared_relation_names_do_not_change_quoted_interpolations() {
    let source = "SELECT '${ref('t')}' FROM ${ref('t')} a JOIN ${ref('t')} b ON a.id = b.id";
    let masked = mask_sqlx(source).unwrap();
    let shared = masked.rewrite_mask();
    assert!(shared.contains(&format!("'{}'", masked.restorations[0].token)));
    assert_ne!(shared, masked.masked);
    assert_eq!(
        kumosql_sql::sqlx::restore_sqlx_after_rewrite(&masked, &shared).unwrap(),
        source
    );
    assert_eq!(
        kumosql_sql::restore_sqlx(&masked, &masked.masked).unwrap(),
        source
    );
}

#[test]
fn strict_restoration_and_dynamic_expressions_stay_guarded() {
    use kumosql_sql::sqlx::{restore_sqlx, restore_sqlx_after_rewrite};
    let pure = mask_sqlx("SELECT * FROM ${ref('where')}").unwrap();
    let repeated = format!("{} UNION ALL {}", pure.masked, pure.masked);
    assert!(restore_sqlx(&pure, &repeated).is_err());
    assert!(restore_sqlx(&pure, "SELECT 1").is_err());
    assert_eq!(
        restore_sqlx_after_rewrite(&pure, &repeated).unwrap(),
        "SELECT * FROM ${ref('where')} UNION ALL SELECT * FROM ${ref('where')}"
    );
    assert!(restore_sqlx_after_rewrite(&pure, "SELECT __sqlx_token_999__").is_err());
    for expr in [
        "${value}",
        "${ref(name)}",
        "${ref(`t_${nextName()}`)}",
        "${when(flag, 'x AND')}",
    ] {
        let masked = mask_sqlx(&format!("SELECT 1 WHERE {expr}")).unwrap();
        assert!(restore_sqlx_after_rewrite(&masked, "SELECT 1").is_err());
        assert!(restore_sqlx_after_rewrite(&masked, &masked.masked.repeat(2)).is_err());
    }
}

#[test]
fn canonical_cleanup_revisits_ctes_after_distinct_and_then_does_no_work() {
    let order = canonical_rule_order();
    for relation in ["t", "${ref('t')}"] {
        let sql = format!(
            "WITH a AS (SELECT DISTINCT id FROM {relation} GROUP BY id), \
            b AS (SELECT id FROM {relation} GROUP BY id) \
            SELECT a1.id FROM a AS a1 CROSS JOIN a AS a2 CROSS JOIN b AS b1 CROSS JOIN b AS b2"
        );
        let result = apply_rules(&order, &sql).unwrap();
        assert!(result.steps.iter().all(|s| s.rule_success), "{result:?}");
        assert!(
            result
                .steps
                .iter()
                .any(|s| s.rule == "deduplicate_ctes" && s.changes > 0),
            "{result:?}"
        );
        assert!(!result.sql.contains("__sqlx_token_"));
        let check = check_idempotence(&order, &sql).unwrap();
        assert!(check.idempotent, "{check:?}");
    }
}

#[test]
fn canonical_pipeline_stabilizes_dense_trivia_in_sql_and_sqlx() {
    let order = canonical_rule_order();
    for relation in ["t", "${ref('t')}"] {
        let sql = format!(
            "-- start\nWITH /* a */ unused AS (SELECT # dead\n 2), \
            src AS (SELECT /* id */ ((id)) AS id FROM {relation} WHERE -- yes\n TRUE) \
            SELECT /* one */ DISTINCT id FROM /* two */ src WHERE (TRUE AND (id > 0)) \
            GROUP BY /* three */ id HAVING TRUE ORDER BY id; -- end\n"
        );
        let result = apply_rules(&order, &sql).unwrap();
        assert!(result.steps.iter().all(|s| s.rule_success), "{result:?}");
        assert!(
            !result.sql.contains("unused") && !result.sql.contains("__sqlx_token_"),
            "{}",
            result.sql
        );
        assert_eq!(
            comment_texts(&mask_sqlx(&result.sql).unwrap().masked),
            comment_texts(&mask_sqlx(&sql).unwrap().masked)
        );
        let check = check_idempotence(&order, &sql).unwrap();
        assert!(check.idempotent, "{check:?}");
    }
}
