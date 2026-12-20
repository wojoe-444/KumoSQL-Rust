use super::common::*;

use std::collections::BTreeMap;

use kumosql_analysis::metrics::*;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

fn candidate_schema() -> SourceSchema {
    schema(&[
        (
            "proj.raw.orders",
            &[
                ("id", "INT64"),
                ("customer_id", "INT64"),
                ("amount", "FLOAT64"),
                ("status", "STRING"),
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
            "proj.raw.sessions",
            &[("session_id", "INT64"), ("customer_id", "INT64")],
        ),
    ])
}

fn project(models: &[(&str, &str)]) -> Pipeline {
    let built: Vec<Model> = models
        .iter()
        .map(|(name, sql)| Model::new(Target::new("proj", "core", *name), ModelKind::Table, *sql))
        .collect();
    let sources = vec![
        Target::new("proj", "raw", "orders"),
        Target::new("proj", "raw", "refunds"),
        Target::new("proj", "raw", "sessions"),
    ];
    Pipeline::new(built, sources, candidate_schema())
}

/// Three models that compute the refund rate in three spellings, a pass-through copy of a count,
/// a model that reads two of the rates, and unrelated counts.
fn refund_project() -> Pipeline {
    project(&[
        (
            "refund_stats_a",
            "SELECT customer_id, SAFE_DIVIDE(COUNTIF(status = 'refunded'), COUNT(*)) AS refund_rate FROM proj.raw.orders GROUP BY customer_id",
        ),
        (
            "refund_stats_b",
            "SELECT customer_id, 100 * SAFE_DIVIDE(COUNTIF(status = 'refunded'), COUNT(*)) AS pct_refunded FROM proj.raw.orders GROUP BY customer_id",
        ),
        (
            "refund_stats_c",
            "SELECT customer_id, SUM(IF(status = 'refunded', 1, 0)) / COUNT(*) AS refund_pct FROM proj.raw.orders GROUP BY customer_id",
        ),
        (
            "refund_dashboard",
            "SELECT a.customer_id, a.refund_rate, b.pct_refunded FROM proj.core.refund_stats_a AS a JOIN proj.core.refund_stats_b AS b USING (customer_id)",
        ),
        (
            "refund_totals",
            "SELECT order_id, COUNT(*) AS refund_count FROM proj.raw.refunds GROUP BY order_id",
        ),
        (
            "stg_refund_totals",
            "SELECT order_id, refund_count FROM proj.core.refund_totals",
        ),
        (
            "refund_summary",
            "SELECT order_id, COUNT(*) AS refund_cnt FROM proj.raw.refunds GROUP BY order_id",
        ),
        (
            "order_stats",
            "SELECT customer_id, COUNT(*) AS order_count FROM proj.raw.orders GROUP BY customer_id",
        ),
        (
            "session_stats",
            "SELECT customer_id, COUNT(*) AS session_count FROM proj.raw.sessions GROUP BY customer_id",
        ),
    ])
}

fn key(model: &str, column: &str) -> MetricId {
    MetricId::column(format!("proj.core.{model}"), column)
}

fn has_pair(c: &MetricCandidates, a: &MetricId, b: &MetricId) -> bool {
    c.clusters
        .iter()
        .any(|cl| cl.members.contains(a) && cl.members.contains(b))
}

#[test]
fn the_three_spellings_of_a_refund_rate_form_one_cluster() {
    let p = refund_project();
    let c = metric_candidates(&p, &MetricCandidateOptions::default());
    let ids = [
        key("refund_stats_a", "refund_rate"),
        key("refund_stats_b", "pct_refunded"),
        key("refund_stats_c", "refund_pct"),
    ];
    let cluster = c
        .clusters
        .iter()
        .find(|cl| ids.iter().all(|i| cl.members.contains(i)))
        .unwrap_or_else(|| panic!("{c:#?}"));
    assert_eq!(cluster.members.len(), 3, "{cluster:#?}");
    assert_eq!(cluster.pairs.len(), 3);
    assert_eq!(cluster.label, CandidateLabel::MeaningBacked);
    assert!(cluster.id.starts_with("mc-") && cluster.id.len() == 15);
}

#[test]
fn every_pair_reports_its_signals_and_evidence() {
    let p = refund_project();
    let c = metric_candidates(&p, &MetricCandidateOptions::default());
    let (a, b) = (
        key("refund_stats_a", "refund_rate"),
        key("refund_stats_b", "pct_refunded"),
    );
    let pair = c
        .clusters
        .iter()
        .flat_map(|cl| &cl.pairs)
        .find(|pr| pr.a == a && pr.b == b)
        .unwrap_or_else(|| panic!("{c:#?}"));
    let s = &pair.signals;
    // Name: the words both names reduce to.
    assert_eq!(s.name.evidence.matched, ["ratio", "refund"]);
    assert!(s.name.evidence.shared_unit_family);
    assert_eq!(s.name.score, 1.0);
    assert_eq!(s.name.contribution, 0.4);
    // Meaning: the shared source column and the same aggregate family.
    assert!(s
        .meaning
        .evidence
        .shared_source_columns
        .contains(&"col:proj.raw.orders.status".to_string()));
    assert!(s.meaning.evidence.same_aggregate_family);
    assert_eq!(
        s.meaning.evidence.aggregate_family_a.as_deref(),
        Some("ratio")
    );
    assert!(s
        .meaning
        .evidence
        .shared_numerator_sources
        .contains(&"col:proj.raw.orders.status".to_string()));
    assert!(s
        .meaning
        .evidence
        .shared_source_tables
        .contains(&"proj.raw.orders".to_string()));
    // Consumers: the dashboard model reads both.
    assert_eq!(s.consumers.evidence.shared, ["proj.core.refund_dashboard"]);
    assert!(s.consumers.contribution > 0.0);
    // No descriptions were declared.
    assert!(!s.description.evidence.available);
    let sum = s.name.contribution
        + s.description.contribution
        + s.meaning.contribution
        + s.consumers.contribution;
    assert!((pair.score - sum).abs() < 1e-3, "{pair:#?}");
    assert_eq!(pair.label, CandidateLabel::MeaningBacked);
}

#[test]
fn pass_through_copies_never_form_clusters() {
    let p = refund_project();
    let c = metric_candidates(&p, &MetricCandidateOptions::default());
    let copy = key("stg_refund_totals", "refund_count");
    let origin = key("refund_totals", "refund_count");
    let other = key("refund_summary", "refund_cnt");
    assert!(c.clusters.iter().all(|cl| !cl.members.contains(&copy)));
    assert!(c
        .clusters
        .iter()
        .flat_map(|cl| cl.pairs.iter().chain(&c.weak_pairs))
        .all(|pr| pr.a != copy && pr.b != copy));
    // The copy is reported with its origin, and the origin is what is compared.
    let excluded = c
        .excluded_passthroughs
        .iter()
        .find(|e| e.id == copy)
        .unwrap_or_else(|| panic!("{:#?}", c.excluded_passthroughs));
    assert_eq!(excluded.origin, origin);
    assert!(excluded.origin_compared);
    assert!(has_pair(&c, &origin, &other), "{c:#?}");
    // The dashboard's copies of the two rates are excluded too.
    assert!(c
        .excluded_passthroughs
        .iter()
        .any(|e| e.id == key("refund_dashboard", "refund_rate")
            && e.origin == key("refund_stats_a", "refund_rate")));
}

#[test]
fn generic_words_alone_do_not_cluster() {
    let p = refund_project();
    let c = metric_candidates(&p, &MetricCandidateOptions::default());
    let (o, s) = (
        key("order_stats", "order_count"),
        key("session_stats", "session_count"),
    );
    assert!(!has_pair(&c, &o, &s));
    assert!(c
        .weak_pairs
        .iter()
        .all(|pr| !(pr.a == o && pr.b == s || pr.a == s && pr.b == o)));
    // And a rate does not join a count of the same subject: they say different kinds of number.
    let rate = key("refund_stats_a", "refund_rate");
    let count = key("refund_totals", "refund_count");
    assert!(!has_pair(&c, &rate, &count), "{c:#?}");
}

fn leaf(model: &str, column: &str, table: &str, source: &str) -> MetricCandidateInput {
    let mut d = MetricDefinition::new(model, column);
    d.aggregate = Some(Aggregate {
        function: AggregateFunction::Sum,
        distinct: false,
    });
    d.measure = Some(Measure {
        expression: format!("col:{table}.{source}"),
        sources: vec![format!("col:{table}.{source}")],
        location: None,
    });
    MetricCandidateInput {
        id: MetricId::column(model, column),
        name: column.to_string(),
        description: None,
        definition: d,
        consumers: Vec::new(),
    }
}

#[test]
fn a_name_only_match_is_labeled_and_ranked_below_meaning_backed() {
    let inputs = vec![
        // Same name, nothing else in common: name only.
        leaf("m.ledger", "net_revenue", "proj.raw.ledger", "net"),
        leaf("m.invoices", "net_revenue", "proj.raw.invoices", "total"),
        // Same name and the same source column: backed by meaning.
        leaf("m.a", "booked_amount", "proj.raw.orders", "amount"),
        leaf("m.b", "booked_amt", "proj.raw.orders", "amount"),
    ];
    let c = cluster_metrics(&inputs, &MetricCandidateOptions::default());
    assert_eq!(c.clusters.len(), 2, "{c:#?}");
    assert_eq!(c.clusters[0].label, CandidateLabel::MeaningBacked);
    assert_eq!(c.clusters[1].label, CandidateLabel::NameOnly);
    let name_only = &c.clusters[1];
    assert_eq!(name_only.pairs[0].label, CandidateLabel::NameOnly);
    assert_eq!(name_only.pairs[0].signals.meaning.score, 0.0);
    assert_eq!(name_only.pairs[0].signals.consumers.score, 0.0);
}

#[test]
fn name_only_clusters_rank_below_meaning_backed_ones_whatever_their_score() {
    let inputs = vec![
        leaf("m.ledger", "net_revenue", "proj.raw.ledger", "net"),
        leaf("m.invoices", "net_revenue", "proj.raw.invoices", "total"),
        leaf("m.a", "refund_total", "proj.raw.orders", "amount"),
        leaf("m.b", "refund_sum", "proj.raw.orders", "amount"),
    ];
    let opts = MetricCandidateOptions {
        weights: SignalWeights {
            name: 1.0,
            description: 0.0,
            meaning: 0.01,
            consumers: 0.0,
        },
        ..MetricCandidateOptions::default()
    };
    let c = cluster_metrics(&inputs, &opts);
    assert_eq!(c.clusters.len(), 2, "{c:#?}");
    assert_eq!(c.clusters[0].label, CandidateLabel::MeaningBacked);
    assert_eq!(c.clusters[1].label, CandidateLabel::NameOnly);
    assert!(c.clusters[0].score < c.clusters[1].score, "{c:#?}");
}

#[test]
fn abbreviations_and_thresholds_are_options() {
    let inputs = vec![
        leaf("m.a", "net_rev", "proj.raw.ledger", "net"),
        leaf("m.b", "net_revenue", "proj.raw.invoices", "total"),
    ];
    let none = cluster_metrics(&inputs, &MetricCandidateOptions::default());
    assert!(none.clusters.is_empty(), "{none:#?}");
    let mut opts = MetricCandidateOptions::default();
    opts.abbreviations.insert("rev".into(), "revenue".into());
    let some = cluster_metrics(&inputs, &opts);
    assert_eq!(some.clusters.len(), 1, "{some:#?}");
    assert_eq!(
        some.clusters[0].pairs[0].signals.name.evidence.matched,
        ["net", "revenue"]
    );
    // A higher pair threshold removes the name-only pair again.
    opts.pair_threshold = 0.6;
    opts.split_threshold = 0.6;
    assert!(cluster_metrics(&inputs, &opts).clusters.is_empty());
    // An extra entry for a built-in key replaces it.
    let inputs = vec![
        leaf("m.a", "cust_total", "proj.raw.a", "x"),
        leaf("m.b", "client_total", "proj.raw.b", "y"),
    ];
    assert!(cluster_metrics(&inputs, &MetricCandidateOptions::default())
        .clusters
        .is_empty());
    let mut opts = MetricCandidateOptions::default();
    opts.abbreviations.insert("cust".into(), "client".into());
    assert_eq!(cluster_metrics(&inputs, &opts).clusters.len(), 1);
}

#[test]
fn descriptions_and_consumers_back_a_pair_whose_names_differ() {
    let mut p = project(&[
        (
            "margin_a",
            "SELECT customer_id, SUM(amount) AS gross_margin FROM proj.raw.orders GROUP BY customer_id",
        ),
        (
            "margin_b",
            "SELECT customer_id, SUM(amount) AS profit_share FROM proj.raw.orders GROUP BY customer_id",
        ),
        (
            "board",
            "SELECT a.customer_id, a.gross_margin, b.profit_share FROM proj.core.margin_a AS a JOIN proj.core.margin_b AS b USING (customer_id)",
        ),
    ]);
    let doc = |text: &str| {
        let mut attrs = indexmap::IndexMap::new();
        attrs.insert("description".to_string(), text.to_string());
        attrs
    };
    for (model, column, text) in [
        (
            "margin_a",
            "gross_margin",
            "Share of order amount kept after refunds, per customer",
        ),
        (
            "margin_b",
            "profit_share",
            "Order amount kept after refunds per customer, as a share",
        ),
    ] {
        let mut docs = indexmap::IndexMap::new();
        docs.insert(column.to_string(), doc(text));
        p.column_docs.insert(format!("proj.core.{model}"), docs);
    }
    let c = metric_candidates(&p, &MetricCandidateOptions::default());
    let a = key("margin_a", "gross_margin");
    let b = key("margin_b", "profit_share");
    let pair = c
        .clusters
        .iter()
        .flat_map(|cl| &cl.pairs)
        .find(|pr| pr.a == a && pr.b == b)
        .unwrap_or_else(|| panic!("{c:#?}"));
    assert_eq!(pair.signals.name.score, 0.0);
    assert!(pair.signals.description.evidence.available);
    for word in ["amount", "customer", "refund"] {
        assert!(
            pair.signals
                .description
                .evidence
                .matched
                .contains(&word.to_string()),
            "{word}: {pair:#?}"
        );
    }
    assert!(pair.signals.description.contribution > 0.0);
    assert_eq!(pair.signals.meaning.score, 1.0);
    assert_eq!(pair.label, CandidateLabel::MeaningBacked);
}

#[test]
fn metrics_of_one_model_are_not_compared_unless_asked() {
    let p = project(&[(
        "both",
        "SELECT customer_id, COUNT(*) AS order_count, COUNT(*) AS orders_cnt FROM proj.raw.orders GROUP BY customer_id",
    )]);
    let c = metric_candidates(&p, &MetricCandidateOptions::default());
    assert!(c.clusters.is_empty());
    let opts = MetricCandidateOptions {
        compare_within_container: true,
        ..MetricCandidateOptions::default()
    };
    assert_eq!(metric_candidates(&p, &opts).clusters.len(), 1);
}

#[test]
fn selection_narrows_the_models() {
    let p = refund_project();
    let opts = MetricCandidateOptions {
        selection: MetricSelection {
            models: vec!["refund_stats_*".into()],
            ..MetricSelection::default()
        },
        ..MetricCandidateOptions::default()
    };
    let c = metric_candidates(&p, &opts);
    assert_eq!(c.stats.inputs, 3, "{:#?}", c.stats);
    assert_eq!(c.clusters.len(), 1);
    let none = MetricCandidateOptions {
        selection: MetricSelection {
            tags: vec!["nothing".into()],
            ..MetricSelection::default()
        },
        ..MetricCandidateOptions::default()
    };
    assert_eq!(metric_candidates(&p, &none).stats.inputs, 0);
}

#[test]
fn output_is_byte_identical_across_runs_and_input_orders() {
    let p = refund_project();
    let opts = MetricCandidateOptions::default();
    let first = serde_json::to_string(&metric_candidates(&p, &opts)).unwrap();
    assert_eq!(
        first,
        serde_json::to_string(&metric_candidates(&p, &opts)).unwrap()
    );
    // The same pipeline built from the models in the opposite order.
    let mut reversed = refund_project();
    let models: Vec<_> = reversed.models.values().cloned().collect();
    reversed.models.clear();
    for m in models.into_iter().rev() {
        reversed.models.insert(m.target.key(), m);
    }
    reversed.invalidate();
    assert_eq!(
        first,
        serde_json::to_string(&metric_candidates(&reversed, &opts)).unwrap()
    );

    // And cluster_metrics over shuffled inputs.
    let mut inputs: Vec<MetricCandidateInput> = (0..30)
        .map(|i| {
            leaf(
                &format!("m.t{}", i % 7),
                &format!("refund_rate_{}", i % 3),
                &format!("proj.raw.t{}", i % 4),
                "x",
            )
        })
        .collect();
    let a = serde_json::to_string(&cluster_metrics(&inputs, &opts)).unwrap();
    inputs.reverse();
    inputs.rotate_left(7);
    let b = serde_json::to_string(&cluster_metrics(&inputs, &opts)).unwrap();
    assert_eq!(a, b);
}

/// A word of letters only that is different for every `i` (digits would split into a shared word).
fn alpha(mut i: usize) -> String {
    let mut s = String::from("q");
    loop {
        s.push((b'a' + (i % 26) as u8) as char);
        i /= 26;
        if i == 0 {
            return s;
        }
    }
}

#[test]
fn blocking_keeps_the_number_of_compared_pairs_far_below_all_pairs() {
    let n = 300;
    let inputs: Vec<MetricCandidateInput> = (0..n)
        .map(|i| {
            leaf(
                &format!("m.model{}", i % 75),
                &format!("metric_{}", alpha(i)),
                &format!("proj.raw.table{}", i % 60),
                &format!("col{}", i % 9),
            )
        })
        .collect();
    let c = cluster_metrics(&inputs, &MetricCandidateOptions::default());
    let all_pairs = n * (n - 1) / 2;
    assert_eq!(c.stats.compared_metrics, n);
    assert!(c.stats.compared_pairs > 0);
    assert!(
        c.stats.compared_pairs * 20 < all_pairs,
        "{} of {all_pairs}",
        c.stats.compared_pairs
    );
    // Metrics with unrelated names and sources do not cluster.
    assert!(c.clusters.is_empty());
}

#[test]
fn oversized_blocks_are_reported_not_silently_skipped() {
    let inputs: Vec<MetricCandidateInput> = (0..30)
        .map(|i| {
            leaf(
                &format!("m.model{i}"),
                &format!("metric_{}", alpha(i)),
                "proj.raw.big",
                "x",
            )
        })
        .collect();
    let opts = MetricCandidateOptions {
        max_block_size: 10,
        ..MetricCandidateOptions::default()
    };
    let c = cluster_metrics(&inputs, &opts);
    assert_eq!(c.stats.compared_pairs, 0);
    assert_eq!(c.stats.oversized_blocks.len(), 1);
    assert_eq!(c.stats.oversized_blocks[0].key, "table:proj.raw.big");
    assert_eq!(c.stats.oversized_blocks[0].size, 30);
}

#[test]
fn weak_links_split_a_group_and_the_dropped_pair_is_reported() {
    // a~b and b~c are strong (same name, same source); c~d is an exact-name-only link (score 0.40)
    // that passes pair_threshold but falls below split_threshold (0.50), so it must not chain d
    // into the group.
    let mut a = leaf("m.a", "refund_total", "proj.raw.refunds", "amount");
    let mut b = leaf("m.b", "refund_total", "proj.raw.refunds", "amount");
    let c = leaf("m.c", "refund_total", "proj.raw.refunds", "amount");
    let d = leaf("m.d", "refund_total", "proj.raw.other", "z");
    a.consumers = vec!["x".into()];
    b.consumers = vec!["x".into()];
    let result = cluster_metrics(&[a, b, c, d], &MetricCandidateOptions::default());
    assert_eq!(result.clusters.len(), 1, "{result:#?}");
    assert_eq!(result.clusters[0].members.len(), 3);
    assert!(
        result
            .weak_pairs
            .iter()
            .any(|p| p.b == MetricId::column("m.d", "refund_total")
                && p.label == CandidateLabel::NameOnly
                && p.score == 0.40),
        "{result:#?}"
    );
}

#[test]
fn default_weights_separate_name_only_noise_from_meaning_backed_pairs() {
    let w = SignalWeights::default();
    assert!(w.name < DEFAULT_SPLIT_THRESHOLD);
    assert_eq!(w.name, DEFAULT_PAIR_THRESHOLD);
    assert!((w.name + w.description + w.meaning + w.consumers - 1.0).abs() < 1e-9);

    // Near-name-only pair with zero confirming signals is dropped below pair_threshold.
    let near_a = leaf("m.a", "refund_total", "proj.raw.orders", "amount");
    let near_b = leaf("m.b", "refund_total_daily", "proj.raw.invoices", "fee");
    let near = cluster_metrics(&[near_a, near_b], &MetricCandidateOptions::default());
    assert!(near.clusters.is_empty(), "{near:#?}");
    assert!(near.weak_pairs.is_empty(), "{near:#?}");

    // Meaning-backed pairs with closely related names stay strongly linked above split_threshold.
    let m1 = leaf("m.a", "gross_refund_rate", "proj.raw.orders", "amount");
    let m2 = leaf("m.b", "refund_rate", "proj.raw.orders", "amount");
    let m3 = leaf("m.c", "refund_rate", "proj.raw.orders", "amount");
    let noise = leaf("m.d", "refund_rate", "proj.raw.unrelated", "other");
    let res = cluster_metrics(&[m1, m2, m3, noise], &MetricCandidateOptions::default());
    assert_eq!(res.clusters.len(), 1, "{res:#?}");
    assert_eq!(res.clusters[0].members.len(), 3, "{res:#?}");
    assert!(res.clusters[0]
        .members
        .iter()
        .all(|m| m != &MetricId::column("m.d", "refund_rate")));
    let related = res.clusters[0]
        .pairs
        .iter()
        .find(|p| p.a == MetricId::column("m.a", "gross_refund_rate"))
        .expect("gross_refund_rate pair stays in cluster");
    assert_eq!(related.label, CandidateLabel::MeaningBacked);
    assert!(
        related.score >= DEFAULT_SPLIT_THRESHOLD,
        "score={}",
        related.score
    );
    assert!(
        res.weak_pairs
            .iter()
            .any(|p| p.b == MetricId::column("m.d", "refund_rate")),
        "{res:#?}"
    );
}

#[test]
fn external_metrics_cluster_with_warehouse_columns() {
    let mut external = leaf("ignored", "Refund Rate", "proj.raw.orders", "status");
    external.id = MetricId::External {
        asset: "board.twbx".into(),
        container: "Orders".into(),
        field: "Refund Rate".into(),
    };
    external.consumers = vec!["dashboard:refunds".into()];
    let mut warehouse = leaf(
        "proj.core.refunds",
        "pct_refunded",
        "proj.raw.orders",
        "status",
    );
    warehouse.consumers = vec!["dashboard:refunds".into()];
    let c = cluster_metrics(&[external, warehouse], &MetricCandidateOptions::default());
    assert_eq!(c.clusters.len(), 1, "{c:#?}");
    assert_eq!(c.clusters[0].label, CandidateLabel::MeaningBacked);
    assert_eq!(
        c.clusters[0].pairs[0].signals.consumers.evidence.shared,
        ["dashboard:refunds"]
    );
    let json = serde_json::to_value(&c.clusters[0].members).unwrap();
    assert_eq!(json[0]["kind"], "column");
    assert_eq!(json[1]["kind"], "external");
}

#[test]
fn invalid_options_are_reported_and_never_panic() {
    let bad = MetricCandidateOptions {
        pair_threshold: f64::NAN,
        ..MetricCandidateOptions::default()
    };
    assert!(bad.validate().is_err());
    let inputs = vec![leaf("m.a", "net_revenue", "proj.raw.a", "x")];
    assert!(cluster_metrics(&inputs, &bad).clusters.is_empty());
    let split_low = MetricCandidateOptions {
        pair_threshold: 0.6,
        split_threshold: 0.4,
        ..MetricCandidateOptions::default()
    };
    assert!(split_low.validate().is_err());
    let mut odd = MetricCandidateOptions::default();
    odd.abbreviations.insert("two words".into(), "x".into());
    assert!(odd.validate().is_err());
    let _: BTreeMap<String, String> = odd.abbreviations;
}
