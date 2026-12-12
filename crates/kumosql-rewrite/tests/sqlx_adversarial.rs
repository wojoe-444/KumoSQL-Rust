//! Exercise the SQLX boundary through the public rewrite driver.

use kumosql_rewrite::{apply_rule, RewriteResult, VerificationStatus};
use kumosql_sql::{mask_sqlx, parse_statements, split_sqlx_sections};

fn rewrite(rule: &str, sql: &str) -> RewriteResult {
    let result = apply_rule(rule, sql).unwrap();
    assert!(
        !result.diagnostics.iter().any(|d| matches!(
            d.code.as_str(),
            "output_parse_error" | "parse_error" | "sqlx_parse_error" | "sqlx_restore_error"
        )),
        "{sql}: {:?}",
        result.diagnostics
    );
    assert!(!result.sql.contains("__sqlx_"), "{}", result.sql);
    let blocks = |source: &str| {
        split_sqlx_sections(source)
            .unwrap()
            .into_iter()
            .filter(|part| part.is_block())
            .collect::<Vec<_>>()
    };
    let before = blocks(sql);
    let after = blocks(&result.sql);
    assert!(before
        .iter()
        .map(|part| &part.text)
        .eq(after.iter().map(|part| &part.text)));
    for section in split_sqlx_sections(&result.sql).unwrap() {
        if !section.is_block() && !section.text.trim().is_empty() {
            let masked = mask_sqlx(&section.text).unwrap();
            parse_statements(&masked.masked).unwrap();
        }
    }
    result
}

#[test]
fn unused_cte_can_drop_its_only_relation_placeholder() {
    for relation in [
        "${ref('input')}",
        "${ref('p','d','t')}",
        "${ctx.self()}",
        "${ctx.resolve({database:'p',schema:'d',name:'t'})}",
    ] {
        let sql = format!("WITH unused AS (SELECT x FROM {relation}) SELECT 1 AS x");
        let result = rewrite("remove_unused_ctes", &sql);
        assert_eq!(result.changes, 1, "{result:?}");
        assert_eq!(result.sql.trim(), "SELECT 1 AS x");
        assert_eq!(result.verification.status, VerificationStatus::Proven);
    }
}

#[test]
fn identical_relations_make_ctes_equivalent_but_different_relations_stay_distinct() {
    let sql = "WITH a AS (SELECT id FROM ${ctx.ref('p','d','t')}),\n\
               b AS (SELECT id FROM ${ctx.ref('p','d','t')}),\n\
               c AS (SELECT id FROM a), d AS (SELECT id FROM b)\n\
               SELECT c.id FROM c JOIN d ON c.id = d.id";
    let result = rewrite("deduplicate_ctes", sql);
    assert_eq!(result.changes, 1, "{result:?}");
    assert_eq!(result.sql.matches("${ctx.ref('p','d','t')}").count(), 1);
    assert_eq!(result.verification.status, VerificationStatus::Proven);
    let different = sql.replacen("'t'", "'other'", 1);
    assert_eq!(rewrite("deduplicate_ctes", &different).sql, different);
}

#[test]
fn literal_references_survive_cleanup_between_immutable_blocks() {
    let prefix = r#"config { type: "table", description: "" }
js { const a = /[}]/.test("}"); const b = `${`${a}`}`; }
pre_operations { SELECT '}' /* } */ }
"#;
    let suffix = "\npost_operations { SELECT r''' } ''' }\n";
    for relation in [
        "${ctx.ref('p','d','where')}",
        "${ctx.self()}",
        "${ref({database:'p', schema:'d', name:'having'})}",
        "${resolve('d','qualify')}",
    ] {
        let sql = format!("{prefix}SELECT x FROM {relation} WHERE 1 = 1 AND x > 0{suffix}");
        let result = rewrite("remove_trivial_predicates", &sql);
        // Fold 1 = 1 to TRUE, then remove the redundant AND operand.
        assert_eq!(result.changes, 2, "{result:?}");
        assert_eq!(
            result.sql,
            format!("{prefix}SELECT x FROM {relation} WHERE x > 0{suffix}")
        );
        assert_eq!(result.verification.status, VerificationStatus::Proven);
    }
}

#[test]
fn dynamic_fragments_are_kept_while_a_neighboring_statement_changes() {
    for fragment in [
        r#"WHERE 1 = 1 ${when(incremental(), "AND x > 1", "")}"#,
        "WHERE 1 = 1 ${when(ok, `AND x IN (SELECT x FROM ${ctx.self()} WHERE x > 1)`, '')}",
        "WHERE ${when(ok, 'x OR', ``)} y",
        "${when(/[},]/.test(a), 'WHERE x > 1', '')}",
        "WHERE ${when(ok, `EXISTS (SELECT 1 WHERE x)`, 'TRUE')}",
    ] {
        let first = format!("SELECT x FROM ${{ref('t')}} {fragment};");
        let sql = format!("{first}\nSELECT x FROM ${{ctx.ref('other')}} WHERE TRUE");
        let result = rewrite("remove_trivial_predicates", &sql);
        assert_eq!(result.changes, 1, "{result:?}");
        assert_eq!(
            result.sql,
            format!("{first}\nSELECT x FROM ${{ctx.ref('other')}}")
        );
        assert!(result
            .diagnostics
            .iter()
            .any(|d| d.code == "sqlx_expression_kept"));
    }
}
