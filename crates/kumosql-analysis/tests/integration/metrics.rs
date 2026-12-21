use super::common::*;

use kumosql_analysis::metrics::*;
use kumosql_analysis::table_profile::{meaning_tree, DeclaredGrain, DeclaredGrains};
use kumosql_pipeline::{Model, Pipeline, SourceSchema, Target};

fn metrics_schema() -> SourceSchema {
    schema(&[
        (
            "proj.raw.orders",
            &[
                ("id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "FLOAT64"),
                ("status", "STRING"),
                ("region_id", "INT64"),
                ("order_date", "DATE"),
                ("created_at", "TIMESTAMP"),
            ],
        ),
        (
            "proj.raw.refunds",
            &[
                ("refund_id", "INT64"),
                ("order_id", "INT64"),
                ("amount", "FLOAT64"),
                ("reason", "STRING"),
            ],
        ),
        (
            "proj.raw.customers",
            &[("id", "INT64"), ("region", "STRING")],
        ),
    ])
}

fn pipeline(models: &[(&str, &str)]) -> Pipeline {
    let built: Vec<Model> = models
        .iter()
        .map(|(name, sql)| {
            Model::new(
                Target::new("proj", "core", *name),
                kumosql_pipeline::ModelKind::Table,
                *sql,
            )
        })
        .collect();
    let sources = vec![
        Target::new("proj", "raw", "orders"),
        Target::new("proj", "raw", "refunds"),
        Target::new("proj", "raw", "customers"),
    ];
    Pipeline::new(built, sources, metrics_schema())
}

fn options() -> MetricDefinitionOptions {
    MetricDefinitionOptions::default()
}

/// The definition of `column` in a single model `m` running `sql`.
fn one(sql: &str, column: &str) -> MetricDefinition {
    let p = pipeline(&[("m", sql)]);
    metric_definition(&p, "m", column, &options())
}

/// `SELECT customer_id, <expr> AS n FROM orders GROUP BY customer_id`.
fn grouped(expr: &str) -> MetricDefinition {
    one(
        &format!("SELECT customer_id, {expr} AS n FROM proj.raw.orders GROUP BY customer_id"),
        "n",
    )
}

/// `SELECT <expr> AS n FROM orders` (a scalar aggregate).
fn scalar(expr: &str) -> MetricDefinition {
    one(&format!("SELECT {expr} AS n FROM proj.raw.orders"), "n")
}

fn count(d: &MetricDefinition) -> Option<(&AggregateFunction, bool)> {
    d.aggregate.as_ref().map(|a| (&a.function, a.distinct))
}

fn pred(d: &MetricDefinition) -> String {
    d.conditional
        .as_ref()
        .expect("conditional")
        .predicate
        .clone()
}

#[test]
fn conditional_counts_written_five_ways_are_one_definition() {
    let forms = [
        "COUNTIF(status = 'x')",
        "SUM(IF(status = 'x', 1, 0))",
        "SUM(CASE WHEN status = 'x' THEN 1 ELSE 0 END)",
        "COUNT(CASE WHEN status = 'x' THEN 1 END)",
        "COUNT(IF(status = 'x', 1, NULL))",
        "COUNTIF('x' = status)",
    ];
    let defs: Vec<MetricDefinition> = forms.iter().map(|f| grouped(f)).collect();
    let first = &defs[0];
    assert_eq!(
        count(first),
        Some((&AggregateFunction::Count, false)),
        "{first:#?}"
    );
    assert_eq!(first.measure.as_ref().unwrap().expression, "*");
    assert_eq!(pred(first), "col:proj.raw.orders.status = 'x'");
    assert_eq!(first.null_handling.no_match_result, NoMatchResult::Zero);
    assert!(first.fully_resolved(), "{first:#?}");
    for (form, d) in forms.iter().zip(&defs) {
        assert!(first.semantic_eq(d), "{form}: {d:#?}");
    }
}

#[test]
fn equal_forms_compare_equal_with_eq_once_locations_are_cleared() {
    // The same model and column name in four projects: `==` on the whole definition.
    let forms = [
        "COUNTIF(status = 'x')",
        "SUM(IF(status = 'x', 1, 0))",
        "SUM(CASE WHEN status = 'x' THEN 1 ELSE 0 END)",
        "COUNT(CASE WHEN status = 'x' THEN 1 END)",
    ];
    let defs: Vec<MetricDefinition> = forms
        .iter()
        .map(|f| grouped(f).without_locations())
        .collect();
    for d in &defs[1..] {
        assert_eq!(&defs[0], d);
    }
}

#[test]
fn sum_with_zero_else_differs_from_sum_with_null_else() {
    let zero = grouped("SUM(IF(status = 'x', amount, 0))");
    let zero_case = grouped("SUM(CASE WHEN status = 'x' THEN amount ELSE 0 END)");
    let null = grouped("SUM(IF(status = 'x', amount, NULL))");
    let null_case = grouped("SUM(CASE WHEN status = 'x' THEN amount END)");
    assert_eq!(count(&zero), Some((&AggregateFunction::Sum, false)));
    assert_eq!(
        zero.measure.as_ref().unwrap().expression,
        "col:proj.raw.orders.amount"
    );
    assert_eq!(pred(&zero), "col:proj.raw.orders.status = 'x'");
    assert_eq!(zero.null_handling.no_match_result, NoMatchResult::Zero);
    assert_eq!(null.null_handling.no_match_result, NoMatchResult::Null);
    assert!(zero.semantic_eq(&zero_case));
    assert!(null.semantic_eq(&null_case));
    assert!(!zero.semantic_eq(&null));
    assert!(!null_case.semantic_eq(&zero_case));
    // And neither is the count of the same rows.
    assert!(!zero.semantic_eq(&grouped("COUNTIF(status = 'x')")));
}

#[test]
fn distinct_counts_keep_the_condition() {
    let a = grouped("COUNT(DISTINCT IF(status = 'x', id, NULL))");
    let b = grouped("COUNT(DISTINCT CASE WHEN status = 'x' THEN id END)");
    assert_eq!(count(&a), Some((&AggregateFunction::Count, true)));
    assert_eq!(
        a.measure.as_ref().unwrap().expression,
        "col:proj.raw.orders.id"
    );
    assert_eq!(pred(&a), "col:proj.raw.orders.status = 'x'");
    assert!(a.semantic_eq(&b));
    assert!(!a.semantic_eq(&grouped("COUNT(DISTINCT id)")));
    assert!(!a.semantic_eq(&grouped("COUNT(id)")));
}

#[test]
fn avg_min_max_are_conditional_only_with_a_null_else() {
    for f in ["AVG", "MIN", "MAX"] {
        let cond = grouped(&format!("{f}(IF(status = 'x', amount, NULL))"));
        assert_eq!(pred(&cond), "col:proj.raw.orders.status = 'x'", "{f}");
        assert_eq!(
            cond.measure.as_ref().unwrap().expression,
            "col:proj.raw.orders.amount"
        );
        assert!(cond.semantic_eq(&grouped(&format!(
            "{f}(CASE WHEN status = 'x' THEN amount END)"
        ))));
        // Zeros are averaged in (or are the minimum): not a condition.
        let zero = grouped(&format!("{f}(IF(status = 'x', amount, 0))"));
        assert!(zero.conditional.is_none(), "{f}: {zero:#?}");
        let measure = &zero.measure.as_ref().unwrap().expression;
        assert!(measure.starts_with("IF("), "{f}: {measure}");
        assert!(!zero.semantic_eq(&cond), "{f}");
        let case = grouped(&format!(
            "{f}(CASE WHEN status = 'x' THEN amount ELSE 0 END)"
        ));
        assert!(case.conditional.is_none());
        assert!(!case.semantic_eq(&cond));
    }
}

#[test]
fn count_of_a_column_is_not_a_count_of_rows() {
    let rows = grouped("COUNT(*)");
    assert_eq!(rows.measure.as_ref().unwrap().expression, "*");
    assert!(rows.semantic_eq(&grouped("COUNT(1)")));
    assert!(!rows.semantic_eq(&grouped("COUNT(amount)")));
    assert!(!rows.semantic_eq(&grouped("COUNT(DISTINCT amount)")));
    assert!(!grouped("SUM(amount)").semantic_eq(&grouped("AVG(amount)")));
}

#[test]
fn sum_of_a_cast_condition_is_not_a_count() {
    // `SUM(CAST(p AS INT64))` is NULL for a group where `p` is NULL on every row; `COUNTIF(p)`
    // is 0. Not folded.
    let cast = grouped("SUM(CAST(status = 'x' AS INT64))");
    assert!(cast.conditional.is_none());
    assert!(!cast.semantic_eq(&grouped("COUNTIF(status = 'x')")));
}

#[test]
fn at_table_grain_an_empty_input_tells_sum_from_count() {
    let countif = scalar("COUNTIF(status = 'x')");
    let sum = scalar("SUM(IF(status = 'x', 1, 0))");
    assert_eq!(countif.grain, MetricGrain::Table);
    assert_eq!(
        countif.null_handling.empty_input_result,
        Some(NoMatchResult::Zero)
    );
    assert_eq!(
        sum.null_handling.empty_input_result,
        Some(NoMatchResult::Null)
    );
    assert!(!countif.semantic_eq(&sum));
    // Zero else and NULL else give the same empty-input value but a different group value.
    assert!(!scalar("SUM(IF(status = 'x', amount, 0))")
        .semantic_eq(&scalar("SUM(IF(status = 'x', amount, NULL))")));
    // A group of a GROUP BY always has a row.
    assert_eq!(
        grouped("COUNTIF(status = 'x')")
            .null_handling
            .empty_input_result,
        None
    );
}

#[test]
fn predicates_are_normalized_like_the_row_scope() {
    let a = grouped("COUNTIF(status = 'x' AND amount > 5)");
    let b = grouped("COUNTIF(5 < amount AND 'x' = status)");
    assert!(a.semantic_eq(&b), "{a:#?}\n{b:#?}");
    assert_eq!(
        pred(&a),
        "col:proj.raw.orders.amount > 5 AND col:proj.raw.orders.status = 'x'"
    );
    // Parseable back with the meaning parser.
    assert!(meaning_tree(&pred(&a)).is_some());
}

#[test]
fn a_filter_two_models_upstream_keeps_its_origin_model() {
    let p = pipeline(&[
        (
            "stg",
            "SELECT id, customer_id, amount FROM proj.raw.orders WHERE status != 'test'",
        ),
        (
            "mid",
            "SELECT customer_id, amount FROM proj.core.stg WHERE amount > 0",
        ),
        (
            "mart",
            "SELECT customer_id, SUM(amount) AS total FROM proj.core.mid GROUP BY customer_id",
        ),
    ]);
    let d = metric_definition(&p, "mart", "total", &options());
    let origins: Vec<(&str, &str, PredicateOrigin)> = d
        .row_scope
        .iter()
        .map(|p| (p.predicate.as_str(), p.origin_model.as_str(), p.origin))
        .collect();
    assert_eq!(
        origins,
        vec![
            (
                "col:proj.raw.orders.amount > 0",
                "proj.core.mid",
                PredicateOrigin::Where
            ),
            (
                "col:proj.raw.orders.status != 'test'",
                "proj.core.stg",
                PredicateOrigin::Where
            ),
        ]
    );
    assert_eq!(
        d.grain,
        MetricGrain::Keys(vec!["col:proj.raw.orders.customer_id".into()])
    );
}

#[test]
fn row_scope_is_in_conjunctive_normal_form_sorted_and_deduplicated() {
    let d = one(
        "SELECT SUM(amount) AS n FROM proj.raw.orders \
         WHERE (status = 'a' AND amount > 1) OR region_id = 3 AND status = 'a' AND status = 'a'",
        "n",
    );
    let texts: Vec<&str> = d.row_scope.iter().map(|p| p.predicate.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "col:proj.raw.orders.amount > 1 OR col:proj.raw.orders.region_id = 3",
            "col:proj.raw.orders.status = 'a'",
        ],
        "{d:#?}"
    );
}

#[test]
fn a_filter_in_where_or_in_an_inner_join_on_is_one_metric() {
    // Customers are unique by id, so neither join repeats rows: only the clause differs.
    let mut declared = DeclaredGrains::new();
    declared.insert(
        "proj.raw.customers".into(),
        DeclaredGrain::new(vec!["id".into()], "test"),
    );
    let keyed = MetricDefinitionOptions {
        declared_grains: declared,
    };
    let def = |sql: &str| metric_definition(&pipeline(&[("m", sql)]), "m", "n", &keyed);
    let in_on = def("SELECT SUM(o.amount) AS n FROM proj.raw.orders AS o \
         JOIN proj.raw.customers AS c ON o.customer_id = c.id AND c.region = 'eu'");
    let in_where = def("SELECT SUM(o.amount) AS n FROM proj.raw.orders AS o \
         JOIN proj.raw.customers AS c ON o.customer_id = c.id WHERE c.region = 'eu'");
    assert!(in_on.fanout_risk.is_empty() && in_where.fanout_risk.is_empty());
    let origins = |d: &MetricDefinition| -> Vec<PredicateOrigin> {
        d.row_scope.iter().map(|p| p.origin).collect()
    };
    // The clause is still reported ...
    assert_ne!(origins(&in_on), origins(&in_where));
    // ... but it does not make two metrics.
    assert!(in_on.semantic_eq(&in_where), "{in_on:#?}\n{in_where:#?}");
    // A left join's ON does not filter the preserved side: not the same metric.
    let left = def("SELECT SUM(o.amount) AS n FROM proj.raw.orders AS o \
         LEFT JOIN proj.raw.customers AS c ON o.customer_id = c.id AND c.region = 'eu'");
    assert!(!left.semantic_eq(&in_where));
}

#[test]
fn joins_filter_rows_only_when_they_are_inner() {
    let d = one(
        "SELECT SUM(o.amount) AS n FROM proj.raw.orders AS o \
         JOIN proj.raw.customers AS c ON o.customer_id = c.id AND c.region = 'eu' \
         LEFT JOIN proj.raw.refunds AS r ON r.order_id = o.id AND r.reason = 'late'",
        "n",
    );
    let by: Vec<(PredicateOrigin, &str)> = d
        .row_scope
        .iter()
        .map(|p| (p.origin, p.predicate.as_str()))
        .collect();
    assert_eq!(
        by,
        vec![
            (
                PredicateOrigin::InnerJoin,
                "EXISTS_MATCH(col:proj.raw.customers.id = col:proj.raw.orders.customer_id)"
            ),
            (
                PredicateOrigin::JoinOn,
                "col:proj.raw.customers.region = 'eu'"
            ),
        ],
        "{d:#?}"
    );
}

#[test]
fn having_and_qualify_are_part_of_the_row_scope() {
    let d = one(
        "SELECT customer_id, SUM(amount) AS n FROM proj.raw.orders GROUP BY customer_id \
         HAVING SUM(amount) > 100",
        "n",
    );
    assert_eq!(d.row_scope.len(), 1);
    assert_eq!(d.row_scope[0].origin, PredicateOrigin::Having);
    assert_eq!(
        d.row_scope[0].predicate,
        "agg:SUM(col:proj.raw.orders.amount) > 100"
    );
    let q = one(
        "SELECT id, amount AS n FROM proj.raw.orders \
         QUALIFY ROW_NUMBER() OVER (PARTITION BY id ORDER BY amount DESC) = 1",
        "n",
    );
    assert_eq!(q.row_scope.len(), 1);
    assert_eq!(q.row_scope[0].origin, PredicateOrigin::Qualify);
}

#[test]
fn a_rounded_scaled_ratio_is_a_ratio_with_a_scale_and_rounding() {
    let d = one(
        "SELECT customer_id, ROUND(100 * SAFE_DIVIDE(SUM(amount), COUNT(*)), 1) AS n \
         FROM proj.raw.orders GROUP BY customer_id",
        "n",
    );
    let ratio = d.ratio.as_ref().expect("ratio");
    assert_eq!(d.scale.multiplier, "100");
    assert_eq!(d.scale.offset, "0");
    assert_eq!(
        d.scale.rounding,
        Some(Rounding {
            function: RoundingFunction::Round,
            digits: 1
        })
    );
    assert_eq!(ratio.zero_denominator, ZeroDenominator::Null);
    assert!(d.aggregate.is_none() && d.measure.is_none() && d.conditional.is_none());
    assert_eq!(
        count(&ratio.numerator),
        Some((&AggregateFunction::Sum, false))
    );
    assert_eq!(
        ratio.numerator.measure.as_ref().unwrap().expression,
        "col:proj.raw.orders.amount"
    );
    assert_eq!(ratio.denominator.measure.as_ref().unwrap().expression, "*");
    // The sides inline in the ratio's SELECT repeat its grain and scope.
    assert_eq!(ratio.numerator.grain, d.grain);
}

#[test]
fn ratio_spellings_agree_and_zero_denominator_behavior_is_recorded() {
    let base = |expr: &str| {
        one(
            &format!("SELECT {expr} AS n FROM proj.raw.orders GROUP BY customer_id"),
            "n",
        )
    };
    let safe = base("SAFE_DIVIDE(SUM(amount), COUNT(*)) * 100");
    for other in [
        "100 * SAFE_DIVIDE(SUM(amount), COUNT(*))",
        "100.0 * SAFE_DIVIDE(SUM(amount), COUNT(*))",
        "SAFE_DIVIDE(100 * SUM(amount), COUNT(*))",
        "SAFE_DIVIDE(SUM(amount), COUNT(*) / 100)",
        "SAFE_DIVIDE(SUM(amount) * 100, COUNT(*))",
        "100 * SUM(amount) / NULLIF(COUNT(*), 0)",
    ] {
        let d = base(other);
        assert!(safe.semantic_eq(&d), "{other}\n{d:#?}");
        assert_eq!(d.scale.multiplier, "100", "{other}");
    }
    let plain = base("SUM(amount) / COUNT(*)");
    assert_eq!(
        plain.ratio.as_ref().unwrap().zero_denominator,
        ZeroDenominator::Error
    );
    assert!(!plain.semantic_eq(&base("SAFE_DIVIDE(SUM(amount), COUNT(*))")));
    let cases = [
        (
            "IEEE_DIVIDE(SUM(amount), COUNT(*))",
            ZeroDenominator::IeeeSpecial,
        ),
        ("SUM(amount) / NULLIF(COUNT(*), 0)", ZeroDenominator::Null),
        (
            "COALESCE(SAFE_DIVIDE(SUM(amount), COUNT(*)), 0)",
            ZeroDenominator::Zero,
        ),
        (
            "IF(COUNT(*) = 0, NULL, SUM(amount) / COUNT(*))",
            ZeroDenominator::Null,
        ),
        (
            "IF(COUNT(*) = 0, 0, SUM(amount) / COUNT(*))",
            ZeroDenominator::Zero,
        ),
        (
            "CASE WHEN COUNT(*) != 0 THEN SUM(amount) / COUNT(*) ELSE 0 END",
            ZeroDenominator::Zero,
        ),
    ];
    for (expr, zero) in cases {
        let d = base(expr);
        assert_eq!(
            d.ratio.as_ref().expect(expr).zero_denominator,
            zero,
            "{expr}"
        );
    }
    // Four different behaviors for a zero denominator are four different metrics.
    assert!(!base("IEEE_DIVIDE(SUM(amount), COUNT(*))")
        .semantic_eq(&base("SAFE_DIVIDE(SUM(amount), COUNT(*))")));
    assert!(!base("COALESCE(SAFE_DIVIDE(SUM(amount), COUNT(*)), 0)")
        .semantic_eq(&base("SAFE_DIVIDE(SUM(amount), COUNT(*))")));
}

#[test]
fn constants_become_scale_and_offset() {
    let d = scalar("SUM(amount) / 100");
    assert!(d.ratio.is_none());
    assert_eq!(d.scale.multiplier, "1/100");
    assert_eq!(count(&d), Some((&AggregateFunction::Sum, false)));
    assert!(d.semantic_eq(&scalar("SUM(amount) * 0.01")));
    assert!(!d.semantic_eq(&scalar("SUM(amount)")));
    let o = scalar("SUM(amount) - 1");
    assert_eq!(o.scale.multiplier, "1");
    assert_eq!(o.scale.offset, "-1");
    let both = scalar("(SUM(amount) / 1000) + 5");
    assert_eq!(both.scale.multiplier, "1/1000");
    assert_eq!(both.scale.offset, "5");
    let nested = scalar("ROUND(SUM(amount) / 1000, 2)");
    assert_eq!(nested.scale.multiplier, "1/1000");
    assert_eq!(nested.scale.rounding.as_ref().unwrap().digits, 2);
    // Rounding inside a scale is not the scale of a rounding.
    let inner = scalar("100 * ROUND(SUM(amount), 2)");
    assert!(inner.scale.rounding.is_none());
    assert!(!inner.semantic_eq(&scalar("ROUND(100 * SUM(amount), 2)")));
    // a / b / 1000
    let r = one(
        "SELECT SAFE_DIVIDE(SUM(amount), COUNT(*)) / 1000 AS n FROM proj.raw.orders",
        "n",
    );
    assert!(r.ratio.is_some());
    assert_eq!(r.scale.multiplier, "1/1000");
}

#[test]
fn null_handling_inside_and_around_the_aggregate() {
    let inside = grouped("SUM(COALESCE(amount, 0))");
    assert_eq!(inside.null_handling.measure_default.as_deref(), Some("0"));
    assert_eq!(
        inside.measure.as_ref().unwrap().expression,
        "col:proj.raw.orders.amount"
    );
    assert!(inside.null_handling.result_default.is_none());
    let around = grouped("COALESCE(SUM(amount), 0)");
    assert_eq!(around.null_handling.result_default.as_deref(), Some("0"));
    assert!(around.null_handling.measure_default.is_none());
    let ifnull = grouped("IFNULL(SUM(amount), 0)");
    assert!(ifnull.semantic_eq(&around));
    let plain = grouped("SUM(amount)");
    assert!(!inside.semantic_eq(&plain));
    assert!(!around.semantic_eq(&plain));
    assert!(!inside.semantic_eq(&around));
}

#[test]
fn a_join_without_a_proven_key_is_a_fanout_risk() {
    let sql = "SELECT o.customer_id, SUM(o.amount) AS n FROM proj.raw.orders AS o \
               JOIN proj.raw.refunds AS r ON r.order_id = o.id GROUP BY o.customer_id";
    let p = pipeline(&[("m", sql)]);
    let d = metric_definition(&p, "m", "n", &options());
    assert_eq!(d.fanout_risk.len(), 1, "{d:#?}");
    let risk = &d.fanout_risk[0];
    assert_eq!(risk.join, "proj.raw.refunds");
    assert_eq!(risk.origin_model, "proj.core.m");
    assert_eq!(risk.reason, "no_proven_unique_key");
    assert_eq!(risk.keys, vec!["order_id"]);

    // A declared key on the join columns clears it.
    let mut declared = DeclaredGrains::new();
    declared.insert(
        "proj.raw.refunds".into(),
        DeclaredGrain::new(vec!["order_id".into()], "test"),
    );
    let proven = metric_definition(
        &p,
        "m",
        "n",
        &MetricDefinitionOptions {
            declared_grains: declared.clone(),
        },
    );
    assert!(proven.fanout_risk.is_empty(), "{proven:#?}");

    // A key that is not the join column does not.
    let mut other = DeclaredGrains::new();
    other.insert(
        "proj.raw.refunds".into(),
        DeclaredGrain::new(vec!["refund_id".into()], "test"),
    );
    let still = metric_definition(
        &p,
        "m",
        "n",
        &MetricDefinitionOptions {
            declared_grains: other,
        },
    );
    assert_eq!(still.fanout_risk.len(), 1);
    assert_eq!(still.fanout_risk[0].reason, "join_columns_do_not_cover_key");
}

#[test]
fn a_key_the_project_states_counts_as_proven() {
    let mut p = pipeline(&[(
        "m",
        "SELECT c.region, SUM(o.amount) AS n FROM proj.raw.orders AS o \
         JOIN proj.raw.customers AS c ON o.customer_id = c.id GROUP BY c.region",
    )]);
    let d = metric_definition(&p, "m", "n", &options());
    assert_eq!(d.fanout_risk.len(), 1, "{d:#?}");
    p.source_unique_keys
        .insert("proj.raw.customers".into(), vec![vec!["id".into()]]);
    let d = metric_definition(&p, "m", "n", &options());
    assert!(d.fanout_risk.is_empty(), "{d:#?}");
}

#[test]
fn fanout_in_an_upstream_model_reaches_the_aggregate() {
    let p = pipeline(&[
        (
            "enriched",
            "SELECT o.id, o.amount FROM proj.raw.orders AS o \
             LEFT JOIN proj.raw.refunds AS r ON r.order_id = o.id",
        ),
        (
            "mart",
            "SELECT SUM(amount) AS total FROM proj.core.enriched",
        ),
    ]);
    let d = metric_definition(&p, "mart", "total", &options());
    assert_eq!(d.fanout_risk.len(), 1, "{d:#?}");
    assert_eq!(d.fanout_risk[0].origin_model, "proj.core.enriched");
}

#[test]
fn time_windows_are_split_out_of_the_row_scope() {
    let d = one(
        "SELECT SUM(amount) AS n FROM proj.raw.orders \
         WHERE order_date >= DATE_SUB(CURRENT_DATE(), INTERVAL 28 DAY) AND status = 'a' \
         AND created_at < TIMESTAMP '2030-01-01 00:00:00'",
        "n",
    );
    let window: Vec<&str> = d.time_window.iter().map(|p| p.predicate.as_str()).collect();
    assert_eq!(
        window,
        vec![
            "TIMESTAMP '2030-01-01 00:00:00' > col:proj.raw.orders.created_at",
            "col:proj.raw.orders.order_date >= DATE_SUB(CURRENT_DATE(), INTERVAL 28 DAY)",
        ],
        "{d:#?}"
    );
    let scope: Vec<&str> = d.row_scope.iter().map(|p| p.predicate.as_str()).collect();
    assert_eq!(scope, vec!["col:proj.raw.orders.status = 'a'"]);
    // The clock written without parentheses reads the same.
    let bare = one(
        "SELECT SUM(amount) AS n FROM proj.raw.orders \
         WHERE order_date >= DATE_SUB(CURRENT_DATE, INTERVAL 28 DAY)",
        "n",
    );
    assert_eq!(bare.time_window[0].predicate, window[1]);
    // A date comparison on a column whose type is unknown stays in the row scope.
    let unknown = one(
        "SELECT SUM(amount) AS n FROM proj.raw.orders WHERE region_id >= 5 AND id < 10",
        "n",
    );
    assert!(unknown.time_window.is_empty());
    assert_eq!(unknown.row_scope.len(), 2);
}

#[test]
fn what_cannot_be_resolved_is_listed_not_dropped() {
    // A UDF-free but unresolvable column: an unknown source column in a join.
    let d = one(
        "SELECT SUM(amount) AS n FROM proj.raw.orders WHERE amount IN (SELECT amount FROM proj.raw.refunds)",
        "n",
    );
    assert!(
        d.unresolved
            .iter()
            .any(|u| u.part == "row_scope" && u.reason.contains("subquery_expression")),
        "{d:#?}"
    );
    assert!(!d.fully_resolved());
    assert!(!d.semantic_eq(&d));
    let missing = metric_definition(
        &pipeline(&[("m", "SELECT 1 AS a")]),
        "m",
        "nope",
        &options(),
    );
    assert_eq!(missing.unresolved[0].part, "column");
    let no_model = metric_definition(&pipeline(&[]), "nothing", "a", &options());
    assert_eq!(no_model.unresolved[0].part, "column");
    let union = one(
        "SELECT amount AS n FROM proj.raw.orders UNION ALL SELECT amount FROM proj.raw.refunds",
        "n",
    );
    assert!(union.unresolved.iter().any(|u| u.reason == "set_operation"));
    assert!(union.measure.is_some());
}

#[test]
fn a_copied_column_names_the_upstream_column() {
    let p = pipeline(&[
        (
            "stg",
            "SELECT customer_id, SUM(amount) AS total FROM proj.raw.orders WHERE status = 'a' GROUP BY customer_id",
        ),
        (
            "copy",
            "WITH base AS (SELECT customer_id, total FROM proj.core.stg) SELECT customer_id, total FROM base WHERE total > 10",
        ),
        ("scaled", "SELECT total * 100 AS pct FROM proj.core.stg"),
    ]);
    let stg = metric_definition(&p, "stg", "total", &options());
    assert!(stg.passthrough_of.is_none());
    let copy = metric_definition(&p, "copy", "total", &options());
    assert_eq!(
        copy.passthrough_of,
        Some(ColumnRef {
            model: "proj.core.stg".into(),
            column: "total".into()
        })
    );
    // What the value is comes from upstream; the rows include this model's own filter too.
    assert_eq!(count(&copy), Some((&AggregateFunction::Sum, false)));
    assert_eq!(copy.row_scope.len(), 2, "{copy:#?}");
    assert_eq!(copy.grain, stg.grain);
    let scaled = metric_definition(&p, "scaled", "pct", &options());
    assert!(scaled.passthrough_of.is_none());
    assert_eq!(scaled.scale.multiplier, "100");
    assert_eq!(count(&scaled), Some((&AggregateFunction::Sum, false)));
}

#[test]
fn ratio_sides_carry_the_scope_of_the_select_that_computes_them() {
    let p = pipeline(&[(
        "rate",
        "WITH o AS (SELECT customer_id, COUNT(*) AS orders FROM proj.raw.orders WHERE status = 'a' GROUP BY customer_id), \
              r AS (SELECT order_id AS customer_id, COUNTIF(reason = 'late') AS late FROM proj.raw.refunds GROUP BY order_id) \
         SELECT o.customer_id, SAFE_DIVIDE(r.late, o.orders) AS late_rate FROM o LEFT JOIN r USING (customer_id)",
    )]);
    let d = metric_definition(&p, "rate", "late_rate", &options());
    let ratio = d.ratio.as_ref().expect("ratio");
    let num_scope: Vec<&str> = ratio
        .numerator
        .row_scope
        .iter()
        .map(|p| p.predicate.as_str())
        .collect();
    let den_scope: Vec<&str> = ratio
        .denominator
        .row_scope
        .iter()
        .map(|p| p.predicate.as_str())
        .collect();
    assert!(num_scope.is_empty(), "{num_scope:?}");
    assert_eq!(den_scope, vec!["col:proj.raw.orders.status = 'a'"]);
    assert_eq!(
        pred(&ratio.numerator),
        "col:proj.raw.refunds.reason = 'late'"
    );
    assert_eq!(
        ratio.numerator.grain,
        MetricGrain::Keys(vec!["col:proj.raw.refunds.order_id".into()])
    );
    assert_eq!(
        ratio.denominator.grain,
        MetricGrain::Keys(vec!["col:proj.raw.orders.customer_id".into()])
    );
}

#[test]
fn definitions_are_sorted_and_independent_of_model_order() {
    let models = [
        (
            "b_totals",
            "SELECT customer_id, SUM(amount) AS total FROM proj.core.a_stg GROUP BY customer_id",
        ),
        (
            "a_stg",
            "SELECT customer_id, amount FROM proj.raw.orders WHERE status = 'a'",
        ),
        (
            "c_rate",
            "SELECT SAFE_DIVIDE(SUM(amount), COUNT(*)) AS rate FROM proj.core.a_stg",
        ),
    ];
    let mut reversed = models;
    reversed.reverse();
    let one = metric_definitions(&pipeline(&models), &options());
    let two = metric_definitions(&pipeline(&reversed), &options());
    let again = metric_definitions(&pipeline(&models), &options());
    let json = |d: &[MetricDefinition]| serde_json::to_string(d).unwrap();
    assert_eq!(json(&one), json(&two));
    assert_eq!(json(&one), json(&again));
    let names: Vec<(String, String)> = one
        .iter()
        .map(|d| (d.model.clone(), d.column.clone()))
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    assert_eq!(names.len(), 5);
}

#[test]
fn the_json_form_round_trips() {
    let d = grouped("ROUND(100 * SAFE_DIVIDE(SUM(amount), COUNT(*)), 1)");
    let text = serde_json::to_string(&d).unwrap();
    let back: MetricDefinition = serde_json::from_str(&text).unwrap();
    assert_eq!(back, d);
    assert!(text.contains("\"function\":\"sum\""));
    let other = grouped("STRING_AGG(status)");
    assert_eq!(
        serde_json::to_value(&other.aggregate).unwrap()["function"],
        serde_json::json!({"other": "STRING_AGG"})
    );
}

const ORDERS_AND_REFUNDS: &str = "\
SELECT customer_id, SUM(amount) AS net FROM proj.raw.orders WHERE status = 'paid' GROUP BY customer_id
UNION ALL BY NAME
SELECT AVG(amount) AS Net, order_id AS CUSTOMER_ID FROM proj.raw.refunds WHERE reason = 'late' GROUP BY order_id";

fn filters(d: &MetricDefinition) -> Vec<&str> {
    d.row_scope.iter().map(|p| p.predicate.as_str()).collect()
}

fn expression(d: &MetricDefinition) -> &str {
    d.measure.as_ref().map_or("", |m| m.expression.as_str())
}

fn assert_orders_then_refunds(found: &[MetricDefinition]) {
    assert_eq!(found.len(), 2, "{found:#?}");
    let (orders, refunds) = (&found[0], &found[1]);
    assert_eq!(count(orders), Some((&AggregateFunction::Sum, false)));
    assert_eq!(expression(orders), "col:proj.raw.orders.amount");
    assert_eq!(filters(orders), ["col:proj.raw.orders.status = 'paid'"]);
    assert_eq!(
        orders.grain,
        MetricGrain::Keys(vec!["col:proj.raw.orders.customer_id".into()])
    );
    assert_eq!(count(refunds), Some((&AggregateFunction::Avg, false)));
    assert_eq!(expression(refunds), "col:proj.raw.refunds.amount");
    assert_eq!(filters(refunds), ["col:proj.raw.refunds.reason = 'late'"]);
    assert_eq!(
        refunds.grain,
        MetricGrain::Keys(vec!["col:proj.raw.refunds.order_id".into()])
    );
    assert!(found.iter().all(|d| d.unresolved.is_empty()), "{found:#?}");
}

#[test]
fn a_union_by_name_column_reads_like_a_positional_one() {
    let d = one(ORDERS_AND_REFUNDS, "net");
    assert_eq!(
        expression(&d),
        "union(agg:AVG(col:proj.raw.refunds.amount)|agg:SUM(col:proj.raw.orders.amount))",
        "{d:#?}"
    );
    assert!(d.unresolved.iter().any(|u| u.reason == "set_operation"));
}

#[test]
fn each_union_branch_has_its_own_definition() {
    let p = pipeline(&[
        ("top", ORDERS_AND_REFUNDS),
        (
            "wrapped",
            &format!("WITH u AS ({ORDERS_AND_REFUNDS}) SELECT customer_id, net FROM u"),
        ),
        (
            "star",
            &format!("WITH u AS ({ORDERS_AND_REFUNDS}) SELECT * FROM u"),
        ),
        (
            "nested",
            &format!("SELECT x.net AS value FROM (SELECT net FROM ({ORDERS_AND_REFUNDS})) AS x"),
        ),
        ("down", "SELECT net FROM proj.core.top"),
    ]);
    for (model, column) in [
        ("top", "net"),
        ("wrapped", "net"),
        ("star", "NET"),
        ("nested", "value"),
        ("down", "net"),
    ] {
        let found = union_branch_metric_definitions(&p, model, column, &options());
        assert_orders_then_refunds(&found);
        assert!(found.iter().all(|d| d.column == column), "{found:#?}");
    }
}

#[test]
fn filters_and_scales_over_a_union_apply_to_every_branch() {
    let p = pipeline(&[(
        "m",
        "WITH u AS (
           SELECT id, amount FROM proj.raw.orders
           UNION ALL
           (SELECT refund_id, amount FROM proj.raw.refunds
            UNION ALL
            SELECT order_id, amount FROM proj.raw.refunds WHERE reason = 'late')
         )
         SELECT amount * 100 AS cents FROM u WHERE id > 0",
    )]);
    let found = union_branch_metric_definitions(&p, "m", "cents", &options());
    assert_eq!(found.len(), 3, "{found:#?}");
    assert!(found.iter().all(|d| d.scale.multiplier == "100"));
    assert_eq!(expression(&found[0]), "col:proj.raw.orders.amount");
    assert_eq!(expression(&found[1]), "col:proj.raw.refunds.amount");
    assert_eq!(filters(&found[0]), ["col:proj.raw.orders.id > 0"]);
    assert_eq!(filters(&found[1]), ["col:proj.raw.refunds.refund_id > 0"]);
    assert_eq!(
        filters(&found[2]),
        [
            "col:proj.raw.refunds.order_id > 0",
            "col:proj.raw.refunds.reason = 'late'"
        ]
    );
}

#[test]
fn a_branch_that_lacks_the_column_is_null() {
    let p = pipeline(&[(
        "m",
        "WITH u AS (
           SELECT id, amount FROM proj.raw.orders
           FULL UNION ALL BY NAME
           SELECT refund_id AS id, reason FROM proj.raw.refunds WHERE amount > 0
         )
         SELECT reason FROM u",
    )]);
    let found = union_branch_metric_definitions(&p, "m", "reason", &options());
    assert_eq!(found.len(), 2, "{found:#?}");
    assert_eq!(expression(&found[0]), "NULL");
    assert!(found[0].location.is_none() && filters(&found[0]).is_empty());
    assert_eq!(expression(&found[1]), "col:proj.raw.refunds.reason");
    assert_eq!(filters(&found[1]), ["col:proj.raw.refunds.amount > 0"]);
}

#[test]
fn a_column_without_union_branches_has_its_one_definition() {
    let p = pipeline(&[
        ("plain", "SELECT SUM(amount) AS n FROM proj.raw.orders"),
        (
            "rejected",
            "SELECT id, amount FROM proj.raw.orders UNION ALL BY NAME SELECT refund_id AS id FROM proj.raw.refunds",
        ),
        (
            "except_",
            "SELECT amount FROM proj.raw.orders EXCEPT DISTINCT SELECT amount FROM proj.raw.refunds",
        ),
        (
            "summed",
            "WITH u AS (SELECT amount FROM proj.raw.orders UNION ALL SELECT amount FROM proj.raw.refunds)
             SELECT SUM(amount) AS n FROM u",
        ),
    ]);
    for (model, column) in [
        ("plain", "n"),
        ("plain", "missing"),
        ("rejected", "amount"),
        ("except_", "amount"),
        ("summed", "n"),
        ("no_model", "n"),
    ] {
        assert_eq!(
            union_branch_metric_definitions(&p, model, column, &options()),
            [metric_definition(&p, model, column, &options())],
            "{model}.{column}"
        );
    }
    let rejected = metric_definition(&p, "rejected", "amount", &options());
    assert!(
        rejected
            .unresolved
            .iter()
            .any(|u| u.reason == "by_name_set_operation"),
        "{rejected:#?}"
    );
}

const RENAMED_ORDERS: (&str, &str) = (
    "stg",
    "SELECT id, customer_id, order_date AS ts, amount AS amt, status AS state FROM proj.raw.orders",
);

/// `m.<column>` of the two projects, which differ only in writing `SELECT *` or naming the columns:
/// both must report `expected` as row filters, from the same models, with the same joins and gaps.
fn star_and_named(
    star: &[(&str, &str)],
    named: &[(&str, &str)],
    column: &str,
    expected: &[&str],
) -> (MetricDefinition, MetricDefinition) {
    let read = |models: &[(&str, &str)]| {
        let mut all = vec![RENAMED_ORDERS];
        all.extend_from_slice(models);
        metric_definition(&pipeline(&all), "m", column, &options())
    };
    let (star, named) = (read(star), read(named));
    let rows = |d: &MetricDefinition| {
        let scope: Vec<_> = d
            .row_scope
            .iter()
            .map(|p| (p.predicate.clone(), p.origin, p.origin_model.clone()))
            .collect();
        let joins: Vec<_> = d
            .fanout_risk
            .iter()
            .map(|f| (f.join.clone(), f.reason.clone(), f.origin_model.clone()))
            .collect();
        (scope, joins, d.unresolved.clone())
    };
    assert_eq!(filters(&star), expected, "{star:#?}");
    assert_eq!(rows(&star), rows(&named), "{star:#?}\n{named:#?}");
    (star, named)
}

#[test]
fn a_filter_on_a_select_star_under_an_aggregate_is_in_the_row_scope() {
    const TOTAL: &str = "SELECT ts, SUM(amt) AS turnover FROM";
    let kept = ["col:proj.raw.orders.status != 'test'"];
    let columns = "SELECT ts, amt FROM proj.core.stg WHERE state != 'test'";
    let stars = [
        "SELECT * FROM proj.core.stg WHERE state != 'test'",
        "SELECT s.* FROM proj.core.stg AS s WHERE s.state != 'test'",
        "SELECT * EXCEPT (id, state) FROM proj.core.stg WHERE state != 'test'",
    ];
    for star in stars {
        let cte = |base: &str| format!("WITH base AS ({base}) {TOTAL} base GROUP BY ts");
        let subquery = |base: &str| format!("{TOTAL} ({base}) GROUP BY ts");
        for wrap in [cte, subquery] {
            let (a, b) = (wrap(star), wrap(columns));
            let (a, b) = star_and_named(&[("m", &a)], &[("m", &b)], "turnover", &kept);
            assert!(a.semantic_eq(&b), "{star}: {a:#?}\n{b:#?}");
        }
    }
    let replaced = "WITH base AS (SELECT * REPLACE (amt * 2 AS amt) FROM proj.core.stg
                     WHERE state != 'test') SELECT ts, SUM(amt) AS turnover FROM base GROUP BY ts";
    let doubled = "WITH base AS (SELECT ts, amt * 2 AS amt FROM proj.core.stg
                    WHERE state != 'test') SELECT ts, SUM(amt) AS turnover FROM base GROUP BY ts";
    let (a, b) = star_and_named(&[("m", replaced)], &[("m", doubled)], "turnover", &kept);
    assert!(a.semantic_eq(&b), "{a:#?}\n{b:#?}");
}

#[test]
fn a_filter_of_an_upstream_select_star_model_is_in_the_row_scope() {
    let m = (
        "m",
        "SELECT ts, SUM(amt) AS turnover FROM proj.core.g GROUP BY ts",
    );
    let (a, b) = star_and_named(
        &[
            ("f", "SELECT * FROM proj.core.stg WHERE state != 'test'"),
            ("g", "SELECT * FROM proj.core.f WHERE id > 0"),
            m,
        ],
        &[
            (
                "f",
                "SELECT id, ts, amt FROM proj.core.stg WHERE state != 'test'",
            ),
            ("g", "SELECT ts, amt FROM proj.core.f WHERE id > 0"),
            m,
        ],
        "turnover",
        &[
            "col:proj.raw.orders.id > 0",
            "col:proj.raw.orders.status != 'test'",
        ],
    );
    assert!(a.semantic_eq(&b), "{a:#?}\n{b:#?}");
}

#[test]
fn a_column_passed_through_a_filtered_select_star_keeps_the_filter() {
    // No `SELECT` names the column above the filter: the model's own query is the star.
    let kept = ["col:proj.raw.orders.status != 'test'"];
    for (star, named) in [
        (
            "SELECT * FROM proj.core.stg WHERE state != 'test'",
            "SELECT amt FROM proj.core.stg WHERE state != 'test'",
        ),
        (
            "WITH a AS (SELECT * FROM proj.core.stg) SELECT * FROM a WHERE state != 'test'",
            "WITH a AS (SELECT amt, state FROM proj.core.stg) SELECT amt FROM a WHERE state != 'test'",
        ),
        (
            "SELECT * FROM (SELECT * FROM proj.core.stg WHERE state != 'test')",
            "SELECT amt FROM (SELECT amt FROM proj.core.stg WHERE state != 'test')",
        ),
    ] {
        star_and_named(&[("m", star)], &[("m", named)], "amt", &kept);
    }
    // A table the project does not build has no `SELECT` below the star at all.
    let (a, _) = star_and_named(
        &[("m", "SELECT * FROM proj.raw.orders WHERE status != 'test'")],
        &[(
            "m",
            "SELECT amount FROM proj.raw.orders WHERE status != 'test'",
        )],
        "amount",
        &kept,
    );
    assert_eq!(expression(&a), "col:proj.raw.orders.amount");
}

#[test]
fn a_filter_after_aggregation_on_a_select_star_reads_like_the_named_one() {
    let a = (
        "a",
        "SELECT customer_id, SUM(amt) AS turnover FROM proj.core.stg GROUP BY customer_id",
    );
    let inline = "WITH a AS (SELECT customer_id, SUM(amt) AS turnover FROM proj.core.stg
                   GROUP BY customer_id)";
    let cases = [
        (
            format!("{inline} SELECT * FROM a WHERE turnover > 10"),
            format!("{inline} SELECT customer_id, turnover FROM a WHERE turnover > 10"),
            "agg:SUM(col:proj.raw.orders.amount) > 10",
        ),
        (
            "SELECT * FROM proj.core.a WHERE customer_id > 3".to_string(),
            "SELECT customer_id, turnover FROM proj.core.a WHERE customer_id > 3".to_string(),
            "col:proj.raw.orders.customer_id > 3",
        ),
    ];
    for (star, named, kept) in cases {
        let (x, y) = star_and_named(&[a, ("m", &star)], &[a, ("m", &named)], "turnover", &[kept]);
        assert!(x.semantic_eq(&y), "{star}: {x:#?}\n{y:#?}");
    }
}

#[test]
fn joins_qualify_and_limit_of_a_select_star_are_read_like_named_ones() {
    let join = "FROM proj.core.stg AS s JOIN proj.raw.customers AS c
                ON c.id = s.customer_id AND c.region = 'x'";
    let (star, _) = star_and_named(
        &[("m", &format!("SELECT s.* {join}"))],
        &[("m", &format!("SELECT s.amt {join}"))],
        "amt",
        &[
            "EXISTS_MATCH(col:proj.raw.customers.id = col:proj.raw.orders.customer_id)",
            "col:proj.raw.customers.region = 'x'",
        ],
    );
    assert_eq!(star.fanout_risk.len(), 1, "{star:#?}");

    let first = "FROM proj.core.stg WHERE TRUE
                 QUALIFY ROW_NUMBER() OVER (PARTITION BY id ORDER BY ts) = 1";
    let d = metric_definition(
        &pipeline(&[RENAMED_ORDERS, ("m", &format!("SELECT * {first}"))]),
        "m",
        "amt",
        &options(),
    );
    let named = metric_definition(
        &pipeline(&[RENAMED_ORDERS, ("m", &format!("SELECT amt {first}"))]),
        "m",
        "amt",
        &options(),
    );
    assert_eq!(filters(&d), filters(&named), "{d:#?}\n{named:#?}");
    assert_eq!(d.unresolved, named.unresolved, "{d:#?}\n{named:#?}");
    assert!(
        !d.row_scope.is_empty() || !d.unresolved.is_empty(),
        "{d:#?}"
    );

    let (star, _) = star_and_named(
        &[("m", "SELECT * FROM proj.core.stg LIMIT 10")],
        &[("m", "SELECT amt FROM proj.core.stg LIMIT 10")],
        "amt",
        &[],
    );
    assert!(
        star.unresolved
            .iter()
            .any(|u| u.reason.starts_with("limit")),
        "{star:#?}"
    );
}

#[test]
fn a_column_of_a_filtered_select_star_on_the_optional_side_of_a_join_keeps_the_filter() {
    let joined = |columns: &str| {
        format!(
            "SELECT o.amt FROM proj.raw.customers AS c LEFT JOIN
             (SELECT {columns} FROM proj.core.stg WHERE state != 'test') AS o
             ON o.customer_id = c.id"
        )
    };
    let (a, b) = (joined("*"), joined("customer_id, amt"));
    star_and_named(
        &[("m", &a)],
        &[("m", &b)],
        "amt",
        &["col:proj.raw.orders.status != 'test'"],
    );
}

#[test]
fn a_select_star_over_a_union_filters_every_branch() {
    let union = "SELECT id, amount FROM proj.raw.orders
                 UNION ALL SELECT refund_id, amount FROM proj.raw.refunds";
    for sql in [
        format!("WITH u AS ({union}) SELECT * FROM u WHERE id > 0"),
        format!("WITH u AS ({union}), k AS (SELECT * FROM u WHERE id > 0) SELECT amount FROM k"),
        format!("SELECT * FROM ({union}) WHERE id > 0"),
    ] {
        let p = pipeline(&[("m", &sql)]);
        let found = union_branch_metric_definitions(&p, "m", "amount", &options());
        assert_eq!(found.len(), 2, "{sql}: {found:#?}");
        assert_eq!(filters(&found[0]), ["col:proj.raw.orders.id > 0"], "{sql}");
        assert_eq!(
            filters(&found[1]),
            ["col:proj.raw.refunds.refund_id > 0"],
            "{sql}"
        );
        let whole = metric_definition(&p, "m", "amount", &options());
        assert!(!whole.row_scope.is_empty(), "{sql}: {whole:#?}");
        assert!(!whole.fully_resolved(), "{sql}: {whole:#?}");
    }
}
