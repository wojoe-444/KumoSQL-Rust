//! Whether each table only reshapes its inputs, through in-memory projects.

use std::collections::BTreeMap;

use kumosql_pipeline::*;

const SETTINGS: &str = "defaultProject: p\ndefaultDataset: d\n";

fn project(models: &[(&str, &str)]) -> Pipeline {
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    files.insert("workflow_settings.yaml".into(), SETTINGS.into());
    files.insert(
        "definitions/sources.js".into(),
        r#"declare({ schema: "raw", name: "orders" });
declare({ schema: "raw", name: "wide" });
declare({ schema: "raw", name: "events" });
declare({ schema: "raw", name: "countries", assertions: { uniqueKey: ["country_code"] } });
declare({ schema: "raw", name: "regions" });
declare({ schema: "raw", name: "long_metrics", assertions: { uniqueKey: ["id", "metric"] } });"#
            .into(),
    );
    for (name, sql) in models {
        files.insert(format!("definitions/{name}.sqlx"), sql.to_string());
    }
    let mut schema = SourceSchema::new();
    let mut table = |key: &str, cols: &[&str]| {
        schema.insert(
            key.to_string(),
            cols.iter()
                .map(|c| (c.to_string(), "STRING".to_string()))
                .collect(),
        );
    };
    table(
        "p.raw.orders",
        &[
            "order_id",
            "customer_id",
            "country_code",
            "amount",
            "ordered_at",
            "status",
        ],
    );
    table("p.raw.wide", &["id", "jan", "feb", "mar", "tags"]);
    table("p.raw.events", &["id", "user_id", "kind", "value", "ts"]);
    table(
        "p.raw.countries",
        &["country_code", "country_name", "continent"],
    );
    table("p.raw.regions", &["country_code", "region_name"]);
    table("p.raw.long_metrics", &["id", "metric", "value"]);
    load_from_files(&files, Some(schema)).unwrap()
}

fn one(p: &Pipeline, table: &str) -> TableTransforms {
    let report = transform_summary(p, Some(table));
    assert!(report.unknown.is_empty(), "{:?}", report.unknown);
    assert_eq!(report.tables.len(), 1);
    report.tables.into_iter().next().unwrap()
}

fn classes(t: &TableTransforms) -> Vec<(String, ColumnClass)> {
    t.columns
        .iter()
        .map(|c| (c.column.clone(), c.class))
        .collect()
}

fn class_of(t: &TableTransforms, column: &str) -> ColumnClass {
    t.columns
        .iter()
        .find(|c| c.column == column)
        .unwrap_or_else(|| panic!("no column {column} in {t:#?}"))
        .class
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

#[test]
fn copies_renames_and_casts_are_a_reshape() {
    let p = project(&[(
        "clean",
        r#"config { type: "view" }
SELECT order_id, customer_id AS customer, CAST(amount AS NUMERIC) AS amount,
  SAFE_CAST(ordered_at AS TIMESTAMP) AS ordered_ts
FROM ${ref("orders")}"#,
    )]);
    let t = one(&p, "clean");
    assert_eq!(
        classes(&t),
        vec![
            ("order_id".into(), ColumnClass::Passthrough),
            ("customer".into(), ColumnClass::Rename),
            ("amount".into(), ColumnClass::Cast),
            ("ordered_ts".into(), ColumnClass::Cast),
        ]
    );
    assert!(t.reshape_only, "{t:#?}");
    assert!(t.breaking_columns.is_empty());
    assert!(t.unknown.is_empty());
    assert_eq!(t.table, "p.d.clean");
    assert_eq!(t.name, "clean");
    assert_eq!(t.schema, "d");
    assert_eq!(t.file.as_deref(), Some("definitions/clean.sqlx"));
    assert_eq!(t.inputs.data_inputs, s(&["p.raw.orders"]));
    assert!(t.inputs.label_lookups.is_empty());
    assert!(!t.row_filters.filters_rows);
    assert!(t.row_filters.complete);
    let amount = &t.columns[2];
    assert_eq!(
        amount.expression.as_deref(),
        Some("CAST(amount AS NUMERIC)")
    );
    assert_eq!(
        amount.sources,
        vec![SourceColumn {
            table: "p.raw.orders".into(),
            column: "amount".into()
        }]
    );
}

#[test]
fn classes_carry_through_ctes_and_subqueries() {
    let p = project(&[(
        "staged",
        r#"config { type: "table" }
WITH base AS (SELECT order_id AS id, amount FROM ${ref("orders")}),
typed AS (SELECT id, CAST(amount AS FLOAT64) AS amount FROM base)
SELECT * FROM (SELECT id, amount FROM typed) AS t"#,
    )]);
    let t = one(&p, "staged");
    assert_eq!(
        classes(&t),
        vec![
            ("id".into(), ColumnClass::Rename),
            ("amount".into(), ColumnClass::Cast),
        ]
    );
    assert!(t.reshape_only, "{t:#?}");
}

#[test]
fn a_date_function_is_not_a_cast() {
    let p = project(&[(
        "daily",
        r#"config { type: "table" }
SELECT order_id, DATE(ordered_at) AS order_date FROM ${ref("orders")}"#,
    )]);
    let t = one(&p, "daily");
    assert_eq!(class_of(&t, "order_date"), ColumnClass::DerivedExpression);
    assert!(!t.reshape_only);
}

#[test]
fn unpivot_is_wide_to_long() {
    let p = project(&[(
        "long",
        r#"config { type: "table" }
SELECT id, month, amount FROM ${ref("wide")} UNPIVOT (amount FOR month IN (jan, feb, mar))"#,
    )]);
    let t = one(&p, "long");
    assert_eq!(
        classes(&t),
        vec![
            ("id".into(), ColumnClass::Passthrough),
            ("month".into(), ColumnClass::Unpivot),
            ("amount".into(), ColumnClass::Unpivot),
        ]
    );
    assert!(t.reshape_only, "{t:#?}");
    // UNPIVOT without INCLUDE NULLS drops the null values: reported, not breaking
    assert!(t.row_filters.filters_rows);
    assert_eq!(t.row_filters.conditions[0].kind, "unpivot");
}

#[test]
fn unnest_of_a_struct_array_literal_is_wide_to_long() {
    let p = project(&[(
        "long_unnest",
        r#"config { type: "table" }
SELECT w.id, m.month, m.amount
FROM ${ref("wide")} AS w
CROSS JOIN UNNEST([STRUCT('jan' AS month, w.jan AS amount), STRUCT('feb', w.feb), STRUCT('mar', w.mar)]) AS m"#,
    )]);
    let t = one(&p, "long_unnest");
    assert_eq!(
        classes(&t),
        vec![
            ("id".into(), ColumnClass::Passthrough),
            ("month".into(), ColumnClass::Unpivot),
            ("amount".into(), ColumnClass::Unpivot),
        ]
    );
    assert!(t.reshape_only, "{t:#?}");
    assert_eq!(t.inputs.data_inputs, s(&["p.raw.wide"]));
}

#[test]
fn unnest_of_a_scalar_array_literal_with_offset() {
    let p = project(&[(
        "long_values",
        r#"config { type: "table" }
SELECT id, amount, pos FROM ${ref("wide")}, UNNEST([jan, feb, mar]) AS amount WITH OFFSET AS pos"#,
    )]);
    let t = one(&p, "long_values");
    assert_eq!(class_of(&t, "amount"), ColumnClass::Unpivot);
    assert_eq!(class_of(&t, "pos"), ColumnClass::Unpivot);
    assert!(t.reshape_only, "{t:#?}");
}

#[test]
fn unnest_of_an_array_column_flattens() {
    let p = project(&[(
        "tags",
        r#"config { type: "table" }
SELECT w.id, tag FROM ${ref("wide")} AS w, UNNEST(w.tags) AS tag"#,
    )]);
    let t = one(&p, "tags");
    assert_eq!(
        classes(&t),
        vec![
            ("id".into(), ColumnClass::Passthrough),
            ("tag".into(), ColumnClass::Unnest),
        ]
    );
    assert!(t.reshape_only, "{t:#?}");
}

#[test]
fn unnest_of_a_computed_array_is_derived() {
    let p = project(&[(
        "split",
        r#"config { type: "table" }
SELECT id, part FROM ${ref("wide")}, UNNEST(SPLIT(tags, ',')) AS part"#,
    )]);
    let t = one(&p, "split");
    assert_eq!(class_of(&t, "part"), ColumnClass::DerivedExpression);
    assert!(!t.reshape_only);
}

#[test]
fn unnest_of_an_array_that_reads_no_row_column_repeats_rows() {
    // each order comes out once per element: a fan-out even though only copies are selected
    let p = project(&[
        (
            "literal_array",
            r#"config { type: "table" }
SELECT o.order_id, o.amount FROM ${ref("orders")} AS o CROSS JOIN UNNEST([1, 2, 3]) AS n"#,
        ),
        (
            "generated_array",
            r#"config { type: "table" }
SELECT o.order_id FROM ${ref("orders")} AS o, UNNEST(GENERATE_ARRAY(1, 5)) AS n"#,
        ),
        (
            "star_with_array",
            r#"config { type: "table" }
SELECT o.* FROM ${ref("orders")} AS o LEFT JOIN UNNEST([1, 2]) AS n"#,
        ),
    ]);
    for name in ["literal_array", "generated_array", "star_with_array"] {
        let t = one(&p, name);
        assert!(!t.reshape_only, "{name}: {t:#?}");
        assert!(
            t.breaking_columns
                .iter()
                .all(|b| b.reason.contains("rows may repeat")),
            "{name}: {t:#?}"
        );
    }
}

#[test]
fn source_text_with_multibyte_characters_loads() {
    let p = project(&[(
        "labels",
        "config { type: \"table\" }\n-- caf\u{e9}\nSELECT order_id, '\u{20ac}' AS `cur\u{e9}`, \"na\u{ef}ve\" AS note FROM ${ref(\"orders\")}",
    )]);
    let t = one(&p, "labels");
    assert_eq!(class_of(&t, "order_id"), ColumnClass::Passthrough);
}

#[test]
fn pivot_operator_with_max_is_a_pivot() {
    let p = project(&[(
        "wide_again",
        r#"config { type: "table" }
SELECT * FROM (SELECT id, metric, value FROM ${ref("events")} AS e
  JOIN UNNEST(['a']) AS metric ON TRUE)
PIVOT (MAX(value) FOR metric IN ('clicks', 'views'))"#,
    )]);
    let t = one(&p, "wide_again");
    // the inner UNNEST of a literal array makes a literal column: not a reshape
    assert!(!t.reshape_only);

    let p = project(&[(
        "wide_metrics",
        r#"config { type: "table" }
SELECT * FROM (SELECT id, metric, value FROM ${ref("long_metrics")})
PIVOT (MAX(value) FOR metric IN ('clicks', 'views'))"#,
    )]);
    let t = one(&p, "wide_metrics");
    assert_eq!(
        classes(&t),
        vec![
            ("id".into(), ColumnClass::Passthrough),
            ("clicks".into(), ColumnClass::Pivot),
            ("views".into(), ColumnClass::Pivot),
        ]
    );
    assert!(t.reshape_only, "{t:#?}");
}

#[test]
fn pivot_operator_with_sum_needs_a_unique_key() {
    let p = project(&[
        (
            "summed",
            r#"config { type: "table" }
SELECT * FROM (SELECT id, kind, value FROM ${ref("events")})
PIVOT (SUM(value) FOR kind IN ('a', 'b'))"#,
        ),
        (
            "summed_unique",
            r#"config { type: "table" }
SELECT * FROM (SELECT id, metric, value FROM ${ref("long_metrics")})
PIVOT (SUM(value) FOR metric IN ('a', 'b'))"#,
        ),
    ]);
    let t = one(&p, "summed");
    assert_eq!(class_of(&t, "a"), ColumnClass::Aggregate);
    assert!(!t.reshape_only);
    let t = one(&p, "summed_unique");
    assert_eq!(class_of(&t, "a"), ColumnClass::Pivot, "{t:#?}");
    assert!(t.reshape_only, "{t:#?}");
}

#[test]
fn conditional_aggregation_with_max_is_a_pivot() {
    let p = project(&[(
        "pivoted",
        r#"config { type: "table" }
SELECT
  user_id,
  MAX(IF(kind = 'click', value, NULL)) AS click_value,
  ANY_VALUE(CASE WHEN kind = 'view' THEN value END) AS view_value,
  MIN(CASE kind WHEN 'buy' THEN value ELSE NULL END) AS buy_value
FROM ${ref("events")}
GROUP BY user_id"#,
    )]);
    let t = one(&p, "pivoted");
    assert_eq!(
        classes(&t),
        vec![
            ("user_id".into(), ColumnClass::Passthrough),
            ("click_value".into(), ColumnClass::Pivot),
            ("view_value".into(), ColumnClass::Pivot),
            ("buy_value".into(), ColumnClass::Pivot),
        ]
    );
    assert!(t.reshape_only, "{t:#?}");
    assert!(!t.row_filters.filters_rows, "{:?}", t.row_filters);
}

#[test]
fn sum_of_a_conditional_is_an_aggregate_without_a_unique_key() {
    let p = project(&[
        (
            "summed_events",
            r#"config { type: "table" }
SELECT user_id, SUM(IF(kind = 'click', value, NULL)) AS clicks
FROM ${ref("events")} GROUP BY user_id"#,
        ),
        (
            "summed_metrics",
            r#"config { type: "table" }
SELECT id, SUM(IF(metric = 'clicks', value, NULL)) AS clicks
FROM ${ref("long_metrics")} GROUP BY id"#,
        ),
        (
            "grouped_by_expression",
            r#"config { type: "table" }
SELECT DATE(ts) AS day, MAX(IF(kind = 'click', value, NULL)) AS clicks
FROM ${ref("events")} GROUP BY 1"#,
        ),
    ]);
    let t = one(&p, "summed_events");
    assert_eq!(class_of(&t, "clicks"), ColumnClass::Aggregate);
    assert!(!t.reshape_only);
    assert!(t.breaking_columns[0]
        .reason
        .contains("nothing shows one row per key"));
    // (id, metric) is the declared unique key of long_metrics: one row per key and value
    let t = one(&p, "summed_metrics");
    assert_eq!(class_of(&t, "clicks"), ColumnClass::Pivot, "{t:#?}");
    assert!(t.reshape_only);
    // the GROUP BY key is computed: not a pivot
    let t = one(&p, "grouped_by_expression");
    assert_eq!(class_of(&t, "day"), ColumnClass::DerivedExpression);
    assert_eq!(class_of(&t, "clicks"), ColumnClass::Aggregate);
    assert!(!t.reshape_only);
}

#[test]
fn left_join_to_a_declared_unique_table_adds_labels() {
    let p = project(&[(
        "orders_labelled",
        r#"config { type: "table" }
SELECT o.order_id, o.amount, c.country_name AS country, CAST(c.continent AS STRING) AS continent
FROM ${ref("orders")} AS o
LEFT JOIN ${ref("countries")} AS c ON c.country_code = o.country_code"#,
    )]);
    let t = one(&p, "orders_labelled");
    assert_eq!(
        classes(&t),
        vec![
            ("order_id".into(), ColumnClass::Passthrough),
            ("amount".into(), ColumnClass::Passthrough),
            ("country".into(), ColumnClass::LookupLabel),
            ("continent".into(), ColumnClass::LookupLabel),
        ]
    );
    assert!(t.reshape_only, "{t:#?}");
    assert_eq!(t.inputs.data_inputs, s(&["p.raw.orders"]));
    assert_eq!(t.inputs.label_lookups, s(&["p.raw.countries"]));
    assert!(!t.row_filters.filters_rows, "{:?}", t.row_filters);
    let country = &t.columns[2];
    assert!(country
        .reason
        .as_deref()
        .unwrap()
        .contains("p.raw.countries"));
}

#[test]
fn left_join_to_a_grouped_subquery_is_a_lookup() {
    let p = project(&[(
        "orders_regions",
        r#"config { type: "table" }
WITH region AS (
  SELECT country_code, region_name FROM ${ref("regions")} GROUP BY country_code, region_name
), one_region AS (
  SELECT DISTINCT country_code, region_name FROM ${ref("regions")}
)
SELECT o.order_id, r.region_name
FROM ${ref("orders")} AS o
LEFT JOIN (SELECT country_code, ANY_VALUE(region_name) AS region_name FROM region GROUP BY country_code) AS r
  USING (country_code)"#,
    )]);
    let t = one(&p, "orders_regions");
    // the joined side computes ANY_VALUE: not a copy, so not a lookup; it is unique, so no repeat
    assert_eq!(class_of(&t, "region_name"), ColumnClass::Aggregate);
    assert_eq!(t.inputs.data_inputs, s(&["p.raw.orders", "p.raw.regions"]));

    let p = project(&[(
        "orders_regions",
        r#"config { type: "table" }
WITH region AS (
  SELECT country_code, region_name FROM ${ref("regions")} GROUP BY country_code, region_name
), first_region AS (
  SELECT country_code, region_name FROM ${ref("regions")}
  QUALIFY ROW_NUMBER() OVER (PARTITION BY country_code) = 1
), keyed AS (
  SELECT DISTINCT country_code AS code, region_name FROM ${ref("regions")}
)
SELECT o.order_id, k.region_name
FROM ${ref("orders")} AS o
LEFT JOIN keyed AS k ON k.code = o.country_code AND k.region_name = 'x'"#,
    )]);
    let t = one(&p, "orders_regions");
    // DISTINCT makes (code, region_name) unique; both are pinned by the ON condition
    assert_eq!(
        class_of(&t, "region_name"),
        ColumnClass::LookupLabel,
        "{t:#?}"
    );
    assert!(t.reshape_only, "{t:#?}");
    assert_eq!(t.inputs.label_lookups, s(&["p.raw.regions"]));
}

#[test]
fn left_join_without_uniqueness_is_not_a_lookup() {
    let p = project(&[(
        "orders_regions",
        r#"config { type: "table" }
SELECT o.order_id, r.region_name
FROM ${ref("orders")} AS o
LEFT JOIN ${ref("regions")} AS r ON r.country_code = o.country_code"#,
    )]);
    let t = one(&p, "orders_regions");
    assert_eq!(class_of(&t, "region_name"), ColumnClass::Passthrough);
    assert!(!t.reshape_only);
    assert_eq!(t.inputs.data_inputs, s(&["p.raw.orders", "p.raw.regions"]));
    assert!(t.inputs.label_lookups.is_empty());
    assert_eq!(t.breaking_columns.len(), 2, "{t:#?}");
    assert!(t
        .breaking_columns
        .iter()
        .all(|b| b.reason.contains("rows may repeat")));
}

#[test]
fn a_lookup_whose_columns_filter_rows_is_a_data_input() {
    let p = project(&[(
        "european_orders",
        r#"config { type: "table" }
SELECT o.order_id, c.country_name
FROM ${ref("orders")} AS o
LEFT JOIN ${ref("countries")} AS c ON c.country_code = o.country_code
WHERE c.continent = 'Europe'"#,
    )]);
    let t = one(&p, "european_orders");
    assert_eq!(class_of(&t, "country_name"), ColumnClass::Passthrough);
    assert_eq!(
        t.inputs.data_inputs,
        s(&["p.raw.countries", "p.raw.orders"])
    );
    assert!(t.inputs.label_lookups.is_empty());
    assert!(t.row_filters.filters_rows);
    assert!(t.columns[1]
        .reason
        .as_deref()
        .unwrap()
        .contains("not only a lookup"));
}

#[test]
fn a_lookup_grouped_by_ordinal_or_group_by_all_is_a_data_input() {
    let p = project(&[
        (
            "by_ordinal",
            r#"config { type: "table" }
SELECT o.order_id, c.country_name
FROM ${ref("orders")} AS o
LEFT JOIN ${ref("countries")} AS c ON c.country_code = o.country_code
GROUP BY 1, 2"#,
        ),
        (
            "by_all",
            r#"config { type: "table" }
SELECT o.order_id, c.country_name
FROM ${ref("orders")} AS o
LEFT JOIN ${ref("countries")} AS c ON c.country_code = o.country_code
GROUP BY ALL"#,
        ),
    ]);
    for name in ["by_ordinal", "by_all"] {
        let t = one(&p, name);
        assert_eq!(
            class_of(&t, "country_name"),
            ColumnClass::Passthrough,
            "{name}"
        );
        assert!(t.inputs.label_lookups.is_empty(), "{name}: {t:#?}");
    }
}

#[test]
fn an_inner_join_is_never_a_lookup() {
    let p = project(&[(
        "orders_countries",
        r#"config { type: "table" }
SELECT o.order_id, c.country_name
FROM ${ref("orders")} AS o
JOIN ${ref("countries")} AS c USING (country_code)"#,
    )]);
    let t = one(&p, "orders_countries");
    assert_eq!(class_of(&t, "country_name"), ColumnClass::Passthrough);
    assert!(t.inputs.label_lookups.is_empty());
    assert_eq!(
        t.inputs.data_inputs,
        s(&["p.raw.countries", "p.raw.orders"])
    );
    assert!(t.columns[1]
        .reason
        .as_deref()
        .unwrap()
        .contains("INNER JOIN"));
    assert!(t.row_filters.filters_rows, "{:?}", t.row_filters);
    assert_eq!(t.row_filters.conditions[0].kind, "join");
}

#[test]
fn group_by_with_sum_breaks_the_reshape() {
    let p = project(&[(
        "totals",
        r#"config { type: "table" }
SELECT customer_id, SUM(amount) AS total FROM ${ref("orders")} GROUP BY customer_id"#,
    )]);
    let t = one(&p, "totals");
    assert_eq!(class_of(&t, "customer_id"), ColumnClass::Passthrough);
    assert_eq!(class_of(&t, "total"), ColumnClass::Aggregate);
    assert!(!t.reshape_only);
    assert_eq!(
        t.breaking_columns,
        vec![BreakingColumn {
            column: "total".into(),
            class: ColumnClass::Aggregate,
            reason: "computed by an aggregate over several rows".into(),
        }]
    );
}

#[test]
fn window_functions_break_the_reshape() {
    let p = project(&[(
        "ranked",
        r#"config { type: "table" }
SELECT order_id, ROW_NUMBER() OVER (PARTITION BY customer_id ORDER BY ordered_at) AS rn
FROM ${ref("orders")}"#,
    )]);
    let t = one(&p, "ranked");
    assert_eq!(class_of(&t, "rn"), ColumnClass::Window);
    assert!(!t.reshape_only);
    assert_eq!(t.breaking_columns[0].class, ColumnClass::Window);
}

#[test]
fn derived_expressions_and_literals_break_the_reshape() {
    let p = project(&[(
        "derived",
        r#"config { type: "table" }
SELECT order_id, amount + 1 AS bumped, 'web' AS channel, CURRENT_TIMESTAMP() AS loaded_at
FROM ${ref("orders")}"#,
    )]);
    let t = one(&p, "derived");
    assert_eq!(class_of(&t, "bumped"), ColumnClass::DerivedExpression);
    assert_eq!(class_of(&t, "channel"), ColumnClass::Literal);
    assert_eq!(class_of(&t, "loaded_at"), ColumnClass::Literal);
    assert!(!t.reshape_only);
    let broken: Vec<&str> = t
        .breaking_columns
        .iter()
        .map(|b| b.column.as_str())
        .collect();
    assert_eq!(broken, vec!["bumped", "channel", "loaded_at"]);
}

#[test]
fn row_filters_are_reported_but_do_not_break_the_reshape() {
    let p = project(&[(
        "paid",
        r#"config { type: "table" }
SELECT order_id, amount FROM ${ref("orders")} WHERE status = 'paid'
QUALIFY ROW_NUMBER() OVER (PARTITION BY order_id ORDER BY ordered_at DESC) = 1"#,
    )]);
    let t = one(&p, "paid");
    assert!(t.reshape_only, "{t:#?}");
    assert!(t.row_filters.filters_rows);
    let kinds: Vec<&str> = t
        .row_filters
        .conditions
        .iter()
        .map(|c| c.kind.as_str())
        .collect();
    assert!(
        kinds.contains(&"where") && kinds.contains(&"qualify"),
        "{kinds:?}"
    );
    assert!(t
        .row_filters
        .conditions
        .iter()
        .any(|c| c.condition.contains("status = 'paid'")));
}

#[test]
fn union_all_of_copies_stays_a_reshape() {
    let p = project(&[(
        "stacked",
        r#"config { type: "table" }
SELECT id, value FROM ${ref("events")}
UNION ALL
SELECT id, CAST(value AS STRING) FROM ${ref("long_metrics")}"#,
    )]);
    let t = one(&p, "stacked");
    assert_eq!(class_of(&t, "value"), ColumnClass::Cast);
    assert!(t.reshape_only, "{t:#?}");
    assert_eq!(
        t.inputs.data_inputs,
        s(&["p.raw.events", "p.raw.long_metrics"])
    );
}

#[test]
fn table_names_resolve_in_any_spelling() {
    let p = project(&[
        (
            "clean",
            r#"config { type: "view" }
SELECT order_id FROM ${ref("orders")}"#,
        ),
        (
            "other",
            r#"config { type: "view" }
SELECT id FROM ${ref("events")}"#,
        ),
    ]);
    for name in ["clean", "d.clean", "p.d.clean", "`p.d.clean`"] {
        let report = transform_summary(&p, Some(name));
        assert!(report.unknown.is_empty(), "{name}: {:?}", report.unknown);
        let keys: Vec<&str> = report.tables.iter().map(|t| t.table.as_str()).collect();
        assert_eq!(keys, vec!["p.d.clean"], "{name}");
    }
    let all = transform_summary(&p, None);
    let keys: Vec<&str> = all.tables.iter().map(|t| t.table.as_str()).collect();
    assert_eq!(keys, vec!["p.d.clean", "p.d.other"]);
}

#[test]
fn unknown_tables_are_reported_not_errors() {
    let p = project(&[(
        "clean",
        r#"config { type: "view" }
SELECT order_id FROM ${ref("orders")}"#,
    )]);
    let report = transform_summary(&p, Some("nope"));
    assert!(report.tables.is_empty());
    assert_eq!(
        report.unknown,
        vec![UnknownTable {
            table: "nope".into(),
            reason: "not_found".into()
        }]
    );
    let report = transform_summary(&p, Some("orders"));
    assert!(report.tables.is_empty());
    assert_eq!(report.unknown[0].reason, "not_a_query_model");
}

#[test]
fn only_query_models_that_build_tables_are_summarised() {
    let p = project(&[
        (
            "clean",
            r#"config { type: "view" }
SELECT order_id FROM ${ref("orders")}"#,
        ),
        (
            "check",
            r#"config { type: "assertion" }
SELECT * FROM ${ref("clean")} WHERE order_id IS NULL"#,
        ),
        (
            "cleanup",
            r#"config { type: "operations" }
DELETE FROM ${ref("clean")} WHERE TRUE"#,
        ),
    ]);
    let report = transform_summary(&p, None);
    let keys: Vec<&str> = report.tables.iter().map(|t| t.table.as_str()).collect();
    assert_eq!(keys, vec!["p.d.clean"]);
}

#[test]
fn an_unexpanded_star_is_unknown() {
    let p = project(&[(
        "copied",
        r#"config { type: "table" }
SELECT * FROM `p.elsewhere.unknown_table`"#,
    )]);
    let t = one(&p, "copied");
    assert!(!t.reshape_only);
    assert!(
        t.unknown.iter().any(|u| u.starts_with("unexpanded_star")),
        "{t:#?}"
    );
    assert_eq!(t.columns.last().unwrap().class, ColumnClass::Unknown);
    assert_eq!(t.inputs.data_inputs, s(&["p.elsewhere.unknown_table"]));
}

#[test]
fn reports_are_deterministic_and_serialise_with_snake_case_names() {
    let models: &[(&str, &str)] = &[
        (
            "orders_labelled",
            r#"config { type: "table" }
SELECT o.order_id, c.country_name FROM ${ref("orders")} AS o
LEFT JOIN ${ref("countries")} AS c ON c.country_code = o.country_code"#,
        ),
        (
            "totals",
            r#"config { type: "table" }
SELECT customer_id, SUM(amount) AS total FROM ${ref("orders")} GROUP BY customer_id"#,
        ),
        (
            "long",
            r#"config { type: "table" }
SELECT id, month, amount FROM ${ref("wide")} UNPIVOT (amount FOR month IN (jan, feb, mar))"#,
        ),
    ];
    let first = transform_summary(&project(models), None);
    let second = transform_summary(&project(models), None);
    assert_eq!(first, second);
    let a = serde_json::to_string(&first).unwrap();
    let b = serde_json::to_string(&second).unwrap();
    assert_eq!(a, b);
    let value: serde_json::Value = serde_json::from_str(&a).unwrap();
    let table = &value["tables"][1];
    assert_eq!(table["table"], "p.d.orders_labelled");
    let keys: Vec<&str> = table
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for key in [
        "table",
        "name",
        "schema",
        "file",
        "columns",
        "reshape_only",
        "breaking_columns",
        "row_filters",
        "inputs",
        "unknown",
    ] {
        assert!(keys.contains(&key), "{key} missing from {keys:?}");
    }
    assert_eq!(table["columns"][1]["class"], "lookup_label");
    assert_eq!(table["inputs"]["label_lookups"][0], "p.raw.countries");
    assert_eq!(table["row_filters"]["filters_rows"], false);
    let back: TransformsReport = serde_json::from_str(&a).unwrap();
    assert_eq!(back, first);
}

#[test]
fn a_lookup_whose_columns_feed_a_computed_value_is_a_data_input() {
    let p = project(&[(
        "orders_flagged",
        r#"config { type: "table" }
SELECT o.order_id, c.country_name, IF(c.country_code IS NULL, TRUE, FALSE) AS unknown_country
FROM ${ref("orders")} AS o
LEFT JOIN ${ref("countries")} AS c ON c.country_code = o.country_code"#,
    )]);
    let t = one(&p, "orders_flagged");
    assert_eq!(class_of(&t, "country_name"), ColumnClass::Passthrough);
    assert_eq!(
        class_of(&t, "unknown_country"),
        ColumnClass::DerivedExpression
    );
    assert!(t.inputs.label_lookups.is_empty());
    assert_eq!(
        t.inputs.data_inputs,
        s(&["p.raw.countries", "p.raw.orders"])
    );
    assert!(!t.reshape_only);
}

#[test]
fn a_set_operation_mixing_a_constant_with_a_column_is_not_a_literal() {
    // columns match by position, so the branches name theirs differently
    let constant = "SELECT 'none' AS tag FROM ${ref(\"orders\")}";
    let read = "SELECT status AS state FROM ${ref(\"orders\")}";
    let null = "SELECT NULL AS nothing FROM ${ref(\"orders\")}";
    let typed_null = "SELECT CAST(NULL AS STRING) FROM ${ref(\"orders\")}";
    let mut cases: Vec<(String, String)> = Vec::new();
    for (name, sql) in [
        ("constant_first", format!("{constant} UNION ALL {read}")),
        ("constant_last", format!("{read} UNION ALL {constant}")),
        (
            "three_first",
            format!("{constant} UNION ALL {read} UNION ALL {read}"),
        ),
        (
            "three_middle",
            format!("{read} UNION ALL {constant} UNION ALL {read}"),
        ),
        (
            "three_last",
            format!("{constant} UNION ALL {constant} UNION ALL {read}"),
        ),
        (
            "nested",
            format!(
                "{constant} UNION ALL ({constant} UNION DISTINCT ({read} UNION ALL {constant}))"
            ),
        ),
        (
            "in_cte",
            format!("WITH u AS ({constant} UNION ALL {read}) SELECT tag FROM u"),
        ),
        (
            "in_subquery",
            format!("SELECT x.state FROM ({read} UNION ALL {constant}) AS x"),
        ),
        (
            "cast_outside",
            format!(
                "WITH u AS ({constant} UNION ALL {read}) SELECT CAST(tag AS STRING) AS tag FROM u"
            ),
        ),
        ("null_first", format!("{null} UNION ALL {read}")),
        ("null_last", format!("{read} UNION ALL {typed_null}")),
        (
            "union_distinct",
            format!("{constant} UNION DISTINCT {read}"),
        ),
        ("intersect", format!("{constant} INTERSECT DISTINCT {read}")),
        (
            "intersect_reversed",
            format!("{read} INTERSECT DISTINCT {constant}"),
        ),
        ("except", format!("{read} EXCEPT DISTINCT {constant}")),
        (
            "except_reversed",
            format!("{constant} EXCEPT DISTINCT {read}"),
        ),
    ] {
        cases.push((
            name.to_string(),
            format!("config {{ type: \"table\" }}\n{sql}"),
        ));
    }
    let models: Vec<(&str, &str)> = cases
        .iter()
        .map(|(n, q)| (n.as_str(), q.as_str()))
        .collect();
    let p = project(&models);
    for (name, _) in &models {
        let t = one(&p, name);
        let column = t
            .columns
            .first()
            .unwrap_or_else(|| panic!("{name}: {t:#?}"));
        assert_eq!(
            column.class,
            ColumnClass::DerivedExpression,
            "{name}: {t:#?}"
        );
        assert!(!t.reshape_only, "{name}: {t:#?}");
        assert!(t.unknown.is_empty(), "{name}: {t:#?}");
        // the right side of EXCEPT only filters rows, so it is not a source of the values
        let sources = if *name == "except_reversed" {
            Vec::new()
        } else {
            vec![SourceColumn {
                table: "p.raw.orders".into(),
                column: "status".into(),
            }]
        };
        assert_eq!(column.sources, sources, "{name}: {t:#?}");
    }
}

#[test]
fn a_set_operation_of_constants_stays_a_literal() {
    let p = project(&[(
        "constants",
        r#"config { type: "table" }
WITH u AS (
  SELECT 'a' AS tag, NULL AS nothing
  UNION ALL SELECT CAST('b' AS STRING) AS other, NULL
  UNION DISTINCT SELECT CONCAT('c', 'd'), CAST(NULL AS STRING)
)
SELECT tag, nothing FROM u"#,
    )]);
    let t = one(&p, "constants");
    assert_eq!(class_of(&t, "tag"), ColumnClass::Literal, "{t:#?}");
    assert_eq!(class_of(&t, "nothing"), ColumnClass::Literal, "{t:#?}");
}
