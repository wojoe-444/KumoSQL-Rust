//! Integration tests for flexible base-unit builders, DDL schema parsing,
//! manual lineage injection, single-query entrypoints, and in-memory loaders.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

use indexmap::IndexMap;
use kumosql_pipeline::git_repo::{pipeline_from_fetched, read_repository};
use kumosql_pipeline::impact::{assess_change, ChangeKind, Severity};
use kumosql_pipeline::job_sql::{parse_job_history_str, parse_manifest_str};
use kumosql_pipeline::lineage::Catalog;
use kumosql_pipeline::schema_change::{assess_schema_change, SchemaChange};
use kumosql_pipeline::*;
use tempfile::TempDir;

#[test]
fn ddl_schema_parsing_and_schema_file_auto_detection() {
    let ddl = r#"
        -- Ignore comments and non-DDL statements
        DECLARE threshold INT64 DEFAULT 10;
        CREATE TABLE `raw.orders` (
            order_id INT64 NOT NULL PRIMARY KEY NOT ENFORCED,
            customer STRUCT<id INT64 NOT NULL, address STRUCT<city STRING>>,
            items ARRAY<STRUCT<sku STRING, qty INT64>> NOT NULL,
            tags ARRAY<STRING>
        );
        CREATE TABLE raw.line_items (
            order_id INT64 NOT NULL,
            line_no INT64 NOT NULL,
            amount NUMERIC,
            PRIMARY KEY (order_id, line_no) NOT ENFORCED
        );
        SELECT * FROM raw.orders;
    "#;

    let parsed = parse_ddl_schema(ddl).unwrap();
    assert_eq!(parsed.schema.tables.len(), 2);
    assert_eq!(
        parsed.unique_keys["raw.orders"],
        vec![vec!["order_id".to_string()]]
    );
    assert_eq!(
        parsed.unique_keys["raw.line_items"],
        vec![vec!["order_id".to_string(), "line_no".to_string()]]
    );
    assert_eq!(
        parsed.not_null["raw.orders"],
        vec!["order_id".to_string(), "items".to_string()]
    );
    assert_eq!(
        parsed.not_null["raw.line_items"],
        vec!["order_id".to_string(), "line_no".to_string()]
    );

    let orders = parsed.schema.fields("orders").unwrap();
    assert_eq!(orders[0].mode.as_deref(), Some("REQUIRED"));
    assert!(orders[1].is_record());
    let city = parsed
        .schema
        .field_path("raw.orders", &["customer", "address", "city"])
        .unwrap()
        .unwrap();
    assert_eq!(city.field_type.as_deref(), Some("STRING"));

    // ARRAY<STRUCT<...>> preserves REPEATED mode and child fields
    assert_eq!(orders[2].mode.as_deref(), Some("REPEATED"));
    assert_eq!(orders[2].fields.len(), 2);
    assert_eq!(orders[2].fields[0].name, "sku");
    assert_eq!(orders[3].mode.as_deref(), Some("REPEATED"));
    assert!(orders[3].fields.is_empty());

    // SchemaFile::parse_ddl and SchemaFile::parse auto-detection
    let via_parse_ddl = SchemaFile::parse_ddl(ddl).unwrap();
    assert_eq!(via_parse_ddl, parsed.schema);
    let via_parse = SchemaFile::parse(ddl, "schema.sql").unwrap();
    assert_eq!(via_parse, parsed.schema);

    // SchemaFile::load from disk with .sql extension
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("schema.sql");
    std::fs::write(&path, ddl).unwrap();
    let loaded = SchemaFile::load(&path).unwrap();
    assert_eq!(loaded, parsed.schema);

    // Error when zero CREATE TABLE (...) definitions with columns exist
    assert!(parse_ddl_schema("SELECT 1 AS a; CREATE TABLE t AS SELECT 1 AS a;").is_err());
}

#[test]
fn pipeline_from_queries_and_from_sql_and_add_ddl() {
    let mut schema = SourceSchema::new();
    schema.insert(
        "raw.users".to_string(),
        IndexMap::from([
            ("id".to_string(), "INT64".to_string()),
            ("email".to_string(), "STRING".to_string()),
        ]),
    );
    let p = Pipeline::from_queries(
        [
            ("stg.users", "SELECT id, email FROM raw.users"),
            ("mart.users", "SELECT * FROM stg.users"),
        ],
        Some(schema),
    );
    assert_eq!(
        p.output_columns("mart.users"),
        vec!["id".to_string(), "email".to_string()]
    );
    assert_eq!(
        p.upstream()["stg.users"],
        BTreeSet::from(["raw.users".to_string()])
    );

    // Mix of pure DDL, CTAS with constraints, CREATE VIEW, CREATE MATERIALIZED VIEW, and bare SELECT
    let script = r#"
        CREATE TABLE raw.orders (
            order_id INT64 NOT NULL PRIMARY KEY NOT ENFORCED,
            customer_id INT64 NOT NULL,
            amount NUMERIC
        );
        CREATE OR REPLACE TABLE stg.orders (
            order_id INT64 PRIMARY KEY NOT ENFORCED,
            customer_id INT64 NOT NULL,
            amount NUMERIC
        ) AS SELECT order_id, customer_id, amount FROM raw.orders;
        CREATE VIEW mart.order_totals AS
            SELECT customer_id, SUM(amount) AS total_amount FROM stg.orders GROUP BY customer_id;
        CREATE MATERIALIZED VIEW mart.order_counts AS
            SELECT customer_id, COUNT(*) AS cnt FROM stg.orders GROUP BY customer_id;
        SELECT * FROM mart.order_totals;
        SELECT customer_id, cnt FROM mart.order_counts;
    "#;
    let extra_schema = SchemaFile::parse_ddl(
        "CREATE TABLE raw.customers (customer_id INT64 PRIMARY KEY NOT ENFORCED, name STRING);",
    )
    .unwrap();
    let mut p_sql = Pipeline::from_sql_with_schema(script, Some(&extra_schema));

    assert!(p_sql.sources.contains_key("raw.orders"));
    assert!(p_sql.sources.contains_key("raw.customers"));
    assert_eq!(
        p_sql.source_unique_keys["raw.orders"],
        vec![vec!["order_id".to_string()]]
    );
    assert_eq!(p_sql.models["stg.orders"].kind, ModelKind::Table);
    assert_eq!(
        p_sql.models["stg.orders"].unique_keys,
        vec![vec!["order_id".to_string()]]
    );
    assert_eq!(
        p_sql.models["stg.orders"].non_null,
        vec!["customer_id".to_string()]
    );
    assert_eq!(p_sql.models["mart.order_totals"].kind, ModelKind::View);
    assert_eq!(
        p_sql.models["mart.order_counts"].kind,
        ModelKind::MaterializedView
    );
    assert_eq!(p_sql.models["query_1"].kind, ModelKind::Sql);
    assert_eq!(p_sql.models["query_2"].kind, ModelKind::Sql);
    assert_eq!(
        p_sql.output_columns("query_1"),
        vec!["customer_id".to_string(), "total_amount".to_string()]
    );

    // Single bare query gets named "query"
    let single = Pipeline::from_sql("SELECT 1 AS one");
    assert!(single.models.contains_key("query"));

    // Overlay additional DDL onto an existing Pipeline
    p_sql
        .add_ddl(
            "CREATE TABLE raw.regions (region_id INT64 PRIMARY KEY NOT ENFORCED, label STRING);",
        )
        .unwrap();
    assert!(p_sql.sources.contains_key("raw.regions"));
    assert_eq!(
        p_sql.source_unique_keys["raw.regions"],
        vec![vec!["region_id".to_string()]]
    );
    assert!(p_sql.source_schema["raw.regions"].contains_key("label"));
}

#[test]
fn plain_sql_ddl_file_loads_as_source_in_loader() {
    let files = BTreeMap::from([
        (
            "schema.sql".to_string(),
            "CREATE TABLE raw.events (event_id INT64 PRIMARY KEY NOT ENFORCED, kind STRING);"
                .to_string(),
        ),
        (
            "summary.sql".to_string(),
            "SELECT * FROM raw.events".to_string(),
        ),
    ]);
    let p = load_from_files(&files, None).unwrap();
    assert!(p.sources.contains_key("raw.events"));
    assert!(!p.models.contains_key("schema"));
    assert_eq!(
        p.output_columns("summary"),
        vec!["event_id".to_string(), "kind".to_string()]
    );
    assert!(
        !p.all_diagnostics()
            .iter()
            .any(|d| d.code == "no_query" || d.code == "parse_error"),
        "{:?}",
        p.all_diagnostics()
    );
}

#[test]
fn manual_lineage_end_to_end() {
    let mut source_schema = SourceSchema::new();
    source_schema.insert(
        "raw.orders".to_string(),
        IndexMap::from([
            ("id".to_string(), "INT64".to_string()),
            ("amount".to_string(), "NUMERIC".to_string()),
        ]),
    );

    let mut column_lineage = BTreeMap::new();
    column_lineage.insert(
        "stg.orders".to_string(),
        vec![
            ColumnLineage::new(
                ColumnRef::new("stg.orders", "order_id"),
                BTreeSet::from([ColumnRef::new("raw.orders", "id")]),
                LineageStatus::Traced,
                Transform::Rename,
                None,
                Some(Vec::new()),
            ),
            ColumnLineage::new(
                ColumnRef::new("stg.orders", "gross_amount"),
                BTreeSet::from([ColumnRef::new("raw.orders", "amount")]),
                LineageStatus::Traced,
                Transform::Computed,
                None,
                Some(Vec::new()),
            ),
        ],
    );
    column_lineage.insert(
        "mart.revenue".to_string(),
        vec![ColumnLineage::new(
            ColumnRef::new("mart.revenue", "total_gross"),
            BTreeSet::from([ColumnRef::new("stg.orders", "gross_amount")]),
            LineageStatus::Traced,
            Transform::Aggregated,
            None,
            Some(Vec::new()),
        )],
    );

    let mut p = Pipeline::from_lineage(
        [
            ("stg.orders", vec!["raw.orders".to_string()]),
            ("mart.revenue", vec!["stg.orders".to_string()]),
        ],
        column_lineage,
        Some(source_schema),
    );

    // No spurious parse_error/no_query diagnostics
    assert!(
        !p.all_diagnostics()
            .iter()
            .any(|d| d.code == "parse_error" || d.code == "no_query"),
        "{:?}",
        p.all_diagnostics()
    );

    assert_eq!(
        p.upstream()["mart.revenue"],
        BTreeSet::from(["stg.orders".to_string()])
    );
    assert_eq!(
        p.downstream()["raw.orders"],
        BTreeSet::from(["stg.orders".to_string()])
    );
    assert_eq!(
        p.output_columns("stg.orders"),
        vec!["order_id".to_string(), "gross_amount".to_string()]
    );
    assert!(p
        .column_lineage()
        .contains_key(&ColumnRef::new("mart.revenue", "total_gross")));
    assert!(p
        .explain_lineage()
        .contains_key(&ColumnRef::new("stg.orders", "order_id")));

    let trace = p.trace_column(&ColumnRef::new("mart.revenue", "total_gross"));
    assert!(trace.complete());
    assert_eq!(
        trace.sources,
        BTreeSet::from([ColumnRef::new("raw.orders", "amount")])
    );
    assert_eq!(
        p.upstream_columns(&ColumnRef::new("mart.revenue", "total_gross")),
        BTreeSet::from([
            ColumnRef::new("stg.orders", "gross_amount"),
            ColumnRef::new("raw.orders", "amount"),
        ])
    );
    assert_eq!(
        p.downstream_columns(&ColumnRef::new("raw.orders", "amount")),
        BTreeSet::from([
            ColumnRef::new("stg.orders", "gross_amount"),
            ColumnRef::new("mart.revenue", "total_gross"),
        ])
    );

    let impact = assess_change(
        &p,
        ChangeKind::DropColumn,
        "raw.orders",
        Some("amount"),
        &[],
    )
    .unwrap();
    assert!(impact.complete, "{impact:?}");
    assert_eq!(impact.affected.len(), 2);
    assert_eq!(impact.affected[0].severity, Severity::Breaks);

    let sc_drop = assess_schema_change(
        &p,
        "raw.orders",
        &SchemaChange::DropColumn {
            column: "amount".to_string(),
        },
    )
    .unwrap();
    assert!(sc_drop.complete, "{sc_drop:?}");
    assert_eq!(sc_drop.breaks.len(), 1);
    assert_eq!(sc_drop.breaks[0].model, "stg.orders");

    let sc_retype = assess_schema_change(
        &p,
        "raw.orders",
        &SchemaChange::RetypeColumn {
            column: "id".to_string(),
            to: "STRING".to_string(),
        },
    )
    .unwrap();
    assert!(sc_retype.complete, "{sc_retype:?}");
    assert_eq!(sc_retype.output_changes.len(), 1);
    assert_eq!(sc_retype.output_changes[0].retyped, vec!["order_id"]);

    let graph = build_query_graph(&p, &[], &GraphOptions::default());
    assert!(graph
        .edges
        .iter()
        .any(|e| { e.upstream == "raw.orders" && e.downstream == "stg.orders" && e.declared }));

    // with_manual_lineage / add_manual_lineage builders
    p.add_manual_lineage(
        "mart.extra",
        vec![ColumnLineage::new(
            ColumnRef::new("mart.extra", "order_id"),
            BTreeSet::from([ColumnRef::new("stg.orders", "order_id")]),
            LineageStatus::Traced,
            Transform::Passthrough,
            None,
            Some(Vec::new()),
        )],
    );
    assert_eq!(p.output_columns("mart.extra"), vec!["order_id".to_string()]);
}

struct SimpleCatalog(BTreeMap<String, Vec<String>>);

impl Catalog for SimpleCatalog {
    fn resolve(&self, table: &kumosql_sql::ast::TableName) -> Option<String> {
        let key = table.dotted().to_lowercase();
        self.0
            .keys()
            .find(|k| k.eq_ignore_ascii_case(&key))
            .cloned()
    }

    fn columns(&self, key: &str) -> Option<Vec<String>> {
        self.0.get(&key.to_lowercase()).cloned()
    }
}

const SQLX: &str = r#"
config { type: "incremental", database: "shop", schema: "mart", name: "daily" }
js { const threshold = 2; }
pre_operations { SELECT 1 FROM ignored_pre }
SELECT o.id, o.amount + ${threshold} AS adjusted
FROM ${ref("shop", "raw", "orders")} AS o
WHERE o.amount > ${threshold}
${when(incremental(), `AND o.id > (SELECT MAX(id) FROM ${self()})`)}
post_operations { SELECT 1 FROM ignored_post }
"#;

#[test]
fn direct_sqlx_traces_resolve_refs_and_incremental_self_before_binding() {
    let schema = SchemaFile::parse_ddl(
        "CREATE TABLE shop.raw.orders (id INT64, amount INT64);
         CREATE TABLE shop.mart.daily (id INT64);",
    )
    .unwrap();
    let catalog = SimpleCatalog(
        schema
            .to_source_schema()
            .into_iter()
            .map(|(name, cols)| (name, cols.into_keys().collect()))
            .collect(),
    );
    let trace = trace_query_sql(SQLX, &catalog, None).unwrap();
    let project = Pipeline::from_queries(
        Vec::<(String, String)>::new(),
        Some(schema.to_source_schema()),
    );
    let draft = project.trace_sql(SQLX).unwrap();
    let id = ColumnRef::new("shop.raw.orders", "id");
    for traced in [&trace, &draft.traced] {
        assert_eq!(traced.names(), ["id", "adjusted"]);
        assert_eq!(traced.columns[0].sources, BTreeSet::from([id.clone()]));
        assert_eq!(
            traced.columns[1].sources,
            BTreeSet::from([ColumnRef::new("shop.raw.orders", "amount")])
        );
        assert_eq!(traced.tables.len(), 2);
        assert!(traced
            .tables
            .iter()
            .all(|t| t.resolved && t.name.dotted() == t.key));
        assert!(traced
            .consumed
            .contains(&ColumnRef::new("shop.mart.daily", "id")));
        assert!(traced.unresolved.is_empty());
        assert!(format!("{:?}", traced.nodes).contains("${threshold}"));
        assert!(!format!("{traced:?}").contains("__sqlx_"));
    }
    let mut found = false;
    draft.query.walk_exprs(|expr| {
        found |= draft
            .probe(expr)
            .is_some_and(|probe| probe.sources.contains(&id));
    });
    assert!(found);
    assert!(!format!("{draft:?}").contains("__sqlx_"));
    assert_eq!(malloy_model::sql_columns(SQLX).unwrap(), ["id", "adjusted"]);

    let lint = column_docs::lint_query(&project, SQLX);
    assert!(!lint
        .not_checked
        .iter()
        .any(|(_, reason)| reason.contains("draft could not be read")));
    let actions = action_records_sql(SQLX, Some(&schema));
    let daily = actions.actions.iter().find(|a| a.name == "daily").unwrap();
    assert_eq!(daily.kind, "incremental");
    assert_eq!(daily.refs.len(), 1);
    assert_eq!(daily.refs[0].name, "orders");
    let transforms = transform_summary_sql(SQLX, None, Some(&schema));
    assert_eq!(transforms.tables[0].table, "shop.mart.daily");
    assert!(!format!("{transforms:?}").contains("__sqlx_"));
}

#[test]
fn in_memory_sqlx_models_keep_both_runs_and_the_callers_model_identity() {
    let schema =
        SchemaFile::parse_ddl("CREATE TABLE shop.raw.orders (id INT64, amount INT64)").unwrap();
    let named = SQLX.replace(r#""shop", "raw", "orders""#, r#""orders""#);
    for (pipeline, key) in [
        (Pipeline::from_sql(SQLX), "shop.mart.daily"),
        (
            Pipeline::from_sql_with_schema(SQLX, Some(&schema)),
            "shop.mart.daily",
        ),
        (
            Pipeline::from_queries(
                [("warehouse.sales.summary", named.as_str())],
                Some(schema.to_source_schema()),
            ),
            "warehouse.sales.summary",
        ),
    ] {
        let model = &pipeline.models[key];
        assert!(model.raw_text.contains("js {"));
        assert!(!model.sql.contains("MAX(id)"));
        assert!(model
            .incremental_query
            .as_ref()
            .unwrap()
            .contains(&format!("FROM `{key}`")));
        assert_eq!(pipeline.output_columns(key), ["id", "adjusted"]);
        assert_eq!(
            pipeline.column_lineage()[&ColumnRef::new(key, "id")],
            BTreeSet::from([ColumnRef::new("shop.raw.orders", "id")])
        );
        assert!(!pipeline
            .report(&ReportOptions::default())
            .to_string()
            .contains("__sqlx_"));
    }
}

#[test]
fn sqlx_unknowns_stay_symbolic_and_plain_sql_keeps_script_boundaries() {
    let project = Pipeline::from_queries(
        [
            ("shop.raw.orders", "SELECT 1 AS id"),
            ("shop.stage.orders", "SELECT 2 AS id"),
        ],
        None,
    );
    let draft = project
        .trace_sql(
            r#"
        config { type: "view" }
        js { const enabled = true; }
        SELECT a.id, ${metric} AS metric
        FROM ${ref("orders")} a JOIN ${self()} b USING (id)
        ${when(enabled, "WHERE a.id > 0")}
    "#,
        )
        .unwrap();
    assert_eq!(draft.traced.tables.len(), 2);
    assert!(draft.traced.tables.iter().all(|t| !t.resolved));
    assert_eq!(draft.traced.tables[0].key, r#"${ref("orders")}"#);
    assert_eq!(draft.traced.tables[1].key, "${self()}");
    assert_eq!(
        draft.traced.columns[1].unknown.as_deref(),
        Some("unresolved_template")
    );
    assert!(!format!("{draft:?}").contains("__sqlx_"));

    let plain = Pipeline::from_sql(
        "CREATE VIEW first_view AS SELECT '${self()}' AS literal;
         -- ${ref('ignored')}
         CREATE VIEW second_view AS SELECT literal FROM first_view;",
    );
    assert_eq!(plain.output_columns("second_view"), ["literal"]);
    assert!(plain.models["first_view"].sql.contains("'${self()}'"));
}

#[test]
fn single_query_sql_convenience_entrypoints() {
    let schema = SchemaFile::parse_ddl(
        "CREATE TABLE raw.orders (order_id INT64 PRIMARY KEY NOT ENFORCED, amount NUMERIC NOT NULL);",
    )
    .unwrap();

    // transform_summary_sql with single bare query + custom name
    let report = transform_summary_sql(
        "SELECT order_id, CAST(amount AS FLOAT64) AS amt FROM raw.orders",
        Some("clean_orders"),
        Some(&schema),
    );
    assert!(report.unknown.is_empty(), "{:?}", report.unknown);
    assert_eq!(report.tables.len(), 1);
    assert_eq!(report.tables[0].table, "clean_orders");
    assert!(report.tables[0].reshape_only);
    assert_eq!(report.tables[0].columns[0].class, ColumnClass::Passthrough);
    assert_eq!(report.tables[0].columns[1].class, ColumnClass::Cast);

    // action_records_sql
    let actions = action_records_sql(
        r#"
        CREATE TABLE raw.orders (order_id INT64 PRIMARY KEY NOT ENFORCED, amount NUMERIC NOT NULL);
        CREATE TABLE stg.orders (order_id INT64 PRIMARY KEY NOT ENFORCED, amount NUMERIC NOT NULL)
            AS SELECT order_id, amount FROM raw.orders;
        "#,
        None,
    );
    assert!(actions.unknown.is_empty(), "{:?}", actions.unknown);
    assert_eq!(actions.actions.len(), 2);
    let stg = actions
        .actions
        .iter()
        .find(|a| a.name == "orders" && a.schema == "stg")
        .unwrap();
    assert_eq!(stg.kind, "table");
    assert_eq!(
        stg.assertions.unique_key,
        vec![vec!["order_id".to_string()]]
    );
    assert_eq!(stg.assertions.non_null, vec!["amount".to_string()]);

    // trace_query_sql with temp table script
    let catalog = SimpleCatalog(BTreeMap::from([(
        "raw.orders".to_string(),
        vec!["order_id".to_string(), "amount".to_string()],
    )]));
    let traced = trace_query_sql(
        "CREATE TEMP TABLE tmp AS SELECT order_id, amount FROM raw.orders; SELECT order_id, amount * 2 AS doubled FROM tmp;",
        &catalog,
        None,
    )
    .unwrap();
    assert_eq!(traced.names(), vec!["order_id", "doubled"]);
    assert_eq!(
        traced.columns[1].sources,
        BTreeSet::from([ColumnRef::new("raw.orders", "amount")])
    );
}

fn run_git(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Option<String> {
    use std::io::Write;
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let Some(bytes) = input {
        child.stdin.take()?.write_all(bytes).ok()?;
    } else {
        drop(child.stdin.take());
    }
    let out = child.wait_with_output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[test]
fn git_repo_accepts_plain_sql_repositories() {
    let dir = TempDir::new().unwrap();
    if run_git(dir.path(), &["init", "-q"], None).is_none() {
        eprintln!("git is not available; skipped");
        return;
    }
    let ddl_sha = run_git(
        dir.path(),
        &["hash-object", "-w", "--stdin"],
        Some(b"CREATE TABLE raw_orders (id INT64, amount NUMERIC);"),
    )
    .unwrap();
    let sql_sha = run_git(
        dir.path(),
        &["hash-object", "-w", "--stdin"],
        Some(b"SELECT id, amount FROM raw_orders"),
    )
    .unwrap();
    let tree = run_git(
        dir.path(),
        &["mktree"],
        Some(
            format!("100644 blob {ddl_sha}\tschema.sql\n100644 blob {sql_sha}\treport.sql\n")
                .as_bytes(),
        ),
    )
    .unwrap();

    let fetched = read_repository(dir.path(), &tree).unwrap();
    assert_eq!(fetched.files.len(), 2);
    let pipeline = pipeline_from_fetched(&fetched, &LoadOptions::default());
    assert!(pipeline.sources.contains_key("raw_orders"));
    assert_eq!(
        pipeline.output_columns("report"),
        vec!["id".to_string(), "amount".to_string()]
    );
}

#[test]
fn in_memory_boundary_and_job_sql_loaders() {
    let boundary_yaml = r#"
producers:
  - table: raw.region
    by: { kind: scheduled_query, id: "job-1" }
    sql: external/region.sql
  - table: raw.segment
    by: { kind: notebook, id: "nb-1" }
    inline_sql: SELECT 1 AS seg_id
consumers:
  - name: dashboard
    kind: bi
    sql: "SELECT id FROM mart.orders"
"#;
    let files = BTreeMap::from([(
        "external/region.sql".to_string(),
        "SELECT 1 AS region_id".to_string(),
    )]);
    let spec = parse_boundary_in_memory(boundary_yaml, &files).unwrap();
    assert_eq!(spec.producers.len(), 2);
    assert_eq!(spec.producers[0].sqls[0].path, "external/region.sql");
    assert_eq!(spec.producers[1].sqls[0].path, "<inline>");
    assert_eq!(spec.consumers.len(), 1);
    assert_eq!(spec.consumers[0].sql.as_ref().unwrap().path, "<inline>");

    let manifest_yaml = r#"
defaults:
  project: p
  dataset: d
jobs:
  - job_id: daily_load
    script: "CREATE TABLE p.d.out AS SELECT 1 AS id;"
"#;
    let manifest = parse_manifest_str(manifest_yaml, "jobs.yaml").unwrap();
    assert_eq!(manifest.scripts.len(), 1);
    assert_eq!(manifest.scripts[0].job_id, "daily_load");
    assert!(manifest.paths.is_empty());

    let history_jsonl = concat!(
        r#"{"job_id":"j1","query":"CREATE TABLE p.d.t AS SELECT 1 AS x","destination_table":"p.d.t"}"#,
        "\n",
        r#"{"job_id":"j2","query":"CREATE TABLE p.d.t AS SELECT 2 AS x","destination_table":"p.d.t"}"#,
        "\n",
    );
    let history = parse_job_history_str(history_jsonl, "history.jsonl").unwrap();
    assert_eq!(history.scripts.len(), 1);
    assert_eq!(history.summary["runs_folded"], 1);
    assert!(history.paths.is_empty());

    let history_csv = "job_id,query,destination_table\nj1,\"SELECT 1 AS x\",p.d.t\n";
    let csv_history = parse_job_history_str(history_csv, "history.csv").unwrap();
    assert_eq!(csv_history.scripts.len(), 1);

    // Flow-style YAML manifest must succeed
    let flow_manifest =
        r#"{jobs: [{job_id: flow_job, script: "CREATE TABLE p.d.out AS SELECT 1 AS id;"}]}"#;
    let flow = parse_manifest_str(flow_manifest, "jobs.yaml").unwrap();
    assert_eq!(flow.scripts.len(), 1);

    // Invalid inline SQL in boundary must not leak SQL text in error message
    let bad_boundary = r#"
consumers:
  - name: bad
    sql: "SELECT secret_column_xyz FROM (;;;"
"#;
    let err = parse_boundary_in_memory(bad_boundary, &BTreeMap::new()).unwrap_err();
    assert!(
        !err.to_string().contains("secret_column_xyz"),
        "error leaked SQL: {err}"
    );

    // Consumer with both sql and inline_sql is rejected
    let both_boundary = r#"
consumers:
  - name: dup
    sql: "SELECT 1 AS x"
    inline_sql: "SELECT 2 AS x"
"#;
    assert!(parse_boundary_in_memory(both_boundary, &BTreeMap::new()).is_err());
}

#[test]
fn review_edge_cases_temp_tables_manual_filters_and_ddl_override() {
    // 1. CREATE TEMP TABLE + SELECT is kept as one query model for transform_summary_sql
    let script = "CREATE TEMP TABLE tmp AS SELECT id, amount FROM raw.orders;\nSELECT id, amount * 2 AS doubled FROM tmp;";
    let schema = SchemaFile::parse_ddl(
        "CREATE TABLE raw.orders (id INT64 PRIMARY KEY NOT ENFORCED, amount NUMERIC);",
    )
    .unwrap();
    let report = transform_summary_sql(script, Some("doubled_orders"), Some(&schema));
    assert!(report.unknown.is_empty(), "{:?}", report.unknown);
    assert_eq!(report.tables.len(), 1);
    assert_eq!(report.tables[0].table, "doubled_orders");

    // 2. Duplicate CREATE TABLE in DDL replaces constraints cleanly; TEMP TABLE is ignored
    let ddl = r#"
        CREATE TEMP TABLE scratch (x INT64 PRIMARY KEY NOT ENFORCED);
        CREATE TABLE ds.t (id INT64 PRIMARY KEY NOT ENFORCED, a STRING NOT NULL);
        CREATE TABLE ds.t (id INT64, b STRING);
    "#;
    let parsed = parse_ddl_schema(ddl).unwrap();
    assert!(!parsed.schema.tables.contains_key("scratch"));
    assert!(!parsed.unique_keys.contains_key("ds.t"));
    assert!(!parsed.not_null.contains_key("ds.t"));
    assert_eq!(parsed.schema.fields("ds.t").unwrap()[1].name, "b");

    // 3. Manual lineage soundness: mixed filters Some/None, filter-only drop, unknown star, empty vec
    let mut source_schema = SourceSchema::new();
    source_schema.insert(
        "raw.orders".to_string(),
        IndexMap::from([
            ("id".to_string(), "INT64".to_string()),
            ("flag".to_string(), "BOOL".to_string()),
            ("amount".to_string(), "NUMERIC".to_string()),
        ]),
    );
    let mut p = Pipeline::from_lineage(
        [
            ("mart.filtered", vec!["raw.orders".to_string()]),
            ("mart.downstream", vec!["mart.filtered".to_string()]),
            ("mart.empty_manual", vec!["raw.orders".to_string()]),
            ("mart.star_manual", vec!["raw.orders".to_string()]),
        ],
        BTreeMap::from([
            (
                "mart.filtered".to_string(),
                vec![
                    ColumnLineage::new(
                        ColumnRef::new("mart.filtered", "id"),
                        BTreeSet::from([ColumnRef::new("raw.orders", "id")]),
                        LineageStatus::Traced,
                        Transform::Passthrough,
                        None,
                        Some(vec![ColumnFilter {
                            kind: FilterKind::Where,
                            condition: "flag = TRUE".to_string(),
                            scope: "main".to_string(),
                            columns: vec![ColumnRef::new("raw.orders", "flag")],
                            effect: FilterEffect::LimitsRows,
                            columns_complete: true,
                            incremental_only: false,
                            touches: FilterTouch::OtherColumn,
                        }]),
                    ),
                    // filters: None -> full condition set is NOT known!
                    ColumnLineage::new(
                        ColumnRef::new("mart.filtered", "amount"),
                        BTreeSet::from([ColumnRef::new("raw.orders", "amount")]),
                        LineageStatus::Traced,
                        Transform::Passthrough,
                        None,
                        None,
                    ),
                ],
            ),
            (
                "mart.downstream".to_string(),
                vec![ColumnLineage::new(
                    ColumnRef::new("mart.downstream", "id"),
                    BTreeSet::from([ColumnRef::new("mart.filtered", "id")]),
                    LineageStatus::Traced,
                    Transform::Passthrough,
                    None,
                    Some(Vec::new()),
                )],
            ),
            ("mart.empty_manual".to_string(), Vec::new()),
            (
                "mart.star_manual".to_string(),
                vec![ColumnLineage::new(
                    ColumnRef::new("mart.star_manual", "*"),
                    BTreeSet::from([ColumnRef::new("raw.orders", "*")]),
                    LineageStatus::Unknown,
                    Transform::Unknown,
                    Some("unexpanded_star".to_string()),
                    None,
                )],
            ),
        ]),
        Some(source_schema),
    );

    // Dropping filter-only column `flag` must break `mart.filtered`
    let sc = assess_schema_change(
        &p,
        "raw.orders",
        &SchemaChange::DropColumn {
            column: "flag".to_string(),
        },
    )
    .unwrap();
    assert!(
        sc.breaks.iter().any(|b| b.model == "mart.filtered"),
        "{sc:?}"
    );
    // Empty manual and star manual must be marked unknown (complete == false)
    assert!(!sc.complete, "{sc:?}");
    assert!(
        sc.unknown.iter().any(|u| u.model == "mart.empty_manual"),
        "{sc:?}"
    );
    assert!(
        sc.unknown.iter().any(|u| u.model == "mart.star_manual"),
        "{sc:?}"
    );

    // Mixed filters: None means `mart.filtered` does not claim complete condition knowledge, so
    // `ChangeExpression` on `raw.orders.amount` conservatively propagates row-change impact to
    // `mart.downstream` even though `mart.downstream` only reads `mart.filtered.id`.
    let expr_impact = assess_change(
        &p,
        ChangeKind::ChangeExpression,
        "raw.orders",
        Some("amount"),
        &[],
    )
    .unwrap();
    assert!(
        expr_impact
            .affected
            .iter()
            .any(|a| a.model == "mart.downstream"),
        "expected conservative row-change propagation to mart.downstream: {expr_impact:?}"
    );

    // add_manual_lineage registers new tables into models & TargetResolver
    p.add_manual_lineage(
        "mart.added_later",
        vec![ColumnLineage::new(
            ColumnRef::new("mart.added_later", "id"),
            BTreeSet::from([ColumnRef::new("raw.orders", "id")]),
            LineageStatus::Traced,
            Transform::Passthrough,
            None,
            Some(Vec::new()),
        )],
    );
    assert_eq!(
        p.resolve("mart.added_later").as_deref(),
        Some("mart.added_later")
    );
    let drop_added =
        assess_change(&p, ChangeKind::DropTable, "mart.added_later", None, &[]).unwrap();
    assert!(drop_added.target_known);
}
