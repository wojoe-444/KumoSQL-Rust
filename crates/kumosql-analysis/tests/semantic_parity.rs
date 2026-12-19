//! Semantic information parity: allowed derivations, real breaks and adversarial pairs.

use kumosql_analysis::semantic_parity::{
    check_parity, BreakKind, ColumnStatus, ParityOptions, ParityReport, Verdict,
};

fn opts() -> ParityOptions {
    ParityOptions {
        prove: false,
        ..ParityOptions::default()
    }
}

fn run(legacy: &str, candidate: &str) -> ParityReport {
    run_with(legacy, candidate, &opts())
}

fn run_with(legacy: &str, candidate: &str, options: &ParityOptions) -> ParityReport {
    let report = check_parity(legacy, candidate, options);
    // Diagnostics never quote literals.
    for b in &report.breaks {
        assert!(!b.reason.contains('\''), "literal in a break: {}", b.reason);
    }
    for c in &report.columns {
        assert!(
            !c.reason.contains('\''),
            "literal in a reason: {}",
            c.reason
        );
    }
    assert!(!report.reason.contains('\''));
    report
}

fn column<'a>(
    r: &'a ParityReport,
    name: &str,
) -> &'a kumosql_analysis::semantic_parity::ColumnParity {
    r.columns
        .iter()
        .find(|c| c.column == name)
        .unwrap_or_else(|| panic!("no column {name} in {r:#?}"))
}

fn derivation(r: &ParityReport, name: &str) -> String {
    column(r, name).derivation.clone().unwrap_or_default()
}

fn has_break(r: &ParityReport, kind: BreakKind) -> bool {
    r.breaks.iter().any(|b| b.kind == kind)
}

#[test]
fn renames_and_casts() {
    let r = run(
        "SELECT o.order_id AS id, CAST(o.sales AS STRING) AS sales_text, o.region FROM orders AS o",
        "SELECT order_id, sales AS amount, region FROM orders",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(column(&r, "id").status, ColumnStatus::Direct);
    assert_eq!(derivation(&r, "id"), "order_id");
    assert_eq!(column(&r, "sales_text").status, ColumnStatus::Derived);
    assert_eq!(derivation(&r, "sales_text"), "CAST(amount AS STRING)");
    let v = r.derivation_sql.as_deref().unwrap();
    assert!(v.contains("FROM `candidate`"), "{v}");
    let rec = r.reconciliation_sql.as_deref().unwrap();
    assert!(
        rec.contains("FROM `legacy`") && rec.contains("kumo_row"),
        "{rec}"
    );
}

#[test]
fn filtered_atomic_measures_roll_up_from_a_finer_grain() {
    let r = run(
        "SELECT region, SUM(CASE WHEN channel = 'WEB' THEN sales ELSE 0 END) AS web_sales, \
         SUM(IF(channel = 'STORE', sales, NULL)) AS store_sales, COUNTIF(channel = 'WEB') AS web_orders \
         FROM orders GROUP BY region",
        "SELECT region, channel, order_date, SUM(sales) AS sales, COUNT(*) AS n \
         FROM orders GROUP BY region, channel, order_date",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(
        derivation(&r, "web_sales"),
        "SUM(CASE WHEN channel = 'WEB' THEN sales ELSE 0 END)"
    );
    assert_eq!(
        derivation(&r, "store_sales"),
        "SUM(CASE WHEN channel = 'STORE' THEN sales END)"
    );
    assert_eq!(
        derivation(&r, "web_orders"),
        "SUM(CASE WHEN channel = 'WEB' THEN n ELSE 0 END)"
    );
    let v = r.derivation_sql.as_deref().unwrap();
    assert!(v.ends_with("GROUP BY region"), "{v}");
    let rec = r.reconciliation_sql.as_deref().unwrap();
    assert!(
        rec.contains("web_sales_mismatches") && rec.contains("kumo_key"),
        "{rec}"
    );
}

#[test]
fn ratios_are_recomputed_from_additive_parts() {
    let r = run(
        "SELECT region, SAFE_DIVIDE(SUM(margin), SUM(revenue)) AS margin_pct FROM orders GROUP BY region",
        "SELECT region, order_date, SUM(margin) AS margin, SUM(revenue) AS revenue \
         FROM orders GROUP BY region, order_date",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(column(&r, "margin_pct").status, ColumnStatus::Derived);
    assert_eq!(
        derivation(&r, "margin_pct"),
        "SAFE_DIVIDE(SUM(margin), SUM(revenue))"
    );
}

#[test]
fn ratio_in_an_outer_projection_over_an_aggregate() {
    let r = run(
        "SELECT region, m / r AS margin_pct FROM \
         (SELECT region, SUM(margin) AS m, SUM(revenue) AS r FROM orders GROUP BY region)",
        "SELECT region, channel, SUM(margin) AS margin, SUM(revenue) AS revenue \
         FROM orders GROUP BY region, channel",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(derivation(&r, "margin_pct"), "SUM(margin) / SUM(revenue)");
}

#[test]
fn one_hot_flags_from_a_categorical() {
    let r = run(
        "SELECT order_id, CASE WHEN channel = 'WEB' THEN 1 ELSE 0 END AS is_web FROM orders",
        "SELECT order_id, channel FROM orders",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(
        derivation(&r, "is_web"),
        "CASE WHEN channel = 'WEB' THEN 1 ELSE 0 END"
    );
    // Aggregated: a flag per customer from a candidate that kept the channel.
    let r = run(
        "SELECT customer_id, MAX(CASE WHEN channel = 'WEB' THEN 1 ELSE 0 END) AS has_web \
         FROM orders GROUP BY customer_id",
        "SELECT customer_id, channel, SUM(sales) AS sales FROM orders GROUP BY customer_id, channel",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(
        derivation(&r, "has_web"),
        "MAX(CASE WHEN channel = 'WEB' THEN 1 ELSE 0 END)"
    );
}

#[test]
fn stacked_candidate_is_sliced_by_its_family_column() {
    let r = run(
        "SELECT channel, SUM(sales) AS sales FROM orders GROUP BY channel",
        "SELECT 'by_region' AS grain, region, NULL AS channel, SUM(sales) AS sales \
         FROM orders GROUP BY region \
         UNION ALL \
         SELECT 'by_channel', NULL, channel, SUM(sales) FROM orders GROUP BY channel",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    let slice = r.candidate_slice.as_ref().unwrap();
    assert_eq!(
        (slice.column.as_str(), slice.branch, slice.branches),
        ("grain", 1, 2)
    );
    assert_eq!(column(&r, "sales").status, ColumnStatus::Direct);
    let v = r.derivation_sql.as_deref().unwrap();
    assert!(v.contains("WHERE grain = 'by_channel'"), "{v}");
}

#[test]
fn counts_extremes_and_averages_roll_up() {
    let r = run(
        "SELECT region, COUNT(*) AS orders, MAX(sales) AS biggest, AVG(sales) AS avg_sales \
         FROM orders GROUP BY region",
        "SELECT region, order_date, COUNT(*) AS n, MAX(sales) AS max_sales, SUM(sales) AS s, \
         COUNT(sales) AS c FROM orders GROUP BY region, order_date",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(derivation(&r, "orders"), "SUM(n)");
    assert_eq!(derivation(&r, "biggest"), "MAX(max_sales)");
    assert_eq!(derivation(&r, "avg_sales"), "SAFE_DIVIDE(SUM(s), SUM(c))");
}

#[test]
fn broader_row_scope_is_filtered_down() {
    let r = run(
        "SELECT region, SUM(sales) AS sales FROM orders WHERE status = 'DONE' GROUP BY region",
        "SELECT region, status, SUM(sales) AS sales FROM orders GROUP BY region, status",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    let v = r.derivation_sql.as_deref().unwrap();
    assert!(v.contains("WHERE status = 'DONE'"), "{v}");
}

#[test]
fn lost_grain_names_the_dimension() {
    let r = run(
        "SELECT region, customer_id, SUM(sales) AS sales FROM orders GROUP BY region, customer_id",
        "SELECT region, SUM(sales) AS sales FROM orders GROUP BY region",
    );
    assert_eq!(r.verdict, Verdict::Broken);
    let b = r
        .breaks
        .iter()
        .find(|b| b.kind == BreakKind::LostGrain)
        .unwrap();
    assert_eq!(b.column.as_deref(), Some("customer_id"));
    assert!(b.reason.contains("orders.customer_id"), "{}", b.reason);
    assert_eq!(column(&r, "sales").status, ColumnStatus::Broken);
    assert!(r.derivation_sql.is_none());
}

#[test]
fn count_distinct_needs_its_key_or_the_same_grain() {
    let legacy =
        "SELECT region, COUNT(DISTINCT customer_id) AS customers FROM orders GROUP BY region";
    // Finer grain without the key: does not roll up.
    let r = run(
        legacy,
        "SELECT region, order_date, COUNT(DISTINCT customer_id) AS customers \
         FROM orders GROUP BY region, order_date",
    );
    assert_eq!(r.verdict, Verdict::Broken);
    assert_eq!(
        column(&r, "customers").kind,
        Some(BreakKind::NonAdditiveMeasure)
    );
    // Same grain: read as it is.
    let r = run(
        legacy,
        "SELECT region, COUNT(DISTINCT customer_id) AS n_customers FROM orders GROUP BY region",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(column(&r, "customers").status, ColumnStatus::Direct);
    assert_eq!(derivation(&r, "customers"), "ANY_VALUE(n_customers)");
    // The key kept as a dimension: counted again.
    let r = run(
        legacy,
        "SELECT region, customer_id, SUM(sales) AS sales FROM orders GROUP BY region, customer_id",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(derivation(&r, "customers"), "COUNT(DISTINCT customer_id)");
}

#[test]
fn inner_join_shrinks_a_left_join_scope() {
    let left = "SELECT o.order_id, c.segment FROM orders AS o LEFT JOIN customers AS c ON o.customer_id = c.id";
    let inner =
        "SELECT o.order_id, c.segment FROM orders AS o JOIN customers AS c ON o.customer_id = c.id";
    let r = run(left, inner);
    assert_eq!(r.verdict, Verdict::Broken);
    assert!(has_break(&r, BreakKind::RowScopeShrinkage), "{r:#?}");
    // The other way round, a left-joined candidate that exposes the join key is filtered down.
    let r = run(
        inner,
        "SELECT o.order_id, c.id AS customer_key, c.segment FROM orders AS o \
         LEFT JOIN customers AS c ON c.id = o.customer_id",
    );
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    let v = r.derivation_sql.as_deref().unwrap();
    assert!(v.contains("customer_key IS NOT NULL"), "{v}");
}

#[test]
fn tighter_candidate_filter_shrinks_the_scope() {
    let r = run(
        "SELECT region, SUM(sales) AS sales FROM orders GROUP BY region",
        "SELECT region, SUM(sales) AS sales FROM orders WHERE sales > 0 GROUP BY region",
    );
    assert_eq!(r.verdict, Verdict::Broken);
    let b = r
        .breaks
        .iter()
        .find(|b| b.kind == BreakKind::RowScopeShrinkage)
        .unwrap();
    assert!(b.reason.contains("orders.sales"), "{}", b.reason);
}

#[test]
fn ratio_of_sums_is_not_a_sum_of_ratios() {
    // The candidate kept only a sum of row ratios.
    let r = run(
        "SELECT region, SAFE_DIVIDE(SUM(margin), SUM(revenue)) AS margin_pct FROM orders GROUP BY region",
        "SELECT region, order_date, SUM(SAFE_DIVIDE(margin, revenue)) AS ratio_sum \
         FROM orders GROUP BY region, order_date",
    );
    assert_eq!(r.verdict, Verdict::Broken);
    assert_eq!(column(&r, "margin_pct").kind, Some(BreakKind::FormulaDrift));
    // The legacy table sums row ratios; the candidate kept only the parts' sums.
    let r = run(
        "SELECT region, SUM(margin / revenue) AS ratio_sum FROM orders GROUP BY region",
        "SELECT region, order_date, SUM(margin) AS margin, SUM(revenue) AS revenue \
         FROM orders GROUP BY region, order_date",
    );
    assert_eq!(r.verdict, Verdict::Broken);
    assert_eq!(column(&r, "ratio_sum").kind, Some(BreakKind::FormulaDrift));
}

#[test]
fn a_ratio_at_a_finer_grain_does_not_roll_up() {
    let r = run(
        "SELECT region, SAFE_DIVIDE(SUM(margin), SUM(revenue)) AS margin_pct FROM orders GROUP BY region",
        "SELECT region, order_date, SAFE_DIVIDE(SUM(margin), SUM(revenue)) AS margin_pct \
         FROM orders GROUP BY region, order_date",
    );
    assert_eq!(r.verdict, Verdict::Broken);
    assert_eq!(
        column(&r, "margin_pct").kind,
        Some(BreakKind::NonAdditiveMeasure)
    );
}

#[test]
fn missing_source_and_the_column_mask() {
    let legacy = "SELECT region, SUM(sales) AS sales, MAX(discount_code) AS legacy_code \
                  FROM orders GROUP BY region";
    let candidate =
        "SELECT region, order_date, SUM(sales) AS sales FROM orders GROUP BY region, order_date";
    let r = run(legacy, candidate);
    assert_eq!(r.verdict, Verdict::Broken);
    let b = r
        .breaks
        .iter()
        .find(|b| b.kind == BreakKind::NoSource)
        .unwrap();
    assert_eq!(b.column.as_deref(), Some("legacy_code"));
    // The dead column is masked out.
    let masked = ParityOptions {
        columns: Some(vec!["SALES".into()]),
        ..opts()
    };
    let r = run_with(legacy, candidate, &masked);
    assert_eq!(r.verdict, Verdict::Derivable, "{r:#?}");
    assert_eq!(r.ignored_columns, vec!["legacy_code".to_string()]);
    assert!(!r.derivation_sql.unwrap().contains("legacy_code"));
}

#[test]
fn unreadable_shapes_are_unknown() {
    let r = run(
        "SELECT region, SUM(sales) AS sales FROM orders GROUP BY region",
        "SELECT region, SUM(sales) OVER (PARTITION BY region) AS sales FROM orders",
    );
    assert_eq!(r.verdict, Verdict::Unknown);
    assert!(r.reason.contains("window"), "{}", r.reason);
}

#[test]
fn the_prover_is_asked_when_nothing_breaks() {
    let options = ParityOptions {
        prove: true,
        ..ParityOptions::default()
    };
    let r = run_with(
        "SELECT order_id AS id, region FROM orders",
        "SELECT order_id, region AS area FROM orders",
        &options,
    );
    assert!(
        matches!(r.verdict, Verdict::Parity | Verdict::Derivable),
        "{r:#?}"
    );
    assert!(r.proof.is_some());
}
