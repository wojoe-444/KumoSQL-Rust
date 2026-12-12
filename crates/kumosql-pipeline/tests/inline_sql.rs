//! Every input here is a string. No files, project settings or external profiles are needed.

use kumosql_pipeline::{
    action_records, assess_change, project_findings, transform_summary, ChangeKind, ColumnRef,
    ModelKind, Pipeline, Target,
};

#[test]
fn a_single_action_and_sql_string_literals_keep_their_identity() {
    let pipeline = Pipeline::from_sql(
        r#"config { type: "view", schema: "mart", name: "example" }
           SELECT 42 AS value"#,
    );
    assert_eq!(pipeline.models["mart.example"].kind, ModelKind::View);
    assert_eq!(pipeline.output_columns("mart.example"), ["value"]);

    let sql = String::from(r#"SELECT '${ref("orders")}' AS example"#);
    let pipeline = Pipeline::from_sql(&sql);
    assert_eq!(pipeline.models["query"].kind, ModelKind::Sql);
    assert_eq!(pipeline.models["query"].sql, sql);
    let named = Pipeline::from_sql(("example", sql.as_str()));
    assert_eq!(named.models["example"].sql, sql);
    assert!(named.models["example"].dependencies.is_empty());
}

#[test]
fn mixed_sql_and_sqlx_resolve_forward_refs_and_trace_changes() {
    let pipeline = Pipeline::from_sql([
        (
            "mart.totals",
            r#"config { type: "view", tags: ["finance"] }
               SELECT SUM(amount) AS revenue FROM ${ref("stg", "orders")}"#,
        ),
        ("p.stg.orders", "SELECT amount FROM raw.orders"),
        ("schema", "CREATE TABLE raw.orders (amount NUMERIC)"),
    ]);
    assert!(
        pipeline.diagnostics.is_empty(),
        "{:?}",
        pipeline.diagnostics
    );
    assert_eq!(pipeline.models["p.stg.orders"].kind, ModelKind::Sql);
    assert_eq!(pipeline.models["mart.totals"].kind, ModelKind::View);
    assert_eq!(pipeline.source_schema["raw.orders"]["amount"], "NUMERIC");
    let trace = pipeline.trace_column(&ColumnRef::new("mart.totals", "revenue"));
    assert!(trace.complete());
    assert_eq!(
        trace.sources,
        [ColumnRef::new("raw.orders", "amount")].into()
    );

    let impact = assess_change(
        &pipeline,
        ChangeKind::DropColumn,
        "p.stg.orders",
        Some("amount"),
        &[],
    )
    .unwrap();
    assert!(impact.affected.iter().any(|a| a.model == "mart.totals"));
    let actions = action_records(&pipeline);
    assert!(actions.actions.iter().all(|a| a.file.is_none()));
    let totals = actions.actions.iter().find(|a| a.name == "totals").unwrap();
    assert_eq!(totals.tags, ["finance"]);
    assert_eq!(totals.refs.len(), 1);
    assert_eq!(totals.refs[0].database, "p");
    assert_eq!(totals.refs[0].schema, "stg");
    assert_eq!(totals.refs[0].name, "orders");
    let report = transform_summary(&pipeline, Some("mart.totals"));
    assert_eq!(report.tables[0].breaking_columns[0].column, "revenue");
}

#[test]
fn bare_refs_and_config_declarations_work_without_defaults() {
    let inputs = vec![
        (
            "raw.orders".to_owned(),
            r#"config { type: "declaration" }"#.to_owned(),
        ),
        (
            "stg.original".into(),
            r#"config { name: "clean", disabled: true }
            SELECT amount FROM ${ref("orders")}"#
                .into(),
        ),
        (
            "report".into(),
            r#"SELECT amount FROM ${ref("clean")}"#.into(),
        ),
    ];
    let pipeline = Pipeline::from_sql(inputs.as_slice());
    assert_eq!(
        pipeline.sources["raw.orders"],
        Target::new("", "raw", "orders")
    );
    assert!(pipeline.upstream()["stg.clean"].contains("raw.orders"));
    assert!(pipeline.upstream()["report"].contains("stg.clean"));
    assert!(project_findings(&pipeline)
        .iter()
        .any(|f| f.check == "disabled_read_by_enabled"
            && f.table == "stg.clean"
            && f.related == ["report"]));
    assert!(Pipeline::from_sql(inputs).models.contains_key("report"));
}

#[test]
fn definition_conflicts_use_real_column_meanings() {
    let pipeline = Pipeline::from_sql([
        ("daily", "SELECT SUM(amount) AS revenue FROM raw.sales"),
        ("copy", r#"SELECT revenue FROM ${ref("daily")}"#),
        ("other", "SELECT MAX(amount) AS revenue FROM raw.sales"),
    ]);
    let report = pipeline.definition_conflicts();
    let term = &report.terms["revenue"];
    assert!(term.conflict());
    assert_eq!(term.tables(), 3);
    assert_eq!(term.definitions.len(), 2);
}

#[test]
fn duplicate_names_are_reported_and_unknown_refs_stay_unknown() {
    let pipeline = Pipeline::from_sql([
        ("a", "SELECT 1 AS old_value"),
        ("a", r#"SELECT amount FROM ${ref("missing")}"#),
    ]);
    assert!(pipeline
        .diagnostics
        .iter()
        .any(|d| d.code == "duplicate_model"));
    assert_eq!(
        action_records(&pipeline).actions[0].unresolved_refs,
        ["missing"]
    );
    assert!(pipeline.sources.is_empty());
}
