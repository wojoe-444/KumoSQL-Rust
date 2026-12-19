//! BI calculated fields as metric definitions: parsing, resolution to warehouse columns, the
//! data-source filter row scope, what is left unresolved, and the comparison with warehouse
//! metrics. The fixtures are synthetic workbooks written by hand (tests/fixtures/bi_metrics).

use std::path::Path;

use kumosql_analysis::metrics::*;
use kumosql_assets::bi_metrics::*;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

fn asset(name: &str) -> BiAssetInput {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bi_metrics");
    BiAssetInput {
        path: format!("bi/{name}"),
        bytes: std::fs::read(path.join(name)).unwrap(),
    }
}

fn schema() -> SourceSchema {
    let mut s = SourceSchema::new();
    s.insert(
        "proj.raw.orders".to_string(),
        [
            ("order_id", "INT64"),
            ("customer_id", "INT64"),
            ("gross_amount", "FLOAT64"),
            ("net_amount", "FLOAT64"),
            ("refund_amount", "FLOAT64"),
            ("status", "STRING"),
            ("order_date", "DATE"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect(),
    );
    s
}

fn pipeline(models: &[(&str, &str)]) -> Pipeline {
    let built: Vec<Model> = models
        .iter()
        .map(|(name, sql)| Model::new(Target::new("proj", "core", *name), ModelKind::Table, *sql))
        .collect();
    Pipeline::new(built, vec![Target::new("proj", "raw", "orders")], schema())
}

fn read(p: &mut Pipeline, names: &[&str]) -> BiMetrics {
    let assets: Vec<BiAssetInput> = names.iter().map(|n| asset(n)).collect();
    bi_metrics(p, &assets, &MetricDefinitionOptions::default())
}

fn field<'a>(bi: &'a BiMetrics, asset: &str, name: &str) -> &'a BiField {
    bi.fields
        .iter()
        .find(|f| f.id.key().starts_with(&format!("external:bi/{asset}/")) && f.name == name)
        .unwrap_or_else(|| panic!("no field {name} in {asset}"))
}

/// The warehouse metrics of the pipeline and the BI fields, clustered together.
fn inputs(p: &Pipeline, bi: &BiMetrics) -> Vec<MetricCandidateInput> {
    let (mut all, _) = metric_candidate_inputs(p, &MetricCandidateOptions::default());
    all.extend(bi.candidate_inputs());
    all
}

fn definition_of<'a>(all: &'a [MetricCandidateInput], id: &MetricId) -> &'a MetricDefinition {
    &all.iter().find(|i| &i.id == id).unwrap().definition
}

fn cluster_with<'a>(c: &'a MetricCandidates, a: &MetricId, b: &MetricId) -> &'a MetricCluster {
    c.clusters
        .iter()
        .find(|c| c.members.contains(a) && c.members.contains(b))
        .unwrap_or_else(|| panic!("{} and {} are not clustered", a.key(), b.key()))
}

fn kinds(diff: &MetricDiff) -> Vec<DifferenceKind> {
    diff.differences.iter().map(|d| d.kind).collect()
}

#[test]
fn a_calculated_ratio_that_shadows_a_warehouse_column_clusters_and_differs_in_the_denominator() {
    let mut p = pipeline(&[(
        "refund_stats",
        "SELECT SAFE_DIVIDE(SUM(refund_amount), SUM(net_amount)) AS refund_rate FROM proj.raw.orders",
    )]);
    let bi = read(&mut p, &["refund_dashboard.twb"]);
    let all = inputs(&p, &bi);
    let wh = MetricId::column("proj.core.refund_stats", "refund_rate");
    let rate = field(&bi, "refund_dashboard.twb", "Refund Rate");
    let found = cluster_metrics(&all, &MetricCandidateOptions::default());
    let cluster = cluster_with(&found, &wh, &rate.id);
    assert_eq!(cluster.label, CandidateLabel::MeaningBacked);

    let diff = diff_metrics(&rate.definition, definition_of(&all, &wh));
    let ks = kinds(&diff);
    assert!(ks.contains(&DifferenceKind::RatioDenominator), "{ks:?}");
    assert!(!ks.contains(&DifferenceKind::RatioNumerator), "{ks:?}");
    // Tableau's `/` and SAFE_DIVIDE both give NULL for a zero denominator.
    assert!(!ks.contains(&DifferenceKind::ZeroDenominator), "{ks:?}");
    let denominator = diff
        .differences
        .iter()
        .find(|d| d.kind == DifferenceKind::RatioDenominator)
        .unwrap();
    let left = denominator.left.as_ref().unwrap();
    assert!(left.fragment.contains("gross_amount"), "{}", left.fragment);
    // Where the BI side is written: asset, workbook data source, field.
    let loc = left.location.as_ref().unwrap();
    assert_eq!(loc.file, "bi/refund_dashboard.twb");
    assert!(loc.line > 1);
    assert_eq!(diff.left.model, "bi/refund_dashboard.twb/Orders");
    assert_eq!(diff.left.column, "Refund Rate");
}

#[test]
fn a_plain_division_in_the_warehouse_differs_in_what_a_zero_denominator_gives() {
    let mut p = pipeline(&[(
        "refund_stats",
        "SELECT SUM(refund_amount) / SUM(gross_amount) AS refund_rate FROM proj.raw.orders",
    )]);
    let bi = read(&mut p, &["refund_dashboard.twb"]);
    let all = inputs(&p, &bi);
    let wh = MetricId::column("proj.core.refund_stats", "refund_rate");
    let rate = field(&bi, "refund_dashboard.twb", "Refund Rate");
    let diff = diff_metrics(&rate.definition, definition_of(&all, &wh));
    let ks = kinds(&diff);
    assert!(ks.contains(&DifferenceKind::ZeroDenominator), "{ks:?}");
    assert!(!ks.contains(&DifferenceKind::RatioDenominator), "{ks:?}");
    assert!(!ks.contains(&DifferenceKind::RatioNumerator), "{ks:?}");
}

#[test]
fn two_workbooks_defining_the_same_caption_differently_are_reported_together() {
    let mut p = pipeline(&[]);
    let bi = read(&mut p, &["active_a.twb", "active_b.twb"]);
    let a = field(&bi, "active_a.twb", "Active Customers");
    let b = field(&bi, "active_b.twb", "Active Customers");
    let all = inputs(&p, &bi);
    let found = cluster_metrics(&all, &MetricCandidateOptions::default());
    cluster_with(&found, &a.id, &b.id);
    let diff = diff_metrics(&a.definition, &b.definition);
    assert!(
        kinds(&diff).contains(&DifferenceKind::DistinctVsRows),
        "{:?}",
        kinds(&diff)
    );
    assert_eq!(a.definition.aggregate.as_ref().unwrap().distinct, true);
    assert_eq!(b.definition.aggregate.as_ref().unwrap().distinct, false);
}

#[test]
fn formulas_that_cannot_be_read_are_listed_with_a_reason_and_still_emitted() {
    let mut p = pipeline(&[]);
    let bi = read(&mut p, &["unparsed.twb"]);
    let reasons: Vec<(&str, &str)> = bi
        .unparsed
        .iter()
        .map(|u| (u.name.as_str(), u.reason.as_str()))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("Customer Spend", "level_of_detail_expression"),
            ("Odd Total", "unknown_function: MYSTERY"),
            ("Running Gross", "table_calculation: RUNNING_SUM"),
            ("Gross Over Target", "parameter_reference"),
        ]
    );
    for u in &bi.unparsed {
        let f = field(&bi, "unparsed.twb", &u.name);
        assert!(!f.parsed);
        assert!(f.definition.unresolved.iter().any(|x| x.reason == u.reason));
        assert!(!f.definition.fully_resolved());
        assert!(f.line.is_some());
    }
    // The readable one is not in the list, and a text dimension is not a metric.
    assert!(field(&bi, "unparsed.twb", "Gross Total").parsed);
    assert!(!bi.unparsed.iter().any(|u| u.name == "Gross Total"));
    assert_eq!(bi.assets[0].not_metrics, 1);
    // What can be told of the columns the unreadable formula reads is kept.
    let target = field(&bi, "unparsed.twb", "Gross Over Target");
    assert_eq!(
        target.definition.measure.as_ref().unwrap().sources,
        vec!["col:proj.raw.orders.gross_amount".to_string()]
    );
}

#[test]
fn a_count_written_with_sum_iif_shows_no_difference_from_countif() {
    let mut p = pipeline(&[(
        "refunded_orders",
        "SELECT COUNTIF(status = 'refunded') AS refunded_orders FROM proj.raw.orders",
    )]);
    let bi = read(&mut p, &["refund_dashboard.twb"]);
    let all = inputs(&p, &bi);
    let wh = MetricId::column("proj.core.refunded_orders", "refunded_orders");
    let orders = field(&bi, "refund_dashboard.twb", "Refunded Orders");
    let diff = diff_metrics(&orders.definition, definition_of(&all, &wh));
    // The aggregate, the measure, the condition and what no match gives are the same. All that
    // is left is the grain the workbook field does not state.
    for d in &diff.differences {
        assert_eq!(d.kind, DifferenceKind::Unresolved, "{d:?}");
        assert!(
            d.left.as_ref().unwrap().fragment.starts_with("grain"),
            "{d:?}"
        );
    }
    assert_eq!(diff.differences.len(), 1);
    // The same condition written as IF ... THEN ... END inside a SUM is a conditional sum.
    let value = field(&bi, "refund_dashboard.twb", "Refund Value");
    assert_eq!(
        value.definition.conditional.as_ref().unwrap().predicate,
        "col:proj.raw.orders.status = 'refunded'"
    );
    assert_eq!(
        value.definition.null_handling.no_match_result,
        NoMatchResult::Null
    );
}

#[test]
fn formula_forms_become_the_same_normal_forms_as_sql() {
    let mut p = pipeline(&[]);
    let bi = read(&mut p, &["refund_dashboard.twb"]);
    let pct = &field(&bi, "refund_dashboard.twb", "Refund Percent").definition;
    assert_eq!(pct.scale.multiplier, "100");
    assert_eq!(pct.scale.rounding.as_ref().unwrap().digits, 1);
    assert_eq!(
        pct.ratio.as_ref().unwrap().zero_denominator,
        ZeroDenominator::Null
    );
    let median = &field(&bi, "refund_dashboard.twb", "Typical Order").definition;
    assert_eq!(
        median.aggregate.as_ref().unwrap().function,
        AggregateFunction::Other("MEDIAN".into())
    );
    // A row-level calculation is read but is not a metric.
    let net = field(&bi, "refund_dashboard.twb", "Net Amount");
    assert!(!net.is_metric());
    assert!(net.definition.aggregate.is_none() && net.definition.ratio.is_none());
    // A year of a date is a dimension and is not a field at all.
    assert!(bi.fields.iter().all(|f| f.name != "Order Year"));
    assert_eq!(bi.assets[0].not_metrics, 1);
}

#[test]
fn data_source_filters_are_the_row_scope() {
    let mut p = pipeline(&[(
        "gross_total",
        "SELECT SUM(gross_amount) AS gross_total FROM proj.raw.orders",
    )]);
    let bi = read(&mut p, &["filtered.twb"]);
    let f = field(&bi, "filtered.twb", "Filtered Gross");
    let scope = &f.definition.row_scope;
    assert_eq!(scope.len(), 1);
    assert_eq!(
        scope[0].predicate,
        "col:proj.raw.orders.status IN ('complete', 'refunded')"
    );
    assert_eq!(scope[0].origin, PredicateOrigin::DataSourceFilter);
    // A filter that is not read is said so, not dropped.
    assert!(f
        .definition
        .unresolved
        .iter()
        .any(|u| u.part == "row_scope" && u.reason.contains("quantitative")));
    let all = inputs(&p, &bi);
    let wh = MetricId::column("proj.core.gross_total", "gross_total");
    let diff = diff_metrics(&f.definition, definition_of(&all, &wh));
    let extra = diff
        .differences
        .iter()
        .find(|d| d.kind == DifferenceKind::RowScopeExtra)
        .expect("the data source filter is a row scope the warehouse column does not have");
    assert_eq!(
        extra.left.as_ref().unwrap().clause,
        Some(PredicateOrigin::DataSourceFilter)
    );
}

#[test]
fn fields_resolve_through_the_models_a_data_source_reads() {
    let mut p = pipeline(&[
        (
            "order_facts",
            "SELECT order_id, net_amount FROM proj.raw.orders",
        ),
        (
            "refund_stats",
            "SELECT SAFE_DIVIDE(SUM(refund_amount), SUM(net_amount)) AS refund_rate FROM proj.raw.orders",
        ),
        (
            "net_total",
            "SELECT SUM(net_amount) AS net_total FROM proj.raw.orders",
        ),
    ]);
    let bi = read(&mut p, &["model_reader.twb"]);
    // A pass-through column reads as the column it copies, so the field means what the
    // warehouse's own sum means.
    let net = field(&bi, "model_reader.twb", "Net Total");
    assert_eq!(
        net.definition.measure.as_ref().unwrap().expression,
        "col:proj.raw.orders.net_amount"
    );
    assert!(
        net.definition.unresolved.is_empty(),
        "{:?}",
        net.definition.unresolved
    );
    let all = inputs(&p, &bi);
    let wh = MetricId::column("proj.core.net_total", "net_total");
    let diff = diff_metrics(&net.definition, definition_of(&all, &wh));
    assert!(
        diff.differences
            .iter()
            .all(|d| d.kind == DifferenceKind::Unresolved),
        "{:?}",
        kinds(&diff)
    );
    // An aggregate column that is aggregated again keeps its reference and says what was not
    // composed.
    let avg = field(&bi, "model_reader.twb", "Average Refund Rate");
    assert!(avg
        .definition
        .measure
        .as_ref()
        .unwrap()
        .sources
        .iter()
        .any(|s| s == "col:proj.core.refund_stats.refund_rate"));
    assert!(
        avg.definition
            .unresolved
            .iter()
            .any(|u| u.part == "column" && u.reason.contains("aggregate column")),
        "{:?}",
        avg.definition.unresolved
    );
    // The workbook reads these model columns.
    let readers = bi.readers_by_column();
    assert!(readers[&(
        "proj.core.order_facts".to_string(),
        "net_amount".to_string()
    )]
        .contains("bi/model_reader.twb"));
    assert!(readers[&(
        "proj.core.refund_stats".to_string(),
        "refund_rate".to_string()
    )]
        .contains("bi/model_reader.twb"));
}

#[test]
fn sheets_dashboards_captions_and_descriptions_are_kept() {
    let mut p = pipeline(&[]);
    let bi = read(&mut p, &["refund_dashboard.twb"]);
    let f = field(&bi, "refund_dashboard.twb", "Refund Rate");
    assert_eq!(f.name, "Refund Rate");
    assert_eq!(
        f.id,
        MetricId::External {
            asset: "bi/refund_dashboard.twb".into(),
            container: "Orders".into(),
            field: "Calc_RefundRate".into()
        }
    );
    assert_eq!(
        f.description.as_deref(),
        Some("Refunded value as a share of gross value.")
    );
    assert_eq!(f.sheets, vec!["Refunds by Day".to_string()]);
    assert_eq!(f.dashboards, vec!["Overview".to_string()]);
    assert_eq!(
        f.consumers,
        vec![
            "bi/refund_dashboard.twb".to_string(),
            "bi/refund_dashboard.twb#dashboard:Overview".to_string(),
            "bi/refund_dashboard.twb#sheet:Refunds by Day".to_string()
        ]
    );
    // The line is the field's `<column>` element.
    let text = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/bi_metrics/refund_dashboard.twb"),
    )
    .unwrap();
    let line = text
        .lines()
        .position(|l| l.contains("name='[Calc_RefundRate]'") && l.contains("<column"))
        .unwrap()
        + 1;
    assert_eq!(f.line, Some(line as u32));
    assert_eq!(f.definition.location.as_ref().unwrap().line as usize, line);
    // Not a measure of any pair of one container.
    assert_eq!(f.definition.grain, MetricGrain::Unknown(VIZ_GRAIN.into()));
}

#[test]
fn the_pipeline_is_left_as_it_was_and_the_result_is_deterministic() {
    let mut p = pipeline(&[(
        "refund_stats",
        "SELECT SAFE_DIVIDE(SUM(refund_amount), SUM(net_amount)) AS refund_rate FROM proj.raw.orders",
    )]);
    let models: Vec<String> = p.models.keys().cloned().collect();
    let sources: Vec<String> = p.sources.keys().cloned().collect();
    let tables: Vec<String> = p.source_schema.keys().cloned().collect();
    let names = [
        "refund_dashboard.twb",
        "active_a.twb",
        "unparsed.twb",
        "filtered.twb",
        "model_reader.twb",
    ];
    let first = serde_json::to_string(&read(&mut p, &names)).unwrap();
    assert_eq!(models, p.models.keys().cloned().collect::<Vec<_>>());
    assert_eq!(sources, p.sources.keys().cloned().collect::<Vec<_>>());
    assert_eq!(tables, p.source_schema.keys().cloned().collect::<Vec<_>>());
    let mut reversed = names;
    reversed.reverse();
    let mut q = pipeline(&[(
        "refund_stats",
        "SELECT SAFE_DIVIDE(SUM(refund_amount), SUM(net_amount)) AS refund_rate FROM proj.raw.orders",
    )]);
    let second = serde_json::to_string(&read(&mut q, &reversed)).unwrap();
    assert_eq!(first, second, "the order of the files does not matter");
}

#[test]
fn a_workbook_that_is_not_one_is_reported_not_dropped() {
    let mut p = pipeline(&[]);
    let bad = BiAssetInput {
        path: "bi/broken.twb".into(),
        bytes: b"<not-a-workbook/>".to_vec(),
    };
    let bi = bi_metrics(&mut p, &[bad], &MetricDefinitionOptions::default());
    assert!(bi.fields.is_empty());
    assert_eq!(bi.assets[0].path, "bi/broken.twb");
    assert!(bi.assets[0].problem.is_some());
}

#[test]
fn workbook_files_are_found_in_folders_in_sorted_order_and_nothing_else_is_read() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bi_metrics");
    let found = read_bi_assets(&[dir.clone()], Path::new("/nowhere")).unwrap();
    let names: Vec<&str> = found.iter().map(|a| a.path.as_str()).collect();
    assert!(names.windows(2).all(|w| w[0] < w[1]), "{names:?}");
    assert!(
        names.iter().all(|n| n.starts_with("bi_metrics/")),
        "{names:?}"
    );
    assert!(names.contains(&"bi_metrics/refund_dashboard.twb"));
    assert!(read_bi_assets(&[dir.join("missing")], Path::new(".")).is_err());
    assert!(read_bi_assets(&[dir.join("..").join("sales_overview.twb")], dir.as_path()).is_ok());
}
