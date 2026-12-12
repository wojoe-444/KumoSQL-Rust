//! Direct in-memory SQLX through the rewrite APIs. All tables and expressions are synthetic.

use std::sync::Arc;

use kumosql_pipeline::Pipeline;
use kumosql_prover::synthetic::{
    generate_synthetic_dataset, QueryRunner, SyntheticDataset, SyntheticSchema,
};
use kumosql_rewrite::query_optimizer::{has_top_level_order, prove, search_deletions, size};
use kumosql_rewrite::sql_simplify::simpler_forms_with_limit;
use kumosql_rewrite::{
    apply_rule, attach_synthetic_check, find_upstream_filter_proposals,
    find_upstream_filter_proposals_script, find_upstream_filter_proposals_sql, optimize,
    rewrite_candidates, simpler_forms, tidy, verify_rewrite, Catalog, EvalRunner, OptimizeOptions,
    RewriteResult, SyntheticCheckOptions, SYNTHETIC_KIND,
};

const FULL: &str = r#"config { type: "table", name: "current_rows" }
js { if (true) {{ const unused = 1; }} }
SELECT v.id AS id
FROM (SELECT e.id FROM ${ref("events")} AS e JOIN ${self()} AS s ON e.id = s.id
      ${when(incremental(), "WHERE e.id > 0")}) AS v
WHERE 1 = 1
"#;

fn assert_restored(sql: &str) {
    assert!(
        sql.starts_with(FULL.split("SELECT").next().unwrap()),
        "{sql}"
    );
    for expr in [
        r#"${ref("events")}"#,
        "${self()}",
        r#"${when(incremental(), "WHERE e.id > 0")}"#,
    ] {
        assert_eq!(sql.matches(expr).count(), 1, "{sql}");
    }
    assert!(!sql.contains("__sqlx_"), "{sql}");
}

fn synthetic(before: &str, after: &str) -> String {
    let result = RewriteResult {
        rule: "example".into(),
        input_sql: before.into(),
        sql: after.into(),
        changes: 1,
        diagnostics: vec![],
        verification: verify_rewrite(before, after, None),
        rule_success: true,
    };
    let mut schema = SyntheticSchema::new();
    for name in ["d.events", "current_rows"] {
        schema.insert(name.into(), [("id".into(), "INT64".into())].into());
    }
    let options = SyntheticCheckOptions {
        runner: Arc::new(|sql: &str, data: &SyntheticDataset| {
            assert!(!kumosql_sql::looks_like_sqlx(sql) && !sql.contains("__sqlx_"));
            assert!(!sql.contains("unused"));
            EvalRunner.run(sql, data)
        }),
        ..SyntheticCheckOptions::default().with_seeds([0, 1])
    };
    let result = attach_synthetic_check(&result, &schema, &options).unwrap();
    let check = result
        .verification
        .checks
        .iter()
        .find(|c| c.kind == SYNTHETIC_KIND)
        .unwrap();
    let evidence = check.to_json().to_string();
    for private in ["__sqlx_", "SELECT", "events", "unused"] {
        assert!(!evidence.contains(private), "{evidence}");
    }
    check.outcome.clone()
}

#[test]
fn full_sqlx_matrix_preserves_templates_and_refuses_unverified_claims() {
    let catalog = Catalog::default();
    let tidied = tidy(FULL, None);
    assert_restored(&tidied);
    assert!(!tidied.contains(" AS id"), "{tidied}");
    let candidates = rewrite_candidates(FULL, &catalog);
    assert!(!candidates.is_empty());
    for candidate in candidates {
        assert_eq!(candidate.snapshots.last(), Some(&candidate.sql));
        assert_eq!(candidate.steps.len(), candidate.snapshots.len());
        for text in candidate.snapshots {
            assert_restored(&text);
        }
    }
    let forms = simpler_forms(FULL, None);
    assert!(!forms.is_empty());
    assert_eq!(simpler_forms_with_limit(FULL, None, 1), forms[..1]);
    for form in forms {
        assert_restored(&form);
    }
    // The expansion could introduce a correlated read. Moving it into a CTE
    // would change its scope even if every interpolation were restored.
    let kept = apply_rule("lift_subqueries", FULL).unwrap();
    assert_eq!(kept.changes, 0);
    assert_eq!(kept.sql, FULL);
    assert!(!kept.rule_success);
    assert_restored(&kept.sql);
    assert!(!format!("{:?}", kept.verification).contains("__sqlx_"));
    let outcome = optimize(FULL, &catalog, &OptimizeOptions::default());
    assert!(outcome.sql.is_none(), "{outcome:?}");
    assert!(!outcome.reason.contains("parses") && !outcome.reason.contains("__sqlx_"));
    assert_eq!(synthetic(FULL, &tidied), "not_run");
    for advice in [
        find_upstream_filter_proposals_sql([("current_rows", FULL)], None, &[]),
        find_upstream_filter_proposals_script(FULL, None, &[]),
    ] {
        assert!(advice.proposals.is_empty());
        assert_eq!(advice.refusals[0].reason, "graph_incomplete");
        assert!(!advice.to_json().to_string().contains("__sqlx_"));
    }
}

#[test]
fn lifting_a_static_filter_preserves_sqlx_blocks_and_relations() {
    let sql = FULL.replace(
        r#"${when(incremental(), "WHERE e.id > 0")}"#,
        "WHERE e.id > 0",
    );
    let lifted = apply_rule("lift_subqueries", &sql).unwrap();
    assert!(lifted.rule_success && lifted.changes > 0, "{lifted:?}");
    assert!(lifted.sql.starts_with(FULL.split("SELECT").next().unwrap()));
    for expr in [r#"${ref("events")}"#, "${self()}"] {
        assert_eq!(lifted.sql.matches(expr).count(), 1, "{lifted:?}");
    }
    assert!(!lifted.sql.contains("__sqlx_"));
    assert!(!format!("{:?}", lifted.verification).contains("__sqlx_"));
}

#[test]
fn proven_sqlx_keeps_blocks_callbacks_and_deletion_steps_in_source_form() {
    let sql = "config { type: 'view' }\r\n-- heading\r\njs { const x = 1; }\r\nSELECT id FROM ${ref('events')} WHERE 1 = 1\r\npost_operations { SELECT 1 }\r\n";
    let catalog = Catalog::default();
    let options = OptimizeOptions {
        cost: Some(Arc::new(|text| {
            assert!(text.contains("${ref('events')}") && !text.contains("__sqlx_"));
            Some(1.0)
        })),
        ..Default::default()
    };
    let outcome = optimize(sql, &catalog, &options);
    let text = outcome
        .sql
        .as_ref()
        .unwrap_or_else(|| panic!("{outcome:?}"));
    assert!(text.starts_with(sql.split("SELECT id").next().unwrap()));
    assert!(text.ends_with("\r\npost_operations { SELECT 1 }\r\n"));
    assert!(!text.contains("WHERE"));
    assert!(prove(sql, text, &catalog));
    assert!(!prove(sql, &text.replace("events", "other"), &catalog));
    assert!(!prove(sql, &text.replace("view", "table"), &catalog));
    assert!(size(text) < size(sql));
    assert!(has_top_level_order(
        &sql.replace("WHERE 1 = 1", "ORDER BY id")
    ));
    let (deleted, steps) = search_deletions(sql, &catalog, 4, options.cost.as_ref());
    assert_eq!(steps, ["drop_predicate"]);
    assert_eq!(&deleted, text);
}

#[test]
fn static_refs_drive_filter_advice_and_synthetic_evidence() {
    let base = "config { type: 'view' }\nSELECT id FROM ${ref('raw')}";
    let reader = "js { const x = 1; }\nSELECT id FROM ${ref('events')} WHERE id > 0";
    let models = [("d.events", base), ("d.reader", reader)];
    let pipeline = Pipeline::from_queries(models, None);
    let prepared = pipeline.models["d.reader"].sql.clone();
    let _ = pipeline.all_diagnostics(); // previously cached analysis must not be reused
    let script = "config { type: 'operations' }\nCREATE TABLE d.events AS SELECT id FROM ${ref('raw')}; CREATE VIEW d.reader AS SELECT id FROM ${ref('d', 'events')} WHERE id > 0;";
    for advice in [
        find_upstream_filter_proposals(&pipeline, &[]),
        find_upstream_filter_proposals_sql(models, None, &[]),
        find_upstream_filter_proposals_script(script, None, &[]),
    ] {
        assert_eq!(advice.proposals.len(), 1, "{advice:?}");
        assert_eq!(advice.proposals[0].predicate, "id > 0");
        assert_eq!(advice.proposals[0].model, "table:d.events");
    }
    assert_eq!(pipeline.models["d.reader"].raw_text, reader);
    assert_eq!(pipeline.models["d.reader"].sql, prepared);
    let sql = "config { name: 'current_rows' }\njs { const unused = 1; }\nSELECT id FROM ${ref('events')} WHERE 1=1";
    assert_eq!(synthetic(sql, &sql.replace(" WHERE 1=1", "")), "passed");
    assert_eq!(synthetic(sql, &sql.replace("1=1", "1=0")), "failed");
    assert_eq!(synthetic(sql, &sql.replace("unused", "other")), "not_run");
    let own = sql.replace("ref('events')", "self()");
    assert_eq!(synthetic(&own, &own.replace(" WHERE 1=1", "")), "passed");

    let schema =
        SyntheticSchema::from([("d.events".into(), [("id".into(), "INT64".into())].into())]);
    let data = generate_synthetic_dataset(&schema, 0).unwrap();
    assert_eq!(
        EvalRunner.run(sql, &data).unwrap(),
        EvalRunner.run("SELECT id FROM `d.events`", &data).unwrap()
    );
    assert!(EvalRunner.run(FULL, &data).is_err());
}

#[test]
fn unresolved_reads_never_support_a_filter_or_a_synthetic_comparison() {
    let sql = "SELECT id FROM ${ref('events')} WHERE id > 0";
    let dynamic = "SELECT id FROM ${ref(sourceName)}";
    let result = find_upstream_filter_proposals_sql(
        [
            ("d.events", "SELECT id FROM raw"),
            ("a", sql),
            ("b", dynamic),
        ],
        None,
        &[],
    );
    assert!(result.proposals.is_empty());
    assert_eq!(result.refusals[0].reason, "graph_incomplete");
    assert!(!result.to_json().to_string().contains("sourceName"));
    assert_eq!(synthetic(sql, dynamic), "not_run");
    let ambiguous = find_upstream_filter_proposals_sql(
        [
            ("d.events", "SELECT id FROM raw"),
            ("other.events", "SELECT id FROM raw"),
            ("reader", sql),
        ],
        None,
        &[],
    );
    assert!(ambiguous.proposals.is_empty());
    assert_eq!(ambiguous.refusals[0].reason, "graph_incomplete");
}

#[test]
fn malformed_and_lossy_inputs_do_not_escape_as_partial_sql() {
    for sql in [
        "config { type: 'table'\nSELECT 1",
        "js {}\nSELECT id FROM ${ref('events')",
        "SELECT 1\njs {}\nSELECT 2",
    ] {
        assert_eq!(tidy(sql, None), sql);
        assert!(simpler_forms(sql, None).is_empty());
        assert!(rewrite_candidates(sql, &Catalog::default()).is_empty());
        assert!(
            optimize(sql, &Catalog::default(), &OptimizeOptions::default())
                .sql
                .is_none()
        );
    }
    let sql = "WITH unused AS (SELECT id FROM ${ref('events')}) SELECT 1 AS x";
    assert!(rewrite_candidates(sql, &Catalog::default()).is_empty());
    assert!(simpler_forms(sql, None).is_empty());
    let conditional =
        r#"SELECT id FROM ${ref('events')} WHERE 1=1 ${when(incremental(), "AND id > 0")}"#;
    assert!(rewrite_candidates(conditional, &Catalog::default()).is_empty());
    assert!(simpler_forms(conditional, None).is_empty());
}
