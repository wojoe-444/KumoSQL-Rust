//! Flexible base-unit inputs across `kumosql-refactor`: pipelines, plain `(name, sql)` maps,
//! and DDL/SQL scripts without on-disk Dataform `.sqlx` projects.

use std::collections::BTreeMap;

use indexmap::IndexMap;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SchemaFile, SourceSchema, Target};
use kumosql_refactor::consolidate::{consolidate_sql, fold_sql_queries, ConsolidateOptions};
use kumosql_refactor::incremental_fit::{
    advise_pipeline, advise_script, advise_sql, Action, AdviseOptions,
    SourceSchema as FitSourceSchema,
};
use kumosql_refactor::pipeline_equivalence::{prove_sql_models, ProveModelsOptions};
use kumosql_refactor::project_reduction::{
    project_score, project_score_sql, reduce_pipeline, reduce_queries, ReduceOptions,
};
use kumosql_refactor::shared_models::{
    extract_shared_cte_sql, repeated_ctes_pipeline, repeated_ctes_sql, ExtractOptions, PROVEN,
    PROVEN_WITH_ASSUMPTIONS, UNCHANGED,
};

fn orders_source_schema(key: &str) -> SourceSchema {
    let mut cols = IndexMap::new();
    cols.insert("order_id".to_string(), "INT64".to_string());
    cols.insert("customer_id".to_string(), "INT64".to_string());
    cols.insert("amount".to_string(), "INT64".to_string());
    cols.insert("status".to_string(), "STRING".to_string());
    cols.insert("last_upd_ts".to_string(), "TIMESTAMP".to_string());
    BTreeMap::from([(key.to_string(), cols)])
}

/// `amount * 2` can overflow, so these chains are proved only where both versions build.
fn accept_error_scope() -> kumosql_prover::admission::AdmissionPolicy {
    kumosql_prover::admission::AdmissionPolicy {
        authorized_facts: false,
        accept_error_scope: true,
        authorized_column_types: false,
    }
}

#[test]
fn incremental_fit_action_from_model_and_pipeline_sources() {
    let mut model = Model::new(
        Target::new("proj", "mart", "daily_revenue"),
        ModelKind::Table,
        "SELECT DATE(last_upd_ts) AS day, SUM(amount) AS revenue FROM raw.orders GROUP BY 1",
    )
    .with_path("definitions/mart/daily_revenue.sqlx");
    model.partition_by = Some("day".into());
    model.unique_keys = vec![vec!["day".into()]];

    let action = Action::from_model(&model);
    assert_eq!(action.name, "daily_revenue");
    assert_eq!(action.kind, "table");
    assert_eq!(action.path, "definitions/mart/daily_revenue.sqlx");
    assert_eq!(action.partition_by.as_deref(), Some("day"));
    assert_eq!(action.unique_key, vec!["day".to_string()]);
    assert!(action.error.is_empty());

    let mut masked = Model::new(
        Target::from_key("bad"),
        ModelKind::Table,
        "SELECT * FROM t WHERE x = __sqlx_token_000__",
    );
    masked.masked_tokens.push("__sqlx_token_000__".into());
    masked.masked_expressions.push("${vars.x}".into());
    assert!(!Action::from_model(&masked).error.is_empty());
}

#[test]
fn incremental_fit_advise_pipeline_sql_and_script() {
    // 1. advise_sql with qualified source_schema table name
    let schema = orders_source_schema("raw.orders");
    let advice = advise_sql(
        [
            (
                "mart.daily_revenue",
                "SELECT DATE(last_upd_ts) AS day, SUM(amount) AS revenue FROM raw.orders GROUP BY 1",
            ),
            (
                "mart.all_orders_count",
                "SELECT COUNT(*) AS n FROM raw.orders",
            ),
        ],
        Some(schema),
        &AdviseOptions::default(),
    );
    assert_eq!(advice.len(), 2);
    let daily = advice
        .iter()
        .find(|a| a.model == "daily_revenue")
        .expect("daily_revenue");
    assert_eq!(daily.status, "candidate", "{}", daily.to_json());
    assert_eq!(daily.edges[0].pattern.as_deref(), Some("partition_aligned"));
    assert_eq!(daily.edges[0].watermark.as_deref(), Some("last_upd_ts"));
    assert_eq!(daily.edges[0].watermark_basis, "source schema");

    let count = advice
        .iter()
        .find(|a| a.model == "all_orders_count")
        .expect("all_orders_count");
    assert_eq!(count.status, "blocked");

    // 2. advise_pipeline respects options.source_schema override and options.limit
    let pipeline = Pipeline::from_queries(
        [(
            "event_copy",
            "SELECT id, loaded_col, v FROM raw_events WHERE v > 0",
        )],
        None,
    );
    let no_override = advise_pipeline(&pipeline, &AdviseOptions::default());
    assert_eq!(no_override[0].status, "blocked");
    assert!(no_override[0]
        .all_blockers()
        .iter()
        .any(|b| b.code == "no_watermark"));

    let override_schema: FitSourceSchema = BTreeMap::from([(
        "raw_events".to_string(),
        vec![
            ("id".to_string(), "INT64".to_string()),
            ("loaded_col".to_string(), "TIMESTAMP".to_string()),
            ("v".to_string(), "INT64".to_string()),
        ],
    )]);
    let with_override = advise_pipeline(
        &pipeline,
        &AdviseOptions {
            source_schema: Some(override_schema),
            limit: Some(1),
            ..AdviseOptions::default()
        },
    );
    assert_eq!(with_override.len(), 1);
    assert_eq!(with_override[0].status, "candidate");
    assert_eq!(
        with_override[0].edges[0].watermark.as_deref(),
        Some("loaded_col")
    );

    // 3. advise_script with DDL + CTAS (including PRIMARY KEY NOT ENFORCED and PARTITION BY)
    let script = "\
        CREATE TABLE orders (\n\
            order_id INT64 NOT NULL PRIMARY KEY NOT ENFORCED,\n\
            last_upd_ts TIMESTAMP,\n\
            amount INT64\n\
        );\n\
        CREATE TABLE daily_orders\n\
        PARTITION BY day AS\n\
        SELECT DATE(last_upd_ts) AS day, SUM(amount) AS revenue\n\
        FROM orders\n\
        GROUP BY 1;\n\
        CREATE TABLE recent_orders AS\n\
        SELECT order_id, last_upd_ts, amount\n\
        FROM orders\n\
        WHERE amount > 0;\n";
    let script_advice = advise_script(script, None, &AdviseOptions::default());
    assert_eq!(script_advice.len(), 2);
    let daily_orders = script_advice
        .iter()
        .find(|a| a.model == "daily_orders")
        .unwrap();
    assert_eq!(
        daily_orders.status,
        "candidate",
        "{}",
        daily_orders.to_json()
    );
    assert_eq!(daily_orders.edges[0].partition.as_deref(), Some("day"));
    assert!(!daily_orders.edges[0].partition_suggested);
    let recent_orders = script_advice
        .iter()
        .find(|a| a.model == "recent_orders")
        .unwrap();
    assert_eq!(
        recent_orders.status,
        "candidate",
        "{}",
        recent_orders.to_json()
    );
    assert_eq!(
        recent_orders.edges[0].unique_key,
        vec!["order_id".to_string()]
    );

    // 4. advise_script with bare SELECT + SchemaFile::parse_ddl
    let ddl = SchemaFile::parse_ddl(
        "CREATE TABLE events (id INT64, event_ts TIMESTAMP, payload STRING);",
    )
    .unwrap();
    let bare = advise_script(
        "SELECT id, event_ts, payload FROM events",
        Some(&ddl),
        &AdviseOptions::default(),
    );
    assert_eq!(bare.len(), 1);
    assert_eq!(bare[0].model, "query");
    assert_eq!(bare[0].status, "candidate", "{}", bare[0].to_json());
    assert_eq!(bare[0].edges[0].watermark.as_deref(), Some("event_ts"));
}

#[test]
fn project_reduction_score_sql_and_reduce_queries() {
    let queries = vec![
        (
            "a",
            "SELECT order_id, amount FROM raw_orders WHERE status = 'paid'",
        ),
        ("b", "SELECT order_id, amount * 2 AS doubled FROM a"),
        ("c", "SELECT order_id, doubled FROM b WHERE doubled > 10"),
        ("unused", "SELECT order_id FROM raw_orders"),
    ];
    let schema = orders_source_schema("raw_orders");
    let pipeline = Pipeline::from_queries(queries.clone(), Some(schema.clone()));

    let score_sql = project_score_sql(queries.iter().map(|(_, sql)| *sql));
    assert_eq!(score_sql, project_score(&pipeline));

    let strict = reduce_queries(
        queries.clone(),
        &["c".to_string()],
        Some(schema.clone()),
        &ReduceOptions::default(),
    )
    .unwrap();
    // the default policy does not admit the overflow-scoped inline: only the unused model goes
    assert!(strict.verified, "{:?}", strict.notes);
    assert_eq!(strict.actions_after, 3);
    assert!(strict.changed.is_empty(), "{:?}", strict.changed);
    let reduction = reduce_queries(
        queries.clone(),
        &["c".to_string()],
        Some(schema.clone()),
        &ReduceOptions {
            admission: accept_error_scope(),
            ..ReduceOptions::default()
        },
    )
    .unwrap();
    assert!(reduction.verified, "{:?}", reduction.notes);
    assert!(
        matches!(reduction.verdict(), "proven" | "proven_with_assumptions"),
        "{}",
        reduction.verdict()
    );
    assert!(reduction.improved());
    assert_eq!(reduction.actions_before, 4);
    assert_eq!(reduction.actions_after, 1);
    assert!(reduction.changed.contains(&"c".to_string()));
    let file_actions: BTreeMap<&str, &str> = reduction
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.action.as_str()))
        .collect();
    assert_eq!(
        file_actions,
        BTreeMap::from([
            ("a.sql", "delete"),
            ("b.sql", "delete"),
            ("c.sql", "modify"),
            ("unused.sql", "delete"),
        ])
    );
    let c_file = reduction
        .files
        .iter()
        .find(|f| f.path == "c.sql")
        .expect("modified c.sql");
    assert!(!c_file.after.contains("${ref("), "{}", c_file.after);
    assert!(c_file.after.contains("raw_orders"), "{}", c_file.after);

    let full_copy = tempfile::TempDir::new().unwrap();
    for (name, sql) in &queries {
        std::fs::write(full_copy.path().join(format!("{name}.sql")), sql).unwrap();
    }
    reduction.apply(full_copy.path()).unwrap();
    let remaining: Vec<String> = std::fs::read_dir(full_copy.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(remaining, vec!["c.sql"]);
    assert_eq!(
        std::fs::read_to_string(full_copy.path().join("c.sql")).unwrap(),
        c_file.after
    );

    // Drop-only via reduce_pipeline
    let drop_only = reduce_pipeline(
        &pipeline,
        &["c".to_string()],
        &ReduceOptions {
            rewrite: false,
            ..ReduceOptions::default()
        },
    )
    .unwrap();
    assert!(drop_only.verified, "{:?}", drop_only.notes);
    assert_eq!(drop_only.actions_after, 3);
    assert_eq!(drop_only.removed.len(), 1);
    assert_eq!(drop_only.removed[0]["model"], "unused");
    let drop_actions: BTreeMap<&str, &str> = drop_only
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.action.as_str()))
        .collect();
    assert_eq!(drop_actions, BTreeMap::from([("unused.sql", "delete")]));

    let drop_copy = tempfile::TempDir::new().unwrap();
    for (name, sql) in &queries {
        std::fs::write(drop_copy.path().join(format!("{name}.sql")), sql).unwrap();
    }
    drop_only.apply(drop_copy.path()).unwrap();
    let mut after_drop: Vec<String> = std::fs::read_dir(drop_copy.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    after_drop.sort();
    assert_eq!(after_drop, vec!["a.sql", "b.sql", "c.sql"]);
}

#[test]
fn shared_models_repeated_ctes_sql_and_extract_shared_cte_sql() {
    let models = vec![
        (
            "m1",
            "WITH paid AS (\n  SELECT order_id, customer_id, amount\n  FROM raw_orders\n  WHERE status = 'paid' AND amount > 0\n)\nSELECT customer_id, SUM(amount) AS total FROM paid GROUP BY 1",
        ),
        (
            "m2",
            "WITH paid_orders AS (\n  SELECT order_id, customer_id, amount\n  FROM raw_orders\n  WHERE status = 'paid' AND amount > 0\n)\nSELECT order_id, amount FROM paid_orders",
        ),
        (
            "downstream",
            "SELECT order_id FROM m2 WHERE amount > 10",
        ),
    ];

    let groups = repeated_ctes_sql(models.clone(), 8);
    assert_eq!(groups.len(), 1, "{groups:?}");
    let group = &groups[0];
    assert!(group.extractable(), "{}", group.problem);
    assert_eq!(group.sites.len(), 2);

    let pipeline = Pipeline::from_queries(models.clone(), Some(orders_source_schema("raw_orders")));
    let from_pipeline = repeated_ctes_pipeline(&pipeline, 8);
    assert_eq!(from_pipeline.len(), 1);
    assert_eq!(from_pipeline[0].id, group.id);

    let extracted = extract_shared_cte_sql(
        models,
        &group.id,
        &ExtractOptions {
            name: Some("shared_paid".into()),
            pipeline: Some(&pipeline),
            min_nodes: Some(8),
            ..ExtractOptions::default()
        },
    )
    .unwrap();
    assert_eq!(extracted.name, "shared_paid");
    assert!(
        matches!(extracted.verdict(), PROVEN | PROVEN_WITH_ASSUMPTIONS),
        "{:?}",
        extracted.checks
    );
    assert!(extracted.shared_sql.contains("raw_orders"));
    assert_eq!(extracted.models.len(), 2);
    assert!(extracted.models["m1"].contains("FROM shared_paid"));
    assert!(extracted.models["m2"].contains("FROM shared_paid"));
    let down = extracted
        .checks
        .iter()
        .find(|c| c.model == "downstream")
        .expect("downstream check");
    assert_eq!(down.role, "downstream");
    assert_eq!(down.label, UNCHANGED);
}

#[test]
fn consolidate_sql_and_fold_sql_queries() {
    let models = vec![
        (
            "a",
            "SELECT order_id, amount FROM raw_orders WHERE status = 'paid'",
        ),
        ("b", "SELECT order_id, amount * 2 AS doubled FROM a"),
        ("c", "SELECT order_id, doubled FROM b WHERE doubled > 10"),
    ];
    let schema = orders_source_schema("raw_orders");

    // Out-of-order members are topologically sorted automatically
    let folded =
        fold_sql_queries(models.clone(), &["b".to_string(), "a".to_string()], "c").unwrap();
    assert!(folded.contains("WITH"), "{folded}");
    assert!(
        folded.contains("a_2 AS") || folded.contains("a AS"),
        "{folded}"
    );
    assert!(
        folded.contains("b_2 AS") || folded.contains("b AS"),
        "{folded}"
    );

    let consolidated = consolidate_sql(
        models.clone(),
        Some(schema.clone()),
        &["a".to_string(), "b".to_string()],
        "c",
        &ConsolidateOptions {
            admission: accept_error_scope(),
            ..ConsolidateOptions::default()
        },
    )
    .unwrap();
    assert!(consolidated.proven(), "{:?}", consolidated);
    assert_eq!(consolidated.folded, vec!["a".to_string(), "b".to_string()]);

    // Outside reader causes refusal
    let mut with_outside = models;
    with_outside.push(("outside", "SELECT order_id FROM b"));
    let err = consolidate_sql(
        with_outside,
        Some(schema),
        &["a".to_string(), "b".to_string()],
        "c",
        &ConsolidateOptions::default(),
    )
    .unwrap_err();
    assert!(err.readers.contains_key("b"), "{:?}", err);
}

#[test]
fn pipeline_equivalence_prove_sql_models() {
    let schema = orders_source_schema("raw_orders");
    let models = vec![
        (
            "a1",
            "SELECT order_id, amount FROM raw_orders WHERE status = 'paid'",
        ),
        ("b1", "SELECT order_id, amount * 2 AS doubled FROM a1"),
        (
            "a2",
            "SELECT order_id, amount FROM raw_orders WHERE 'paid' = status",
        ),
        ("b2", "SELECT order_id, amount * 2 AS doubled FROM a2"),
        ("other", "SELECT order_id FROM a1 WHERE amount > 1"),
    ];

    let eq = prove_sql_models(
        models.clone(),
        Some(schema.clone()),
        "b1",
        "b2",
        &ProveModelsOptions::default(),
    )
    .unwrap();
    assert!(eq.proven(), "{:?}", eq);
    assert!(
        eq.lemmas.iter().any(|l| l.contains("a2 ≡ a1")),
        "{:?}",
        eq.lemmas
    );

    let neq = prove_sql_models(
        models,
        Some(schema),
        "b1",
        "other",
        &ProveModelsOptions::default(),
    )
    .unwrap();
    assert!(!neq.proven());
}
