use kumosql_analysis::malloy_serving::*;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SchemaField, SchemaFile, SourceSchema, Target};

const MODEL: &str = r#"
source: regions is bigquery.table('proj.raw.regions') extend {
  primary_key: id
}
source: orders is bigquery.table('proj.raw.orders') extend {
  join_one: regions with region_id
  dimension: status_group is pick 'open' when status = 'new' else 'closed'
  dimension: region_name is regions.name
  measure: revenue is amount.sum()
  measure: order_count is count()
  measure: avg_amount is revenue / order_count
  measure: customers is count(customer_id)
  measure: biggest is amount.max()
  measure: paid_revenue is revenue { where: status = 'paid' }
  view: by_status is { group_by: status_group; aggregate: revenue }
}
"#;

fn field(name: &str, ty: &str) -> SchemaField {
    SchemaField {
        name: name.into(),
        field_type: Some(ty.into()),
        mode: None,
        fields: Vec::new(),
        default: None,
    }
}

fn schema() -> SchemaFile {
    SchemaFile::from_tables([
        (
            "proj.raw.orders".to_string(),
            vec![
                field("id", "INT64"),
                field("customer_id", "INT64"),
                field("amount", "FLOAT64"),
                field("status", "STRING"),
                field("region_id", "INT64"),
            ],
        ),
        (
            "proj.raw.regions".to_string(),
            vec![field("id", "INT64"), field("name", "STRING")],
        ),
        (
            "proj.core.summary".to_string(),
            vec![
                field("region_name", "STRING"),
                field("revenue", "INT64"),
                field("order_count", "INT64"),
                field("extra", "STRING"),
            ],
        ),
    ])
}

fn pipeline(models: &[(&str, &str)]) -> Pipeline {
    let schema: SourceSchema = [
        (
            "proj.raw.orders",
            vec![
                ("id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "FLOAT64"),
                ("status", "STRING"),
                ("region_id", "INT64"),
            ],
        ),
        (
            "proj.raw.regions",
            vec![("id", "INT64"), ("name", "STRING")],
        ),
    ]
    .into_iter()
    .map(|(t, cols)| {
        (
            t.to_string(),
            cols.into_iter()
                .map(|(c, ty)| (c.to_string(), ty.to_string()))
                .collect(),
        )
    })
    .collect();
    let built: Vec<Model> = models
        .iter()
        .map(|(n, sql)| Model::new(Target::new("proj", "core", *n), ModelKind::Table, *sql))
        .collect();
    Pipeline::new(
        built,
        vec![
            Target::new("proj", "raw", "orders"),
            Target::new("proj", "raw", "regions"),
        ],
        schema,
    )
}

fn check(
    runs: &str,
    target: &str,
    pipeline: Option<&Pipeline>,
    schema: Option<&SchemaFile>,
    options: ServingOptions,
) -> ServingReport {
    let mut input = ServingInput::new("model.malloy", format!("{MODEL}\n{runs}"), target);
    input.pipeline = pipeline;
    input.schema = schema;
    input.options = options;
    check_serving(&input)
}

fn column<'r>(run: &'r RunReport, name: &str) -> &'r OutputColumn {
    run.output_columns
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no column {name}"))
}

fn proving() -> ServingOptions {
    ServingOptions {
        equivalence: true,
        ..ServingOptions::default()
    }
}

#[test]
fn compiles_dimensions_measures_and_a_join_path() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: region_name, status_group\n aggregate: revenue, avg_amount, paid_revenue\n where: amount > 10 }",
        "proj.core.summary",
        None,
        Some(&s),
        ServingOptions::default(),
    );
    let run = &r.runs[0];
    assert_eq!(run.status, RunStatus::Compiled, "{:?}", run.reason);
    assert_eq!(run.source.as_deref(), Some("orders"));
    let sql = run.compiled_sql.as_deref().unwrap();
    assert!(
        sql.contains("LEFT JOIN `proj.raw.regions` AS regions ON base.region_id = regions.id"),
        "{sql}"
    );
    assert!(sql.contains("regions.name AS region_name"), "{sql}");
    assert!(
        sql.contains("CASE WHEN base.status = 'new' THEN 'open' ELSE 'closed' END AS status_group"),
        "{sql}"
    );
    assert!(
        sql.contains("COALESCE(SUM(base.amount), 0) / COUNT(*) AS avg_amount"),
        "{sql}"
    );
    assert!(
        sql.contains(
            "COALESCE(SUM(CASE WHEN base.status = 'paid' THEN base.amount END), 0) AS paid_revenue"
        ),
        "{sql}"
    );
    assert!(sql.contains("WHERE base.amount > 10"), "{sql}");
    assert!(sql.contains("GROUP BY regions.name, CASE WHEN"), "{sql}");
    kumosql_sql::parse_query(sql).expect("compiled SQL parses");
    assert_eq!(run.group_by, vec!["region_name", "status_group"]);
    assert!(r
        .assumptions
        .iter()
        .any(|a| a.contains("join_one `regions`")));
    assert!(r.assumptions.iter().any(|a| a.contains("division")));
    // a single run stacks to itself, and the stacked SQL parses
    kumosql_sql::parse_query(r.stacked_sql.as_deref().unwrap()).expect("stacked SQL parses");
}

#[test]
fn two_runs_stack_by_name_with_null_filled_columns() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: region_name; aggregate: revenue, order_count }\nrun: orders -> by_status",
        "proj.core.summary",
        None,
        Some(&s),
        ServingOptions::default(),
    );
    assert!(r.runs.iter().all(|run| run.status == RunStatus::Compiled));
    assert_eq!(r.runs[1].group_by, vec!["status_group"]);
    let stacked = r.stacked_sql.as_deref().unwrap();
    assert_eq!(stacked.matches("UNION ALL BY NAME").count(), 1);
    assert!(
        stacked.contains("CAST(NULL AS STRING) AS status_group"),
        "{stacked}"
    );
    assert!(
        stacked.contains("CAST(NULL AS INT64) AS order_count"),
        "{stacked}"
    );
    kumosql_sql::parse_query(stacked).expect("stacked SQL parses");
    let filled = r
        .layout
        .iter()
        .find(|l| l.kind == "null_filled_columns")
        .unwrap();
    assert_eq!(
        filled.columns,
        vec!["region_name", "order_count", "status_group"]
    );
}

#[test]
fn missing_columns_both_ways_and_type_mismatch() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: region_name; aggregate: revenue, order_count }\nrun: orders -> by_status",
        "proj.core.summary",
        None,
        Some(&s),
        ServingOptions::default(),
    );
    assert_eq!(
        r.columns.target_columns.as_deref().unwrap(),
        ["region_name", "revenue", "order_count", "extra"]
    );
    assert_eq!(
        r.columns.missing_in_target.as_deref().unwrap(),
        ["status_group"]
    );
    assert_eq!(r.columns.missing_in_runs.as_deref().unwrap(), ["extra"]);
    // revenue sums a FLOAT64 column; the target says INT64. order_count agrees (INT64).
    assert_eq!(
        r.columns.type_mismatches,
        vec![TypeMismatch {
            column: "revenue".into(),
            run_type: "FLOAT64".into(),
            target_type: "INT64".into(),
            runs: vec![0, 1],
        }]
    );
    // without a schema no types are known, so no mismatch is claimed
    let bare = check(
        "run: orders -> { group_by: region_name; aggregate: revenue }",
        "summary",
        None,
        None,
        ServingOptions::default(),
    );
    assert!(bare.columns.type_mismatches.is_empty());
    assert!(bare.columns.missing_in_target.is_none());
    assert!(bare.columns.missing_in_runs.is_none());
    assert!(bare.runs[0]
        .output_columns
        .iter()
        .all(|c| c.column_type.is_none()));
}

#[test]
fn grain_and_additivity() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: region_name; aggregate: revenue, order_count, customers, avg_amount, biggest, avg_id is id.avg() }\nrun: orders -> { group_by: region_name, status; aggregate: order_count }",
        "proj.core.summary",
        None,
        Some(&s),
        ServingOptions::default(),
    );
    let run = &r.runs[0];
    assert_eq!(column(run, "region_name").additivity, None);
    assert_eq!(column(run, "region_name").kind, ColumnKind::Dimension);
    assert_eq!(
        column(run, "revenue").additivity,
        Some(Additivity::Additive)
    );
    assert_eq!(
        column(run, "order_count").additivity,
        Some(Additivity::Additive)
    );
    assert_eq!(
        column(run, "customers").additivity,
        Some(Additivity::NonAdditive)
    );
    assert_eq!(
        column(run, "avg_amount").additivity,
        Some(Additivity::NonAdditive)
    );
    assert_eq!(
        column(run, "biggest").additivity,
        Some(Additivity::Reaggregable)
    );
    assert_eq!(
        column(run, "avg_id").additivity,
        Some(Additivity::NonAdditive)
    );
    // types from the schema and the aggregate rules
    assert_eq!(
        column(run, "customers").column_type.as_deref(),
        Some("INT64")
    );
    assert_eq!(
        column(run, "avg_id").column_type.as_deref(),
        Some("FLOAT64")
    );
    assert_eq!(
        column(run, "biggest").column_type.as_deref(),
        Some("FLOAT64")
    );
    assert_eq!(
        column(run, "avg_amount").column_type.as_deref(),
        Some("FLOAT64")
    );
    assert_eq!(r.grain.runs[0].keys, vec!["region_name"]);
    assert_eq!(r.grain.runs[1].keys, vec!["region_name", "status"]);
    assert_eq!(r.grain.union_keys, vec!["region_name", "status"]);
    assert_eq!(r.grain.target_status, "unknown");
    let summary = r
        .columns
        .per_column
        .iter()
        .find(|c| c.name == "order_count")
        .unwrap();
    assert_eq!(summary.runs, vec![0, 1]);
    assert_eq!(summary.additivity, Some(Additivity::Additive));
}

#[test]
fn unsupported_constructs_make_only_their_run_unknown() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: status_group; nest: by_region is { group_by: region_name } }\n\
         run: orders -> by_status\n\
         run: orders -> { group_by: day is id.day; aggregate: order_count }\n\
         run: orders -> { group_by: status; aggregate: order_count; limit: 5 }\n\
         run: orders -> { group_by: status ? 'a' | 'b'; aggregate: order_count }\n\
         run: orders -> by_status -> { aggregate: n is count() }\n\
         run: orders -> { group_by: status; aggregate: regions.id.sum() }",
        "proj.core.summary",
        None,
        Some(&s),
        ServingOptions::default(),
    );
    let reason = |i: usize| r.runs[i].reason.clone().unwrap_or_default();
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(
        reason(0).contains("`nest:` is not compiled"),
        "{}",
        reason(0)
    );
    assert!(!r.runs[0].outputs_complete);
    assert_eq!(r.runs[0].output_columns[0].name, "status_group");
    assert_eq!(r.runs[1].status, RunStatus::Compiled);
    assert!(reason(2).contains("time truncation"), "{}", reason(2));
    assert!(
        reason(3).contains("limit without order_by"),
        "{}",
        reason(3)
    );
    // `?` compiles now; this entry is unnamed
    assert!(reason(4).contains("an unnamed expression"), "{}", reason(4));
    assert!(reason(5).contains("multi-stage pipeline"), "{}", reason(5));
    assert!(
        reason(6).contains("an unnamed expression") || reason(6).contains("across a join"),
        "{}",
        reason(6)
    );
    assert!(r.stacked_sql.is_none());
    assert!(r.unknown.iter().any(|u| u.what == "stacked_sql"));
    // still produced: columns, grain and the rest
    assert!(!r.columns.per_column.is_empty());
    assert_eq!(r.grain.runs.len(), 7);
}

#[test]
fn sums_across_a_join_are_keyed_and_join_many_needs_a_key() {
    let r = check(
        "run: orders -> { group_by: status; aggregate: region_ids is regions.id.sum() }\n\
         run: orders -> { group_by: status; aggregate: regions_seen is count(regions.id), top is regions.id.max() }",
        "summary",
        None,
        None,
        ServingOptions::default(),
    );
    // a join_one row repeats under many orders: Malloy sums each region once, keyed on its key
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(
        sql.contains(
            "SUM(DISTINCT CAST(FARM_FINGERPRINT(CAST(regions.id AS STRING)) AS BIGNUMERIC)"
        ),
        "{sql}"
    );
    // distinct counts and min/max are the same at any grain
    assert_eq!(
        r.runs[1].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[1].reason
    );
    // the source has no primary_key: its rows repeated by the join_many cannot be counted once
    let many = "source: o2 is bigquery.table('proj.raw.orders') extend {\n  join_many: lines is bigquery.table('proj.raw.lines') on id = lines.order_id\n}\nrun: o2 -> { group_by: lines.sku; aggregate: n is count() }";
    let r = check(many, "summary", None, None, ServingOptions::default());
    let reason = r.runs[0].reason.as_deref().unwrap();
    assert!(
        reason.contains("join_many") && reason.contains("primary_key"),
        "{reason}"
    );
}

#[test]
fn layout_only_difference_is_reported_apart() {
    // Target: one row per (region_name, status) ; runs: one at region_name, one at status.
    let p = pipeline(&[(
        "wide",
        "SELECT r.name AS region_name, o.status, COUNT(*) AS order_count FROM `proj.raw.orders` o LEFT JOIN `proj.raw.regions` r ON o.region_id = r.id GROUP BY r.name, o.status",
    )]);
    let r = check(
        "run: orders -> { group_by: region_name; aggregate: order_count }\nrun: orders -> { group_by: status; aggregate: order_count }",
        "wide",
        Some(&p),
        None,
        ServingOptions::default(),
    );
    assert_eq!(r.target_model.as_deref(), Some("proj.core.wide"));
    assert_eq!(r.grain.target_status, "derived");
    let kinds: Vec<&str> = r.layout.iter().map(|l| l.kind.as_str()).collect();
    assert!(kinds.contains(&"stacked_vs_merged_rows"), "{kinds:?}");
    assert!(kinds.contains(&"null_filled_columns"), "{kinds:?}");
    // the columns themselves agree: no semantic column difference
    assert_eq!(r.columns.missing_in_target.as_deref(), Some(&[][..]));
    assert_eq!(r.columns.missing_in_runs.as_deref(), Some(&[][..]));
    assert!(r.columns.type_mismatches.is_empty());
    // the stacked columns come in another order than the target's: layout only
    assert!(kinds.contains(&"column_order"), "{kinds:?}");
}

#[test]
fn rows_per_run_compares_the_merged_form() {
    let p = pipeline(&[(
        "merged",
        "SELECT status, COUNT(*) AS n, COUNT(DISTINCT customer_id) AS customers FROM `proj.raw.orders` GROUP BY status",
    )]);
    let options = ServingOptions {
        equivalence: true,
        synthetic: true,
        ..ServingOptions::default()
    };
    let r = check(
        "run: orders -> { group_by: status; aggregate: n is count() }\nrun: orders -> { group_by: status; aggregate: customers }",
        "merged",
        Some(&p),
        None,
        options,
    );
    assert!(r.layout.iter().any(|l| l.kind == "rows_per_run"));
    let eq = r.equivalence.as_ref().unwrap();
    // the stacked rows hold each status twice: never proved equal to one row per status
    assert_ne!(eq.status, EquivalenceLevel::Proved);
    let merged = eq.merged.as_ref().expect("a merged comparison");
    assert!(
        merged.left_sql.contains("MAX(n) AS n"),
        "{}",
        merged.left_sql
    );
    assert_ne!(merged.status, EquivalenceLevel::Refuted, "{merged:?}");
    let stacked = eq.stacked.as_ref().unwrap();
    assert_eq!(stacked.status, EquivalenceLevel::Refuted, "{stacked:?}");
}

#[test]
fn equivalence_proved_and_refuted() {
    let p = pipeline(&[
        (
            "same",
            "SELECT status, COUNT(*) AS n, COALESCE(SUM(customer_id), 0) AS total FROM `proj.raw.orders` GROUP BY status",
        ),
        (
            // NULL where every customer_id of a status is NULL; Malloy's sum gives 0 there
            "plain_sum",
            "SELECT status, COUNT(*) AS n, SUM(customer_id) AS total FROM `proj.raw.orders` GROUP BY status",
        ),
        (
            "other",
            "SELECT status, COUNT(*) AS n, MAX(customer_id) AS total FROM `proj.raw.orders` GROUP BY status",
        ),
    ]);
    let runs =
        "run: orders -> { group_by: status aggregate: n is count(), total is customer_id.sum() }";
    let same = check(runs, "same", Some(&p), None, proving());
    let eq = same.equivalence.as_ref().unwrap();
    assert_eq!(eq.status, EquivalenceLevel::Proved, "{eq:?}");
    let prover = eq.stacked.as_ref().unwrap().prover.as_ref().unwrap();
    assert_eq!(prover.status, EquivalenceLevel::Proved);
    assert_eq!(
        same.grain.target.as_deref(),
        Some(&["status".to_string()][..])
    );
    assert!(same.layout.is_empty(), "{:?}", same.layout);

    let other = check(runs, "other", Some(&p), None, proving());
    let eq = other.equivalence.as_ref().unwrap();
    assert_eq!(eq.status, EquivalenceLevel::Refuted, "{eq:?}");

    let plain = check(runs, "plain_sum", Some(&p), None, proving());
    let eq = plain.equivalence.as_ref().unwrap();
    assert_ne!(eq.status, EquivalenceLevel::Proved, "{eq:?}");

    // not requested: not run
    let quiet = check(runs, "same", Some(&p), None, ServingOptions::default());
    assert!(quiet.equivalence.is_none());
}

#[test]
fn equivalence_without_target_sql_is_unknown() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: region_name; aggregate: revenue }",
        "proj.core.summary",
        None,
        Some(&s),
        proving(),
    );
    let eq = r.equivalence.unwrap();
    assert_eq!(eq.status, EquivalenceLevel::Unknown);
    assert!(eq.reason.contains("no SQL"));
}

#[test]
fn named_queries_imports_and_extends() {
    let model = "source: regions is bigquery.table('proj.raw.regions') extend { primary_key: id }\n\
                 source: base_orders is bigquery.table('proj.raw.orders') extend {\n  join_one: regions with region_id\n  measure: order_count is count()\n}";
    let runs = "import 'model.malloy'\n\
                source: orders is base_orders extend { dimension: region_name is regions.name }\n\
                query: by_region is orders -> { group_by: region_name; aggregate: order_count }\n\
                run: by_region";
    let loader = |_: &str, spec: &str| {
        (spec == "model.malloy").then(|| ("model.malloy".to_string(), model.to_string()))
    };
    let mut input = ServingInput::new("runs.malloy", runs, "summary");
    input.load_import = Some(&loader);
    let r = check_serving(&input);
    assert_eq!(r.runs.len(), 1);
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(
        sql.contains("LEFT JOIN `proj.raw.regions` AS regions"),
        "{sql}"
    );

    // without the loader the import is unknown and the run cannot be compiled
    let r = check_serving(&ServingInput::new("runs.malloy", runs, "summary"));
    assert!(r
        .unknown
        .iter()
        .any(|u| u.reason.contains("imported file was not read")));
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
}

#[test]
fn schema_rejects_unknown_columns_and_report_round_trips() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: nope; aggregate: order_count }",
        "proj.core.summary",
        None,
        Some(&s),
        ServingOptions::default(),
    );
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(r.runs[0]
        .reason
        .as_deref()
        .unwrap()
        .contains("neither a field"));
    let json = r.to_json();
    assert_eq!(json["runs"][0]["status"], "unknown");
    assert!(json["runs"][0]["output_columns"][1]["type"].is_string());
    let back: ServingReport = serde_json::from_value(json).unwrap();
    assert_eq!(back, r);
}

#[test]
fn reads_from_a_file_with_imports() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("model.malloy"), MODEL).unwrap();
    std::fs::write(
        dir.path().join("runs.malloy"),
        "import 'model.malloy'\nrun: orders -> by_status\n",
    )
    .unwrap();
    let r = check_serving_path(
        &dir.path().join("runs.malloy"),
        "summary",
        None,
        None,
        ServingOptions::default(),
    )
    .unwrap();
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    assert!(
        check_serving_path(dir.path(), "summary", None, None, ServingOptions::default()).is_err()
    );
}

#[test]
fn count_forms_having_and_order_with_limit() {
    let r = check(
        "run: orders -> { group_by: status; aggregate: ids is id.count(), rows is orders.count(), revenue\n having: revenue > 100\n order_by: revenue desc\n limit: 3 }\n\
         run: orders -> { group_by: status; aggregate: n is regions.count() }",
        "summary",
        None,
        None,
        ServingOptions::default(),
    );
    let run = &r.runs[0];
    assert_eq!(run.status, RunStatus::Compiled, "{:?}", run.reason);
    let sql = run.compiled_sql.as_deref().unwrap();
    assert!(sql.contains("COUNT(DISTINCT base.id) AS ids"), "{sql}");
    assert!(sql.contains("COUNT(*) AS `rows`"), "{sql}");
    assert!(
        sql.contains("HAVING COALESCE(SUM(base.amount), 0) > 100"),
        "{sql}"
    );
    assert!(sql.ends_with("ORDER BY revenue DESC\nLIMIT 3"), "{sql}");
    assert_eq!(column(run, "ids").additivity, Some(Additivity::NonAdditive));
    assert_eq!(column(run, "rows").additivity, Some(Additivity::Additive));
    // `regions.count()` counts the joined regions once each
    let sql = r.runs[1].compiled_sql.as_deref().unwrap();
    assert!(sql.contains("COUNT(DISTINCT regions.id) AS n"), "{sql}");
}

fn check_alone(text: &str) -> ServingReport {
    check_serving(&ServingInput::new("alone.malloy", text.to_string(), "t"))
}

#[test]
fn deeply_nested_expressions_are_unknown_not_a_crash() {
    for e in [
        format!("{}1{}", "(".repeat(20_000), ")".repeat(20_000)),
        format!("{}TRUE", "not ".repeat(20_000)),
        format!("{}1", "- ".repeat(20_000)),
    ] {
        let r = check_alone(&format!(
            "source: o is bigquery.table('p.d.o') extend {{\n}}\n\
             run: o -> {{ group_by: k is {e}; aggregate: n is count() }}"
        ));
        assert_eq!(r.runs[0].status, RunStatus::Unknown);
        assert!(r.runs[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("nests too deeply"));
    }
}

#[test]
fn parent_imports_resolve_inside_models_root_and_cannot_escape() {
    let outer = tempfile::tempdir().unwrap();
    std::fs::write(
        outer.path().join("outside.malloy"),
        "source: secret is bigquery.table('proj.ds.secret') extend { primary_key: id }\n",
    )
    .unwrap();
    let root = outer.path().join("root");
    let models = root.join("models");
    let cubes = root.join("semantic").join("generated").join("cubes");
    std::fs::create_dir_all(&models).unwrap();
    std::fs::create_dir_all(&cubes).unwrap();
    std::fs::write(models.join("orders.malloy"), MODEL).unwrap();
    let run_file = cubes.join("summary.malloy");
    std::fs::write(
        &run_file,
        "import '../../../models/orders.malloy'\nrun: orders -> by_status\n",
    )
    .unwrap();

    // Without models_root, imports stay bounded to summary.malloy's folder.
    let bounded =
        check_serving_path(&run_file, "summary", None, None, ServingOptions::default()).unwrap();
    assert_eq!(bounded.runs[0].status, RunStatus::Unknown);
    assert!(!bounded.unknown.is_empty());

    // With models_root, the parent import inside root resolves cleanly.
    let ok = check_serving_path_with_root(
        &run_file,
        "summary",
        None,
        None,
        ServingOptions::default(),
        None,
        Some(&root),
    )
    .unwrap();
    assert_eq!(
        ok.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        ok.runs[0].reason
    );

    // An import attempting to escape above models_root is refused.
    let escape_file = cubes.join("escape.malloy");
    std::fs::write(
        &escape_file,
        "import '../../../../outside.malloy'\nrun: secret -> { group_by: id; aggregate: n is count() }\n",
    )
    .unwrap();
    let escaped = check_serving_path_with_root(
        &escape_file,
        "secret",
        None,
        None,
        ServingOptions::default(),
        None,
        Some(&root),
    )
    .unwrap();
    assert_eq!(escaped.runs[0].status, RunStatus::Unknown);
    assert!(escaped
        .unknown
        .iter()
        .any(|u| u.reason.contains("not read")));

    // A run_file outside models_root is rejected.
    let outside_run = outer.path().join("outside_run.malloy");
    std::fs::write(&outside_run, "run: orders -> by_status\n").unwrap();
    assert!(check_serving_path_with_root(
        &outside_run,
        "summary",
        None,
        None,
        ServingOptions::default(),
        None,
        Some(&root),
    )
    .is_err());
}

#[test]
fn inline_extend_compiles_with_dimensions_joins_filters_and_equivalence() {
    let text = r#"
source: orders is bigquery.table('proj.ds.orders') extend {
  primary_key: order_id
}
source: items is bigquery.table('proj.ds.items') extend {
  primary_key: id
}
run: orders extend {
  join_one: items with item_id
  dimension: item_name is items.name
  dimension: status_upper is upper(status)
  measure: total_amount is amount.sum()
  where: status != 'cancelled'
} -> {
  group_by: item_name, status_upper
  aggregate: total_amount
}
"#;
    let target_sql = r#"
SELECT
  items.name AS item_name,
  UPPER(orders.status) AS status_upper,
  COALESCE(SUM(orders.amount), 0) AS total_amount
FROM `proj.ds.orders` AS orders
LEFT JOIN `proj.ds.items` AS items ON orders.item_id = items.id
WHERE COALESCE(orders.status != 'cancelled', TRUE)
GROUP BY item_name, status_upper
"#;
    let mut input =
        ServingInput::new("inline_extend.malloy", text, "target_sql").with_target_sql(target_sql);
    input.options = ServingOptions {
        equivalence: true,
        synthetic: true,
        ..ServingOptions::default()
    };
    let report = check_serving(&input);
    assert_eq!(
        report.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        report.runs[0].reason
    );
    let sql = report.runs[0].compiled_sql.as_deref().unwrap();
    assert!(sql.contains("LEFT JOIN `proj.ds.items` AS items"), "{sql}");
    assert!(sql.contains("UPPER(base.status) AS status_upper"), "{sql}");
    assert!(
        sql.contains("WHERE COALESCE(base.status != 'cancelled', TRUE)"),
        "{sql}"
    );
    let eq = report.equivalence.as_ref().expect("equivalence requested");
    assert_ne!(
        eq.status,
        EquivalenceLevel::Refuted,
        "unexpected refutation: {:?}",
        eq
    );

    // Inline view defined inside extend { ... } works too.
    let view_report = check_alone(
        r#"
source: orders is bigquery.table('proj.ds.orders') extend { primary_key: order_id }
run: orders extend {
  dimension: grp is status
  view: summary is { group_by: grp; aggregate: n is count() }
} -> summary
"#,
    );
    assert_eq!(
        view_report.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        view_report.runs[0].reason
    );
}

#[test]
fn inline_extend_keeps_unsupported_constructs_honestly_unknown() {
    for (malloy, expected) in [
        (
            "run: orders extend { join_many: lines is bigquery.table('proj.raw.lines') on id = lines.order_id } -> { group_by: lines.sku; aggregate: n is count() }",
            "join_many",
        ),
        (
            "run: orders extend { accept: status } -> { group_by: status; aggregate: n is count() }",
            "accept:",
        ),
        (
            "run: orders extend { except: notes } -> { group_by: status; aggregate: n is count() }",
            "except:",
        ),
        (
            "run: orders extend { dimension: grp is status } -> { group_by: grp; nest: sub is { group_by: status } }",
            "nest:",
        ),
        (
            "run: orders extend { dimension: grp is status } -> { group_by: grp; aggregate: n is count() } -> { group_by: grp }",
            "multi-stage",
        ),
    ] {
        let r = check(malloy, "summary", None, None, ServingOptions::default());
        assert_eq!(r.runs[0].status, RunStatus::Unknown, "{malloy}");
        assert!(
            r.runs[0]
                .reason
                .as_deref()
                .unwrap_or("")
                .contains(expected),
            "{malloy}: {:?}",
            r.runs[0].reason
        );
    }
}

#[test]
fn a_cycle_between_definitions_is_unknown() {
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n  dimension: a is b + 1\n  dimension: b is a + 1\n}\n\
         run: o -> { group_by: a; aggregate: n is count() }",
    );
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(r.runs[0]
        .reason
        .as_deref()
        .unwrap()
        .contains("refers to itself"));
    // a definition reading its own name still reads the column
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n  dimension: a is a + 1\n}\n\
         run: o -> { group_by: a; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
}

#[test]
fn modulo_compiles_to_bigquery_mod() {
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n}\n\
         run: o -> { group_by: k is a % 2; aggregate: n is count() }",
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(sql.contains("MOD(base.a, 2)"), "{sql}");
    assert!(!sql.contains('%'), "{sql}");
}

#[test]
fn coalesce_of_a_max_is_not_reaggregable() {
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n}\n\
         run: o -> { group_by: s; aggregate: m is coalesce(x.max(), 0), t is coalesce(x.sum(), 0) }",
    );
    assert_eq!(
        column(&r.runs[0], "m").additivity,
        Some(Additivity::Unknown)
    );
    assert_eq!(
        column(&r.runs[0], "t").additivity,
        Some(Additivity::Additive)
    );
}

#[test]
fn renamed_fields_compile_directly_through_joins_and_reject_removed_names() {
    // Direct query reading renamed column: SQL uses underlying column `name`, aliased as `label`.
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n  rename: label is name\n}\n\
         run: o -> { group_by: label; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(sql.contains("base.name AS label"), "{sql}");

    // Reading the removed original name is rejected.
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n  rename: label is name\n}\n\
         run: o -> { group_by: name; aggregate: n is count() }",
    );
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(
        r.runs[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("renamed away"),
        "{:?}",
        r.runs[0].reason
    );

    // Joined source with rename (and an extending child): both renamed and untouched columns work.
    let r = check_alone(
        "source: r is bigquery.table('p.d.r') extend {\n  primary_key: id\n  rename: label is name\n}\n\
         source: r2 is r extend {\n}\n\
         source: o is bigquery.table('p.d.o') extend {\n  join_one: r2 with rid\n}\n\
         run: o -> { group_by: r2.label, r2.category; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(sql.contains("r2.name AS label"), "{sql}");
    assert!(sql.contains("r2.category AS category"), "{sql}");

    // Old name freed by rename can be redefined by a dimension referencing the new name.
    let r = check_alone(
        "source: p is bigquery.table('p.d.p') extend {\n\
           rename: product_title is product_name\n\
           dimension: product_name is upper(product_title)\n\
         }\n\
         run: p -> { group_by: product_name, product_title; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(
        sql.contains("UPPER(base.product_name) AS product_name"),
        "{sql}"
    );
    assert!(sql.contains("base.product_name AS product_title"), "{sql}");

    // Rename declared after dimension in the same block works the same (Malloy applies rename first).
    let r = check_alone(
        "source: p is bigquery.table('p.d.p') extend {\n\
           dimension: product_name is upper(product_title)\n\
           rename: product_title is product_name\n\
         }\n\
         run: p -> { group_by: product_name; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(
        sql.contains("UPPER(base.product_name) AS product_name"),
        "{sql}"
    );

    // Inline extend with rename compiles and rejects the old name.
    let r = check(
        "run: orders extend { rename: s is status } -> { group_by: s; aggregate: n is count() }",
        "summary",
        None,
        None,
        ServingOptions::default(),
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    assert!(r.runs[0]
        .compiled_sql
        .as_deref()
        .unwrap()
        .contains("base.status AS s"));

    let r = check(
        "run: orders extend { rename: s is status } -> { group_by: status; aggregate: n is count() }",
        "summary",
        None,
        None,
        ServingOptions::default(),
    );
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(r.runs[0]
        .reason
        .as_deref()
        .unwrap()
        .contains("renamed away"));

    // Chained rename across extends: c -> b -> physical a; a and b are gone.
    let r = check_alone(
        "source: base is bigquery.table('p.d.o') extend {\n  rename: b is a\n}\n\
         source: child is base extend {\n  rename: c is b\n}\n\
         run: child -> { group_by: c; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    assert!(r.runs[0]
        .compiled_sql
        .as_deref()
        .unwrap()
        .contains("base.a AS c"));

    // Renaming an inherited dimension moves it to the new name and frees the old name.
    let r = check_alone(
        "source: base is bigquery.table('p.d.o') extend {\n  dimension: amt is amount * 2\n}\n\
         source: child is base extend {\n  rename: doubled is amt\n}\n\
         run: child -> { group_by: doubled; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(sql.contains("base.amount * 2 AS doubled"), "{sql}");

    // Renaming an inherited join works.
    let r = check_alone(
        "source: d is bigquery.table('p.d.d') extend {\n  primary_key: id\n}\n\
         source: base is bigquery.table('p.d.o') extend {\n  join_one: old_d is d with d_id\n}\n\
         source: child is base extend {\n  rename: new_d is old_d\n}\n\
         run: child -> { group_by: new_d.label; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    assert!(r.runs[0]
        .compiled_sql
        .as_deref()
        .unwrap()
        .contains("new_d.label AS label"));

    // Swap renames apply simultaneously.
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n  rename:\n    a is b\n    b is a\n}\n\
         run: o -> { group_by: a, b; aggregate: n is count() }",
    );
    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let sql = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(sql.contains("base.b AS a"), "{sql}");
    assert!(sql.contains("base.a AS b"), "{sql}");

    // `rename:` combined with `except:` or `include` stays unknown.
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n  rename: label is name\n  except: secret\n}\n\
         run: o -> { group_by: label; aggregate: n is count() }",
    );
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(r.runs[0].reason.as_deref().unwrap().contains("except:"));

    let r = check_alone(
        "source: base is bigquery.table('p.d.o') extend {\n  dimension: x is 1\n}\n\
         source: o is base include { private: x } extend {\n  rename: label is name\n}\n\
         run: o -> { group_by: label; aggregate: n is count() }",
    );
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(r.runs[0].reason.as_deref().unwrap().contains("include"));

    // With a schema snapshot, renaming onto an existing un-renamed column is rejected.
    let schema = SchemaFile::from_tables([(
        "p.d.o".to_string(),
        vec![
            field("id", "INT64"),
            field("name", "STRING"),
            field("status", "STRING"),
        ],
    )]);
    let mut input = ServingInput::new(
        "o.malloy",
        "source: o is bigquery.table('p.d.o') extend {\n  rename: status is name\n}\n\
         run: o -> { group_by: status; aggregate: n is count() }"
            .to_string(),
        "t",
    );
    input.schema = Some(&schema);
    let r = check_serving(&input);
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(
        r.runs[0].reason.as_deref().unwrap().contains("collides"),
        "{:?}",
        r.runs[0].reason
    );

    // Duplicate rename targets are rejected.
    let r = check_alone(
        "source: o is bigquery.table('p.d.o') extend {\n  rename:\n    x is a\n    x is b\n}\n\
         run: o -> { group_by: x; aggregate: n is count() }",
    );
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(r.runs[0]
        .reason
        .as_deref()
        .unwrap()
        .contains("more than once"));
}

#[test]
fn a_path_through_a_repeated_record_is_unknown() {
    let rec = |name: &str, mode: Option<&str>, fields: Vec<SchemaField>| SchemaField {
        name: name.into(),
        field_type: Some("RECORD".into()),
        mode: mode.map(str::to_string),
        fields,
        default: None,
    };
    let schema = SchemaFile::from_tables([(
        "p.d.o".to_string(),
        vec![
            field("id", "INT64"),
            rec(
                "a",
                None,
                vec![rec("b", Some("REPEATED"), vec![field("c", "STRING")])],
            ),
            rec("d", None, vec![field("e", "STRING")]),
        ],
    )]);
    let mut input = ServingInput::new(
        "o.malloy",
        "source: o is bigquery.table('p.d.o') extend {\n}\n\
         run: o -> { group_by: a.b.c; aggregate: n is count() }\n\
         run: o -> { group_by: d.e; aggregate: n is count() }"
            .to_string(),
        "t",
    );
    input.schema = Some(&schema);
    let r = check_serving(&input);
    assert_eq!(r.runs[0].status, RunStatus::Unknown);
    assert!(r.runs[0]
        .reason
        .as_deref()
        .unwrap()
        .contains("repeated field"));
    assert_eq!(
        r.runs[1].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[1].reason
    );
}

#[test]
fn alternation_pattern_match_and_time_literals_compile() {
    let text = r#"
source: events is bigquery.table('proj.ds.events') extend {
  primary_key: event_id
}
run: events -> {
  group_by: status
  aggregate: n is count()
  where:
    status = 'open' | 'pending' | 'review'
    and event_date >= @2024-01-01
}
run: events -> {
  group_by: status
  aggregate: n is count()
  where:
    status != 'cancelled' | 'spam'
    and (region = 'US' | region = 'CA')
}
run: events -> {
  group_by: status
  aggregate: n is count()
  where:
    event_name ~ 'order_%' | 'refund_%'
    and code !~ r'^test_\d+$'
}
run: events -> {
  group_by: status
  aggregate: n is count()
  where:
    code ~ r'^live_\d+$'
    and event_name !~ 'tmp_%' | 'dev_%'
}
run: events -> {
  group_by: status
  aggregate: n is count()
  where:
    status = ('open' | 'closed')
    and created_at >= @2024-01-01 00:00:00Z
}
run: events -> {
  group_by: status
  aggregate: n is count()
  where: event_name ~ f'order%'
}
run: events -> {
  group_by: status
  aggregate: n is count()
  where: status = 'open' | null
}
"#;
    let r = check_alone(text);
    for (i, run) in r.runs.iter().enumerate().take(5) {
        assert_eq!(run.status, RunStatus::Compiled, "run {i}: {:?}", run.reason);
    }
    let s0 = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(
        s0.contains("base.status IN ('open', 'pending', 'review')"),
        "{s0}"
    );
    assert!(s0.contains("base.event_date >= DATE '2024-01-01'"), "{s0}");

    let s1 = r.runs[1].compiled_sql.as_deref().unwrap();
    assert!(
        s1.contains("COALESCE(base.status NOT IN ('cancelled', 'spam'), TRUE)"),
        "{s1}"
    );
    assert!(
        s1.contains("(base.region = 'US') OR (base.region = 'CA')"),
        "{s1}"
    );

    let s2 = r.runs[2].compiled_sql.as_deref().unwrap();
    assert!(
        s2.contains("((base.event_name LIKE 'order_%') OR (base.event_name LIKE 'refund_%'))"),
        "{s2}"
    );
    assert!(
        s2.contains("COALESCE(NOT REGEXP_CONTAINS(base.code, r'^test_\\d+$'), TRUE)"),
        "{s2}"
    );

    let s3 = r.runs[3].compiled_sql.as_deref().unwrap();
    assert!(
        s3.contains("REGEXP_CONTAINS(base.code, r'^live_\\d+$')"),
        "{s3}"
    );
    assert!(
        s3.contains("COALESCE(NOT ((base.event_name LIKE 'tmp_%') OR (base.event_name LIKE 'dev_%')), TRUE)"),
        "{s3}"
    );

    let s4 = r.runs[4].compiled_sql.as_deref().unwrap();
    assert!(s4.contains("base.status IN ('open', 'closed')"), "{s4}");
    assert!(
        s4.contains("base.created_at >= TIMESTAMP '2024-01-01 00:00:00Z'"),
        "{s4}"
    );

    assert_eq!(r.runs[5].status, RunStatus::Unknown);
    assert!(
        r.runs[5]
            .reason
            .as_deref()
            .unwrap()
            .contains("filter literal"),
        "{:?}",
        r.runs[5].reason
    );
    assert_eq!(r.runs[6].status, RunStatus::Unknown);
    assert!(
        r.runs[6].reason.as_deref().unwrap().contains("is null"),
        "{:?}",
        r.runs[6].reason
    );
}

#[test]
fn timezone_directive_compiles_soundly_and_refuses_ambiguous_casts() {
    let schema = SchemaFile::from_tables([(
        "proj.ds.events".to_string(),
        vec![
            field("event_id", "INT64"),
            field("status", "STRING"),
            field("created_at", "TIMESTAMP"),
            field("event_date", "DATE"),
        ],
    )]);
    let text = r#"
source: events is bigquery.table('proj.ds.events') extend {
  primary_key: event_id
  timezone: 'America/New_York'
}
run: events -> {
  group_by: d is created_at::date
  aggregate: n is count()
  where: created_at >= @2024-01-01 00:00:00
}
run: events -> {
  timezone: 'UTC'
  group_by: d is created_at::date
  aggregate: n is count()
  where: created_at >= @2024-01-01 00:00:00
}
run: events extend {
  timezone: 'Europe/London'
} -> {
  group_by: ts is event_date::timestamp
  aggregate: n is count()
}
run: events -> {
  timezone: 'America/Chicago'
  group_by: status
  aggregate: n is count()
}
run: events -> {
  timezone: ''
  group_by: status
  aggregate: n is count()
}
"#;
    let mut input = ServingInput::new("tz.malloy", text, "t");
    input.schema = Some(&schema);
    let r = check_serving(&input);

    assert_eq!(
        r.runs[0].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[0].reason
    );
    let s0 = r.runs[0].compiled_sql.as_deref().unwrap();
    assert!(
        s0.contains("DATE(base.created_at, 'America/New_York') AS d"),
        "{s0}"
    );
    assert!(
        s0.contains("TIMESTAMP('2024-01-01 00:00:00', 'America/New_York')"),
        "{s0}"
    );
    assert!(
        r.assumptions.iter().any(|a| a.contains("America/New_York")),
        "{:?}",
        r.assumptions
    );

    assert_eq!(
        r.runs[1].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[1].reason
    );
    let s1 = r.runs[1].compiled_sql.as_deref().unwrap();
    assert!(s1.contains("CAST(base.created_at AS DATE) AS d"), "{s1}");
    assert!(s1.contains("TIMESTAMP '2024-01-01 00:00:00'"), "{s1}");

    assert_eq!(
        r.runs[2].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[2].reason
    );
    let s2 = r.runs[2].compiled_sql.as_deref().unwrap();
    assert!(
        s2.contains("TIMESTAMP(base.event_date, 'Europe/London') AS ts"),
        "{s2}"
    );

    assert_eq!(
        r.runs[3].status,
        RunStatus::Compiled,
        "{:?}",
        r.runs[3].reason
    );
    assert_eq!(r.runs[4].status, RunStatus::Unknown);
    assert!(
        r.runs[4].reason.as_deref().unwrap().contains("timezone:"),
        "{:?}",
        r.runs[4].reason
    );

    // Without a schema, a cast to `date` under a non-UTC timezone is refused rather than guessed.
    let no_schema = check_alone(
        r#"
source: events is bigquery.table('proj.ds.events') extend { primary_key: event_id }
run: events -> {
  timezone: 'America/New_York'
  group_by: d is created_at::date
  aggregate: n is count()
}
"#,
    );
    assert_eq!(no_schema.runs[0].status, RunStatus::Unknown);
    assert!(
        no_schema.runs[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("known column type"),
        "{:?}",
        no_schema.runs[0].reason
    );
}

#[test]
fn a_null_test_in_a_pick_keeps_the_whole_dimension() {
    let r = check_alone(
        "source: g is bigquery.table('p.d.games') extend {\n\
         \x20 dimension: has_score is pick 1 when score is not null else 0\n}\n\
         run: g -> { group_by: has_score, score; aggregate: n is count() }\n\
         run: g extend { dimension: no_score is pick 1 when score is null else 0 }\n\
         \x20 -> { group_by: no_score; aggregate: n is count() }",
    );
    let sql = |i: usize| {
        r.runs[i]
            .compiled_sql
            .clone()
            .unwrap_or_else(|| panic!("{:?}", r.runs[i].reason))
    };
    assert!(sql(0).contains("base.score IS NOT NULL"), "{}", sql(0));
    assert!(sql(0).contains("ELSE 0"), "{}", sql(0));
    assert!(sql(1).contains("base.score IS NULL"), "{}", sql(1));
}

/// The equivalence part of the report as JSON, for `runs` against the model `sql`.
fn equivalence_json(runs: &str, sql: &str) -> serde_json::Value {
    let p = pipeline(&[("t", sql)]);
    check(runs, "t", Some(&p), None, proving()).to_json()["equivalence"].clone()
}

/// Assert that the report's check SQL is a runnable bag comparison.
fn assert_bag_check(eq: &serde_json::Value) -> String {
    let sql = eq["check_sql"].as_str().expect("check SQL").to_string();
    kumosql_sql::validate_readonly_query(&sql).unwrap_or_else(|e| panic!("{e}\n{sql}"));
    assert!(sql.contains("COUNT(*) AS row_count"), "{sql}");
    assert!(sql.contains("FULL OUTER JOIN"), "{sql}");
    sql
}

const COUNTS: &str = "run: orders -> { group_by: status; aggregate: n is count() }";
const TOTALS: &str =
    "run: orders -> { group_by: status; aggregate: n is count(), total is customer_id.sum() }";

#[test]
fn an_extra_target_column_is_compared_on_the_shared_columns() {
    let eq = equivalence_json(
        COUNTS,
        "SELECT status, COUNT(*) AS n, CURRENT_TIMESTAMP() AS loaded_at FROM `proj.raw.orders` GROUP BY status;",
    );
    assert_eq!(eq["status"], "proved_on_shared_columns", "{eq:#}");
    assert_eq!(
        eq["columns"],
        serde_json::json!({"shared": ["status", "n"], "only_in_runs": [], "only_in_target": ["loaded_at"]})
    );
    assert!(eq["reason"].as_str().unwrap().contains("not full equality"));
    assert!(!assert_bag_check(&eq).contains("SELECT *"));
}

#[test]
fn an_extra_run_column_is_compared_on_the_shared_columns() {
    // reordered as well: the shared columns are compared in the target's order
    let eq = equivalence_json(
        TOTALS,
        "SELECT COUNT(*) AS n, status FROM `proj.raw.orders` GROUP BY status",
    );
    assert_eq!(eq["status"], "proved_on_shared_columns", "{eq:#}");
    assert_eq!(
        eq["columns"],
        serde_json::json!({"shared": ["n", "status"], "only_in_runs": ["total"], "only_in_target": []})
    );
    assert_bag_check(&eq);
}

#[test]
fn a_shared_column_difference_is_refuted_with_its_counterexample() {
    let eq = equivalence_json(
        TOTALS,
        "SELECT status, COUNT(*) AS n, MAX(customer_id) AS total, CURRENT_TIMESTAMP() AS loaded_at FROM `proj.raw.orders` GROUP BY status",
    );
    assert_eq!(eq["status"], "refuted", "{eq:#}");
    let example = &eq["stacked"]["counterexample"];
    assert!(example["tables"].is_object(), "{eq:#}");
    assert_ne!(example["left_rows"], example["right_rows"]);
    assert_eq!(
        eq["columns"]["only_in_target"],
        serde_json::json!(["loaded_at"])
    );
    assert_bag_check(&eq);
}

#[test]
fn dropping_a_column_keeps_row_multiplicity() {
    // DISTINCT inside the target covers `id` too: projected to `status` it still repeats rows,
    // which the runs (one row per status) do not.
    let eq = equivalence_json(
        "run: orders -> { group_by: status }",
        "SELECT DISTINCT status, id FROM `proj.raw.orders`",
    );
    assert_eq!(eq["status"], "refuted", "{eq:#}");
    assert!(eq["stacked"]["counterexample"].is_object());
}

#[test]
fn no_shared_columns_give_a_row_count_check() {
    let eq = equivalence_json(COUNTS, "SELECT id AS other FROM `proj.raw.orders`");
    assert_eq!(eq["status"], "unknown", "{eq:#}");
    assert_eq!(eq["columns"]["shared"], serde_json::json!([]));
    assert_eq!(
        eq["columns"]["only_in_runs"],
        serde_json::json!(["status", "n"])
    );
    assert!(eq["reason"]
        .as_str()
        .unwrap()
        .contains("no column is shared"));
    let sql = eq["check_sql"].as_str().unwrap();
    kumosql_sql::validate_readonly_query(sql).unwrap();
    assert!(sql.contains("AS compiled_row_count"), "{sql}");
}

#[test]
fn a_target_without_sql_is_checked_against_the_table() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: region_name; aggregate: revenue, biggest }",
        "proj.core.summary",
        None,
        Some(&s),
        proving(),
    );
    let eq = r.to_json()["equivalence"].clone();
    assert_eq!(eq["status"], "unknown", "{eq:#}");
    assert_eq!(
        eq["columns"],
        serde_json::json!({"shared": ["region_name", "revenue"], "only_in_runs": ["biggest"], "only_in_target": ["order_count", "extra"]})
    );
    assert!(assert_bag_check(&eq).contains("FROM `proj.core.summary`"));
}

#[test]
fn merged_rows_and_synthetic_data_use_the_shared_columns() {
    let p = pipeline(&[(
        "t",
        "SELECT status, COUNT(*) AS n, COUNT(DISTINCT customer_id) AS customers, MAX(id) AS last_id FROM `proj.raw.orders` GROUP BY status",
    )]);
    let options = ServingOptions {
        equivalence: true,
        synthetic: true,
        ..ServingOptions::default()
    };
    let runs = "run: orders -> { group_by: status; aggregate: n is count() }\nrun: orders -> { group_by: status; aggregate: customers }";
    let eq = check(runs, "t", Some(&p), None, options)
        .equivalence
        .unwrap();
    // the stacked rows repeat each status; merged, they match on the shared columns
    assert_eq!(eq.status, EquivalenceLevel::Refuted, "{eq:?}");
    assert!(eq.stacked.as_ref().unwrap().counterexample.is_some());
    let merged = eq.merged.unwrap();
    assert!(
        !merged.right_sql.contains("last_id"),
        "{}",
        merged.right_sql
    );
    assert_eq!(merged.synthetic.unwrap().status, "equivalent");
    assert_ne!(merged.status, EquivalenceLevel::Refuted);

    // synthetic data alone refutes a shared-column difference, with the database that shows it
    let options = ServingOptions {
        synthetic: true,
        ..ServingOptions::default()
    };
    let p = pipeline(&[(
        "t",
        "SELECT status, MIN(customer_id) AS total, 1 AS extra FROM `proj.raw.orders` GROUP BY status",
    )]);
    let biggest = "run: orders -> { group_by: status; aggregate: total is customer_id.max() }";
    let eq = check(biggest, "t", Some(&p), None, options)
        .equivalence
        .unwrap();
    assert_eq!(eq.status, EquivalenceLevel::Refuted, "{eq:?}");
    assert!(eq.stacked.unwrap().counterexample.is_some());
}

#[test]
fn an_aggregate_only_target_keeps_its_single_row() {
    // dropping `n` would turn this one-row query into one row per order: it must be wrapped
    let eq = equivalence_json(
        "run: orders -> { aggregate: total is amount.sum() }",
        "SELECT CURRENT_DATE() AS total, COUNT(*) AS n FROM `proj.raw.orders`",
    );
    let right = eq["stacked"]["right_sql"].as_str().unwrap();
    assert!(right.ends_with("AS target_rows"), "{right}");
}

#[test]
fn no_target_sql_and_no_shared_column_counts_the_table() {
    let s = schema();
    let r = check(
        "run: orders -> { group_by: status }",
        "proj.core.summary",
        None,
        Some(&s),
        proving(),
    );
    let eq = r.equivalence.unwrap();
    assert_eq!(eq.status, EquivalenceLevel::Unknown);
    let sql = eq.check_sql.unwrap();
    assert!(sql.contains("FROM `proj.core.summary`"), "{sql}");
    assert!(sql.contains("AS target_row_count"), "{sql}");
}

#[test]
fn a_run_that_does_not_compile_leaves_a_check_for_the_others() {
    let bad = "run: orders -> { group_by: status; aggregate: n is no_such_function(amount) }\n";
    let target =
        "SELECT status, COUNT(*) AS n, CURRENT_TIMESTAMP() AS loaded_at FROM `proj.raw.orders` GROUP BY status";
    let eq = equivalence_json(&format!("{COUNTS}\n{bad}"), target);
    assert_eq!(eq["status"], "unknown", "{eq:#}");
    let reason = eq["reason"].as_str().unwrap();
    assert!(reason.contains("1 of 2 runs compiled"), "{reason}");
    let check = eq["check_sql"].as_str().unwrap();
    assert!(check.contains("run_rows_missing_from_target"), "{check}");
    assert!(!check.contains("`loaded_at`"), "{check}");

    let none = equivalence_json(bad, target);
    assert!(none["check_sql"].is_null(), "{none:#}");
    let reason = none["reason"].as_str().unwrap();
    assert!(reason.contains("to settle it"), "{reason}");
}
