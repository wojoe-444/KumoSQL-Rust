use super::common::*;

use std::collections::BTreeSet;

use kumosql_analysis::equivalences::{self, Equivalence};
use kumosql_analysis::metrics::*;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use serde_json::{json, Value};

fn schema_of() -> SourceSchema {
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
    ])
}

fn pipeline(models: &[(&str, &str)]) -> Pipeline {
    let built: Vec<Model> = models
        .iter()
        .map(|(name, sql)| Model::new(Target::new("proj", "core", *name), ModelKind::Table, *sql))
        .collect();
    let sources = vec![
        Target::new("proj", "raw", "orders"),
        Target::new("proj", "raw", "refunds"),
    ];
    Pipeline::new(built, sources, schema_of())
}

const GROSS: &str =
    "SELECT order_id, SUM(amount) AS refund_amount FROM proj.raw.refunds GROUP BY order_id";
const NET: &str = "SELECT order_id, SUM(amount) AS refund_amount FROM proj.raw.refunds WHERE reason != 'goodwill' GROUP BY order_id";
const COPY: &str =
    "SELECT order_id, SUM(amount) AS refund_amount FROM proj.raw.refunds GROUP BY order_id";
const PAID_A: &str = "SELECT customer_id, COUNTIF(status = 'paid') AS paid_order_count FROM proj.raw.orders GROUP BY customer_id";
const PAID_B: &str = "SELECT customer_id, SUM(IF(status = 'paid', 1, 0)) AS paid_order_count FROM proj.raw.orders GROUP BY customer_id";

/// Three refund totals (a gross one, a net one that drops goodwill refunds, a copy of the gross
/// one), two spellings of one count, and two reports reading the gross total.
fn project() -> Pipeline {
    pipeline(&[
        ("refund_total_gross", GROSS),
        ("refund_total_net", NET),
        ("refund_total_copy", COPY),
        ("paid_orders_a", PAID_A),
        ("paid_orders_b", PAID_B),
        (
            "refund_report",
            "SELECT order_id, refund_amount FROM proj.core.refund_total_gross",
        ),
        (
            "refund_check",
            "SELECT order_id, refund_amount * 2 AS doubled FROM proj.core.refund_total_gross",
        ),
    ])
}

fn options() -> MetricConsistencyOptions<'static> {
    MetricConsistencyOptions {
        as_of: Some("2026-12-19".into()),
        ..MetricConsistencyOptions::default()
    }
}

fn id(model: &str, column: &str) -> MetricId {
    MetricId::column(format!("proj.core.{model}"), column)
}

fn refund_cluster(report: &MetricConsistencyReport) -> &ConsistencyCluster {
    report
        .clusters
        .iter()
        .find(|c| {
            c.members
                .iter()
                .any(|m| m.id == id("refund_total_net", "refund_amount"))
        })
        .unwrap_or_else(|| panic!("{report:#?}"))
}

fn paid_cluster(report: &MetricConsistencyReport) -> &ConsistencyCluster {
    report
        .clusters
        .iter()
        .find(|c| {
            c.members
                .iter()
                .any(|m| m.id == id("paid_orders_a", "paid_order_count"))
        })
        .unwrap_or_else(|| panic!("{report:#?}"))
}

fn net_pair(c: &ConsistencyCluster) -> &ConsistencyPair {
    c.pairs
        .iter()
        .find(|p| p.member == id("refund_total_net", "refund_amount"))
        .unwrap_or_else(|| panic!("{c:#?}"))
}

fn ack(left: &str, right: &str, verified: Option<&str>) -> Equivalence {
    equivalences::parse(&json!({
        "left": left, "right": right,
        "columns": [["refund_amount", "refund_amount"]],
        "status": "differs",
        "explanation": "net excludes goodwill refunds",
        "evidence": "finance wiki, refund policy",
        "verified_at": verified,
    }))
    .unwrap()
}

fn gross_net_ack(verified: Option<&str>) -> Vec<Equivalence> {
    vec![ack(
        "proj.core.refund_total_gross",
        "proj.core.refund_total_net",
        verified,
    )]
}

fn document(report: &MetricConsistencyReport) -> Value {
    let mut doc = serde_json::to_value(report).unwrap();
    doc["schema"] = json!(METRIC_CONSISTENCY_SCHEMA);
    doc
}

#[test]
fn the_refund_totals_are_one_divergent_cluster_with_the_most_read_canonical() {
    let report = metric_consistency(&project(), &options());
    let cluster = refund_cluster(&report);
    assert_eq!(cluster.members.len(), 3, "{cluster:#?}");
    // The gross total is read by two models, so it is the suggested canonical member.
    assert_eq!(
        cluster.canonical.id,
        id("refund_total_gross", "refund_amount")
    );
    assert_eq!(cluster.canonical.rule, CanonicalRule::MostRead);
    assert_eq!(cluster.status, ClusterStatus::Divergent);
    // A diff of every other member against the canonical one.
    assert_eq!(cluster.pairs.len(), 2);
    let net = net_pair(cluster);
    assert_eq!(net.status, PairStatus::Divergent);
    assert_eq!(net.canonical, id("refund_total_gross", "refund_amount"));
    assert!(net.divergences.iter().any(|d| matches!(
        d.difference,
        DifferenceKind::RowScopeMissing | DifferenceKind::RowScopeExtra
    )));
    let copy = cluster
        .pairs
        .iter()
        .find(|p| p.member == id("refund_total_copy", "refund_amount"))
        .unwrap();
    assert_eq!(copy.status, PairStatus::Identical);
    assert!(copy.divergences.is_empty());
}

#[test]
fn ranking_inputs_are_shown_for_every_cluster_and_make_the_score() {
    let report = metric_consistency(&project(), &options());
    assert!(report.clusters.len() >= 2);
    for c in &report.clusters {
        let r = &c.ranking;
        assert_eq!(
            r.reach.value,
            1 + r.reach.model_readers + r.reach.external_consumers
        );
        assert_eq!(r.severity.aggregate, "max");
        assert_eq!(
            r.severity.weight,
            r.severity.level.map_or(0, severity_weight)
        );
        let expected = (f64::from(r.reach.value)
            * f64::from(r.severity.weight)
            * r.confidence.score
            * 10_000.0)
            .round()
            / 10_000.0;
        assert_eq!(r.score, expected, "{c:#?}");
        assert!(r.confidence.score > 0.0 && r.confidence.score <= 1.0);
    }
    let refund = refund_cluster(&report);
    assert_eq!(refund.ranking.reach.model_readers, 2);
    assert_eq!(refund.ranking.reach.external_consumers, 0);
    assert_eq!(refund.ranking.severity.level, Some(Severity::High));
    assert!(refund.ranking.score > 0.0);
    // Ranked best first, positions numbered from 1.
    let scores: Vec<f64> = report.clusters.iter().map(|c| c.ranking.score).collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
    let ranks: Vec<usize> = report.clusters.iter().map(|c| c.rank).collect();
    assert_eq!(ranks, (1..=ranks.len()).collect::<Vec<_>>());
    assert_eq!(refund.rank, 1);
}

#[test]
fn forms_that_mean_the_same_are_never_a_divergence_and_never_trip_the_gate() {
    let report = metric_consistency(&project(), &options());
    let paid = paid_cluster(&report);
    assert_eq!(paid.status, ClusterStatus::Consistent);
    assert_eq!(paid.ranking.severity.weight, 0);
    assert_eq!(paid.ranking.score, 0.0);
    assert!(paid.pairs.iter().all(|p| p.status == PairStatus::Identical));
    assert!(report.divergences.iter().all(|d| d.cluster != paid.id));
    // A project with only the two spellings: empty baseline, nothing trips.
    let only = pipeline(&[("paid_orders_a", PAID_A), ("paid_orders_b", PAID_B)]);
    let report = metric_consistency(&only, &options());
    assert!(report.divergences.is_empty());
    let gate = evaluate_gate(&report, &BTreeSet::new());
    assert!(!gate.tripped && gate.new_divergences.is_empty());
}

#[test]
fn the_canonical_member_ties_break_on_assertions_then_id() {
    // Nobody reads either: the one whose model declares an assertion is canonical.
    let mut p = pipeline(&[("refund_total_gross", GROSS), ("refund_total_net", NET)]);
    p.models
        .get_mut("proj.core.refund_total_net")
        .unwrap()
        .non_null = vec!["order_id".into()];
    p.invalidate();
    let report = metric_consistency(&p, &options());
    let c = refund_cluster(&report);
    assert_eq!(c.canonical.id, id("refund_total_net", "refund_amount"));
    assert_eq!(c.canonical.rule, CanonicalRule::HasAssertions);
    assert!(c.members.iter().any(|m| m.has_assertions && m.canonical));
    // Neither: the smallest id.
    let p = pipeline(&[("refund_total_gross", GROSS), ("refund_total_net", NET)]);
    let report = metric_consistency(&p, &options());
    let c = refund_cluster(&report);
    assert_eq!(c.canonical.id, id("refund_total_gross", "refund_amount"));
    assert_eq!(c.canonical.rule, CanonicalRule::IdOrder);
}

#[test]
fn an_acknowledged_pair_is_shown_with_its_rule_and_never_fails_a_gate() {
    let mut o = options();
    o.acknowledgements = gross_net_ack(Some("2026-12-01"));
    o.max_age_days = Some(90);
    let report = metric_consistency(&project(), &o);
    let c = refund_cluster(&report);
    let net = net_pair(c);
    assert_eq!(net.status, PairStatus::Acknowledged);
    let a = net.acknowledgement.as_ref().unwrap();
    assert_eq!(a.state, AckState::Fresh);
    assert_eq!(
        a.explanation.as_deref(),
        Some("net excludes goodwill refunds")
    );
    assert_eq!(a.evidence.as_deref(), Some("finance wiki, refund policy"));
    assert_eq!(a.age_days, Some(18));
    // Nothing open: the cluster is acknowledged, its severity weight 0, and the gate passes
    // against an empty baseline.
    assert_eq!(c.status, ClusterStatus::Acknowledged);
    assert_eq!(c.ranking.severity.weight, 0);
    assert!(report.acknowledgements.stale.is_empty());
    let gate = evaluate_gate(&report, &BTreeSet::new());
    assert!(!gate.tripped, "{gate:#?}");
    assert!(gate.acknowledged >= 1);
    assert_eq!(report.summary.acknowledged_divergences, gate.acknowledged);
}

#[test]
fn an_acknowledgement_in_the_other_direction_or_by_short_name_also_covers_the_pair() {
    let mut o = options();
    o.acknowledgements = vec![ack("refund_total_net", "core.refund_total_gross", None)];
    let report = metric_consistency(&project(), &o);
    let c = refund_cluster(&report);
    assert_eq!(net_pair(c).status, PairStatus::Acknowledged);
}

#[test]
fn a_stale_acknowledgement_is_reported_and_does_not_suppress() {
    for (verified, reason) in [
        (Some("2026-01-01"), "older_than_max_age"),
        (None, "no_verified_at"),
    ] {
        let mut o = options();
        o.acknowledgements = gross_net_ack(verified);
        o.max_age_days = Some(90);
        let report = metric_consistency(&project(), &o);
        let c = refund_cluster(&report);
        let net = net_pair(c);
        assert_eq!(net.status, PairStatus::StaleAcknowledgement, "{reason}");
        assert_eq!(net.acknowledgement.as_ref().unwrap().state, AckState::Stale);
        assert_eq!(c.status, ClusterStatus::Divergent);
        assert!(
            c.ranking.severity.weight > 0,
            "a stale acknowledgement still counts"
        );
        assert_eq!(report.acknowledgements.stale.len(), 1);
        assert_eq!(report.acknowledgements.stale[0].reason, reason);
        assert_eq!(report.summary.stale_acknowledgements, 1);
        // It does not protect the pair from the gate.
        let gate = evaluate_gate(&report, &BTreeSet::new());
        assert!(gate.tripped, "{reason}: {gate:#?}");
        assert!(gate
            .new_divergences
            .iter()
            .all(|d| d.status == PairStatus::StaleAcknowledgement));
    }
    // Without a maximum age the same entry never expires.
    let mut o = options();
    o.acknowledgements = gross_net_ack(Some("2020-01-01"));
    let report = metric_consistency(&project(), &o);
    assert!(report.acknowledgements.stale.is_empty());
    assert_eq!(refund_cluster(&report).status, ClusterStatus::Acknowledged);
}

#[test]
fn an_acknowledgement_of_a_column_that_no_longer_exists_is_reported() {
    let mut o = options();
    let mut gone = ack(
        "proj.core.refund_total_gross",
        "proj.core.refund_total_net",
        Some("2026-12-01"),
    );
    gone.columns = vec![(
        Some("refund_amount".into()),
        Some("refund_amount_old".into()),
    )];
    o.acknowledgements = vec![gone];
    let report = metric_consistency(&project(), &o);
    assert_eq!(
        report.acknowledgements.orphaned.len(),
        1,
        "{:#?}",
        report.acknowledgements
    );
    let orphan = &report.acknowledgements.orphaned[0];
    assert_eq!(orphan.problem, "column_not_found");
    assert!(orphan.detail.contains("refund_amount_old"), "{orphan:?}");
    assert_eq!(report.summary.orphaned_acknowledgements, 1);
    // It does not acknowledge the pair that exists.
    assert_eq!(refund_cluster(&report).status, ClusterStatus::Divergent);
    // An entry that names a table outside the project is not this project's to report.
    let mut o = options();
    o.acknowledgements = vec![ack("other.ds.a", "other.ds.b", None)];
    let report = metric_consistency(&project(), &o);
    assert!(report.acknowledgements.orphaned.is_empty());
}

#[test]
fn the_gate_fails_on_a_new_divergence_and_passes_on_a_known_one() {
    let report = metric_consistency(&project(), &options());
    // No baseline entries: the divergence is new.
    let gate = evaluate_gate(&report, &BTreeSet::new());
    assert!(gate.tripped);
    assert!(gate.new_divergences.iter().any(|d| matches!(
        d.difference,
        DifferenceKind::RowScopeMissing | DifferenceKind::RowScopeExtra
    )));
    // The same report as the baseline: nothing is new.
    let keys = baseline_keys(&document(&report)).unwrap();
    assert!(!keys.is_empty());
    let gate = evaluate_gate(&report, &keys);
    assert!(!gate.tripped, "{gate:#?}");
    assert_eq!(gate.known_divergences, report.summary.open_divergences);
    assert_eq!(gate.baseline_entries, keys.len());
    // A baseline from a smaller project: only the new member's divergence trips.
    let smaller = metric_consistency(
        &pipeline(&[("refund_total_gross", GROSS), ("refund_total_copy", COPY)]),
        &options(),
    );
    let keys = baseline_keys(&document(&smaller)).unwrap();
    let gate = evaluate_gate(&report, &keys);
    assert!(gate.tripped);
    assert!(gate.new_divergences.iter().all(|d| {
        d.a == id("refund_total_net", "refund_amount")
            || d.b == id("refund_total_net", "refund_amount")
    }));
}

#[test]
fn the_divergence_list_is_complete_whatever_is_shown() {
    let mut o = options();
    o.top = Some(1);
    let cut = metric_consistency(&project(), &o);
    let full = metric_consistency(&project(), &options());
    assert_eq!(cut.divergences, full.divergences);
    let keys = baseline_keys(&document(&cut)).unwrap();
    assert!(!evaluate_gate(&full, &keys).tripped);
}

#[test]
fn a_baseline_must_be_a_consistency_document() {
    assert!(baseline_keys(&json!({"schema": "kumosql/metric-diff/v1"})).is_err());
    assert!(baseline_keys(&json!({"schema": METRIC_CONSISTENCY_SCHEMA})).is_err());
    assert!(baseline_keys(
        &json!({"schema": METRIC_CONSISTENCY_SCHEMA, "divergences": [{"a": 1}]})
    )
    .is_err());
    assert!(
        baseline_keys(&json!({"schema": METRIC_CONSISTENCY_SCHEMA, "divergences": []}))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_proof_that_decides_nothing_never_changes_a_pair() {
    let unknown = |_: &MetricId, _: &MetricId| PairProof {
        status: ProofStatus::Unknown,
        detail: "not decided".into(),
        reason: None,
    };
    let mut o = options();
    o.prove = Some(&unknown);
    let report = metric_consistency(&project(), &o);
    let c = refund_cluster(&report);
    let net = net_pair(c);
    assert_eq!(net.status, PairStatus::Divergent);
    assert_eq!(net.proof.as_ref().unwrap().status, ProofStatus::Unknown);
    // Identical pairs are not proven again.
    let copy = c
        .pairs
        .iter()
        .find(|p| p.member == id("refund_total_copy", "refund_amount"))
        .unwrap();
    assert!(copy.proof.is_none());
    // Only an equivalent verdict changes a pair, and then the gate ignores it.
    let equal = |_: &MetricId, _: &MetricId| PairProof {
        status: ProofStatus::Equivalent,
        detail: "proven".into(),
        reason: None,
    };
    let mut o = options();
    o.prove = Some(&equal);
    let report = metric_consistency(&project(), &o);
    assert_eq!(
        net_pair(refund_cluster(&report)).status,
        PairStatus::ProvenEquivalent
    );
    assert!(!evaluate_gate(&report, &BTreeSet::new()).tripped);
    assert_eq!(report.summary.proven_equivalent_pairs, 1);
    // A pair that is acknowledged is not sent to the prover.
    let calls = std::cell::Cell::new(0);
    let counting = |_: &MetricId, _: &MetricId| {
        calls.set(calls.get() + 1);
        PairProof {
            status: ProofStatus::Unknown,
            detail: String::new(),
            reason: None,
        }
    };
    let mut o = options();
    o.acknowledgements = gross_net_ack(Some("2026-12-01"));
    o.prove = Some(&counting);
    metric_consistency(&project(), &o);
    assert_eq!(calls.get(), 0);
}

#[test]
fn proof_budget_caps_attempts_in_rank_order_and_reports_skipped() {
    let p = pipeline(&[
        ("rev_a", GROSS),
        ("rev_b", NET),
        (
            "rev_c",
            "SELECT order_id, SUM(amount) AS refund_amount FROM proj.raw.refunds WHERE reason != 'dup' GROUP BY order_id",
        ),
        (
            "rev_d",
            "SELECT order_id, SUM(amount) AS refund_amount FROM proj.raw.refunds WHERE reason != 'test' GROUP BY order_id",
        ),
        ("rev_reader", "SELECT order_id, refund_amount FROM proj.core.rev_a"),
    ]);
    let seen = std::cell::RefCell::new(Vec::new());
    let record = |a: &MetricId, b: &MetricId| {
        seen.borrow_mut().push((a.key(), b.key()));
        PairProof {
            status: ProofStatus::Unknown,
            detail: "open".into(),
            reason: None,
        }
    };
    let mut o = options();
    o.prove = Some(&record);
    o.max_proofs = Some(2);
    let bounded = metric_consistency(&p, &o);
    assert_eq!(seen.borrow().len(), 2);
    assert_eq!(bounded.summary.proofs_attempted, Some(2));
    assert_eq!(bounded.summary.proofs_skipped, Some(1));
    let md = render_consistency_markdown(&bounded, None, &MarkdownOptions::default());
    assert!(
        md.contains(
            "Proof budget reached: 2 pair(s) attempted (0 proven equivalent), 1 pair(s) skipped"
        ),
        "{md}"
    );

    // `Some(0)` means unlimited.
    seen.borrow_mut().clear();
    o.max_proofs = Some(0);
    let unlimited = metric_consistency(&p, &o);
    assert_eq!(seen.borrow().len(), 3);
    assert_eq!(unlimited.summary.proofs_attempted, Some(3));
    assert_eq!(unlimited.summary.proofs_skipped, Some(0));

    // Without proving, budget counters are omitted.
    let mut off = options();
    off.prove = None;
    let plain = metric_consistency(&p, &off);
    assert_eq!(plain.summary.proofs_attempted, None);
    assert_eq!(plain.summary.proofs_skipped, None);
}

#[test]
fn top_and_min_score_cut_the_output_but_not_the_divergence_list() {
    let all = metric_consistency(&project(), &options());
    let mut o = options();
    o.min_score = 0.0001;
    let positive = metric_consistency(&project(), &o);
    assert!(positive.clusters.len() < all.clusters.len());
    assert_eq!(
        positive.summary.omitted_by_min_score,
        all.clusters.len() - positive.clusters.len()
    );
    assert!(positive.clusters.iter().all(|c| c.ranking.score > 0.0));
    let mut o = options();
    o.top = Some(1);
    let top = metric_consistency(&project(), &o);
    assert_eq!(top.clusters.len(), 1);
    assert_eq!(top.clusters[0].rank, 1);
    assert_eq!(top.summary.clusters_total, all.summary.clusters_total);
    assert_eq!(top.summary.omitted_by_top, all.clusters.len() - 1);
    assert!(options().validate().is_ok());
    let mut bad = options();
    bad.top = Some(0);
    assert!(bad.validate().is_err());
    bad = options();
    bad.as_of = Some("19/12/2026".into());
    assert!(bad.validate().is_err());
}

#[test]
fn the_json_is_byte_identical_across_runs_and_input_orders() {
    let first = serde_json::to_string(&metric_consistency(&project(), &options())).unwrap();
    let second = serde_json::to_string(&metric_consistency(&project(), &options())).unwrap();
    assert_eq!(first, second);
    // The same models declared in the opposite order.
    let reversed = pipeline(&[
        (
            "refund_check",
            "SELECT order_id, refund_amount * 2 AS doubled FROM proj.core.refund_total_gross",
        ),
        (
            "refund_report",
            "SELECT order_id, refund_amount FROM proj.core.refund_total_gross",
        ),
        ("paid_orders_b", PAID_B),
        ("paid_orders_a", PAID_A),
        ("refund_total_copy", COPY),
        ("refund_total_net", NET),
        ("refund_total_gross", GROSS),
    ]);
    let third = serde_json::to_string(&metric_consistency(&reversed, &options())).unwrap();
    assert_eq!(first, third);
}

fn bi_input(consumers: &[&str]) -> MetricCandidateInput {
    let mut definition = metric_definition(
        &project(),
        "proj.core.refund_total_net",
        "refund_amount",
        &MetricDefinitionOptions::default(),
    );
    definition.model = "refunds.twb".into();
    definition.column = "Calculation_1".into();
    definition.location = Some(SourceLocation {
        file: "workbooks/refunds.twb".into(),
        line: 12,
    });
    MetricCandidateInput {
        id: MetricId::External {
            asset: "workbooks/refunds.twb".into(),
            container: "orders".into(),
            field: "Calculation_1".into(),
        },
        name: "Refund Amount".into(),
        description: None,
        definition,
        consumers: consumers.iter().map(|c| c.to_string()).collect(),
    }
}

#[test]
fn bi_fields_count_as_external_consumers_and_members() {
    let p = project();
    let (mut inputs, skipped) = metric_candidate_inputs(&p, &MetricCandidateOptions::default());
    inputs.push(bi_input(&[
        "workbooks/refunds.twb#sheet:Refunds",
        "workbooks/refunds.twb#dashboard:Finance",
    ]));
    let mut o = options();
    o.inputs = Some((inputs, skipped));
    let report = metric_consistency(&p, &o);
    let c = report
        .clusters
        .iter()
        .find(|c| {
            c.members
                .iter()
                .any(|m| matches!(m.id, MetricId::External { .. }))
        })
        .unwrap_or_else(|| panic!("{report:#?}"));
    assert_eq!(c.ranking.reach.external_consumers, 2);
    assert_eq!(c.ranking.reach.model_readers, 2);
    assert_eq!(c.ranking.reach.value, 5);
    let bi = c
        .members
        .iter()
        .find(|m| matches!(m.id, MetricId::External { .. }))
        .unwrap();
    assert_eq!(bi.external_consumers.len(), 2);
    assert!(!bi.has_assertions);
    assert_eq!(bi.location.as_ref().unwrap().line, 12);
}

// ----------------------------------------------------------------------------- renderings

fn big_project(clusters: usize) -> Pipeline {
    let mut models: Vec<(String, String)> = Vec::new();
    for i in 0..clusters {
        // Each cluster: a gross total, a filtered one and a reader, with long names.
        let name = format!("refund_amount_for_a_very_long_metric_family_{i}");
        models.push((
            format!("gross_{i}"),
            format!(
                "SELECT order_id, SUM(amount) AS {name} FROM proj.raw.refunds GROUP BY order_id"
            ),
        ));
        models.push((
            format!("filtered_{i}"),
            format!("SELECT order_id, SUM(amount) AS {name} FROM proj.raw.refunds WHERE reason != 'goodwill_{i}' AND amount > {i} GROUP BY order_id"),
        ));
        models.push((
            format!("report_{i}"),
            format!("SELECT order_id, {name} FROM proj.core.gross_{i}"),
        ));
    }
    let borrowed: Vec<(&str, &str)> = models
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    pipeline(&borrowed)
}

#[test]
fn markdown_fits_a_pull_request_comment_and_links_the_json() {
    let report = metric_consistency(&big_project(120), &options());
    assert!(report.clusters.len() >= 100, "{}", report.clusters.len());
    let mut gate = evaluate_gate(&report, &BTreeSet::new());
    gate.enforced = true;
    let text = render_consistency_markdown(
        &report,
        Some(&gate),
        &MarkdownOptions {
            json_link: Some("https://example.test/artifacts/metric-consistency.json".into()),
            ..MarkdownOptions::default()
        },
    );
    assert!(
        text.chars().count() <= MARKDOWN_LIMIT,
        "{}",
        text.chars().count()
    );
    assert!(text.chars().count() <= 65_536);
    assert!(text.contains(
        "[kumosql/metric-consistency/v1 JSON](https://example.test/artifacts/metric-consistency.json)"
    ));
    assert!(
        text.contains("Output truncated"),
        "a large report says it was cut"
    );
    assert!(text.contains("Gate `new-metric-divergence` failed"));
    // The best clusters come first, with their ranking inputs.
    assert!(text.contains("### 1."));
    assert!(text.contains("Rank score"));
    assert!(text.contains("reach"));
    assert!(text.contains("Suggested canonical"));
    // A tighter cap is honoured too.
    let small = render_consistency_markdown(
        &report,
        None,
        &MarkdownOptions {
            json_link: None,
            limit: 3_000,
        },
    );
    assert!(small.chars().count() <= 3_000);
    assert!(small.contains("kumosql metrics consistency --format json"));
}

#[test]
fn markdown_of_a_small_report_lists_everything_and_names_the_json_without_a_link() {
    let report = metric_consistency(&project(), &options());
    let text = render_consistency_markdown(&report, None, &MarkdownOptions::default());
    assert!(!text.contains("truncated"));
    assert!(text.contains("refund_total_net.refund_amount"));
    assert!(text.contains("row_scope"));
    assert!(text.contains("`kumosql/metric-consistency/v1` JSON document"));
    // A link with parentheses cannot end the Markdown link early.
    let linked = render_consistency_markdown(
        &report,
        None,
        &MarkdownOptions {
            json_link: Some("https://example.test/a b(1).json".into()),
            ..MarkdownOptions::default()
        },
    );
    assert!(linked.contains("(https://example.test/a%20b%281%29.json)"));
}

#[test]
fn sarif_has_one_result_per_unacknowledged_divergence_at_the_members_location() {
    let report = metric_consistency(&project(), &options());
    let sarif = render_consistency_sarif(&report, "0.0.0");
    assert_eq!(sarif["version"], "2.1.0");
    let results = sarif["runs"][0]["results"].as_array().unwrap();
    let open = report
        .divergences
        .iter()
        .filter(|d| d.status.is_open())
        .count();
    assert!(open >= 1);
    assert_eq!(results.len(), open);
    for r in results {
        assert_eq!(r["ruleId"], "metric-divergence");
        assert!(r["message"]["text"]
            .as_str()
            .unwrap()
            .contains("differs from"));
    }
    // With the pair acknowledged there is nothing to report.
    let mut o = options();
    o.acknowledgements = gross_net_ack(Some("2026-12-01"));
    let report = metric_consistency(&project(), &o);
    let sarif = render_consistency_sarif(&report, "0.0.0");
    assert!(sarif["runs"][0]["results"].as_array().unwrap().is_empty());
}

// ----------------------------------------------------------------------------- change reports

fn changes(base: &Pipeline, head: &Pipeline) -> MetricChanges {
    metric_consistency_changes(base, head, &MetricCandidateOptions::default())
}

#[test]
fn a_new_divergent_member_names_the_cluster_and_the_difference() {
    let base = pipeline(&[("refund_total_gross", GROSS), ("refund_total_copy", COPY)]);
    let head = pipeline(&[
        ("refund_total_gross", GROSS),
        ("refund_total_copy", COPY),
        ("refund_total_net", NET),
    ]);
    let found = changes(&base, &head);
    assert_eq!(found.findings.len(), 1, "{found:#?}");
    let f = &found.findings[0];
    assert_eq!(f.kind, MetricChangeKind::NewMember);
    assert!(f.cluster_existed_in_base);
    assert_eq!(f.metric, id("refund_total_net", "refund_amount"));
    assert!(f.cluster.starts_with("mc-"));
    assert_eq!(f.cluster_members.len(), 3);
    assert!(f.summary.contains(&f.cluster));
    assert!(!f.introduced.is_empty());
    assert!(f.introduced.iter().all(|i| matches!(
        i.difference,
        DifferenceKind::RowScopeExtra | DifferenceKind::RowScopeMissing
    )));
    assert!(f.introduced.iter().any(|i| i.severity == Severity::High));
}

#[test]
fn editing_a_members_filter_makes_it_diverge() {
    let base = pipeline(&[("refund_total_gross", GROSS), ("refund_total_net", COPY)]);
    let head = pipeline(&[("refund_total_gross", GROSS), ("refund_total_net", NET)]);
    let found = changes(&base, &head);
    assert_eq!(found.findings.len(), 1, "{found:#?}");
    let f = &found.findings[0];
    assert_eq!(f.kind, MetricChangeKind::DivergedMember);
    assert_eq!(f.metric, id("refund_total_net", "refund_amount"));
    assert!(f.cluster_existed_in_base);
    assert_eq!(f.introduced.len(), 1);
    assert_eq!(
        f.introduced[0].against,
        id("refund_total_gross", "refund_amount")
    );
    assert!(f.summary.contains("diverges"));
}

#[test]
fn a_change_that_keeps_the_meaning_or_touches_other_models_is_not_a_finding() {
    let base = pipeline(&[("paid_orders_a", PAID_A), ("paid_orders_b", PAID_A)]);
    // The same metric in another spelling.
    let head = pipeline(&[("paid_orders_a", PAID_A), ("paid_orders_b", PAID_B)]);
    assert!(changes(&base, &head).findings.is_empty());
    // No change at all, divergence and all.
    assert!(changes(&project(), &project()).findings.is_empty());
    // A divergence that was already there is not introduced again by an unrelated addition.
    let base = pipeline(&[("refund_total_gross", GROSS), ("refund_total_net", NET)]);
    let head = pipeline(&[
        ("refund_total_gross", GROSS),
        ("refund_total_net", NET),
        ("paid_orders_a", PAID_A),
    ]);
    assert!(changes(&base, &head).findings.is_empty());
}

#[test]
fn a_new_member_is_compared_with_every_other_member() {
    let base = pipeline(&[("refund_total_gross", GROSS), ("refund_total_net", NET)]);
    let head = pipeline(&[
        ("refund_total_gross", GROSS),
        ("refund_total_net", NET),
        ("refund_total_copy", COPY),
    ]);
    let found = changes(&base, &head);
    assert_eq!(found.findings.len(), 1, "{found:#?}");
    let f = &found.findings[0];
    assert_eq!(f.kind, MetricChangeKind::NewMember);
    assert_eq!(f.metric, id("refund_total_copy", "refund_amount"));
    // It copies the gross total, so it differs from the net one only.
    assert!(!f.introduced.is_empty());
    assert!(f
        .introduced
        .iter()
        .all(|i| i.against == id("refund_total_net", "refund_amount")));
}

// ---------------------------------------------------------------------------------------------
// End to end: a Dataform project in which one metric, a refund rate, is written three times and
// has drifted. The project is the fixture of the CLI tests (`metric_end_to_end`), so the library
// and `kumosql metrics consistency` are checked against the same files.
// ---------------------------------------------------------------------------------------------

mod end_to_end {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use kumosql_analysis::metrics::*;
    use kumosql_pipeline::loader::parse_source_schema;
    use kumosql_pipeline::{load_from_files, Pipeline};

    const FINANCE: &str = "proj.core.finance_refunds";
    const OPS: &str = "proj.core.ops_refunds";
    const MARKETING: &str = "proj.core.marketing_refunds";

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../kumosql-cli/tests/fixtures/metric_end_to_end")
    }

    /// The fixture's files as `{relative path: text}`, with `replace` files added or replaced.
    fn project(replace: &[(&str, &str)]) -> Pipeline {
        let mut files = BTreeMap::new();
        let root = fixture().join("project");
        for sub in ["workflow_settings.yaml", "definitions"] {
            collect(&root, &root.join(sub), &mut files);
        }
        for (name, text) in replace {
            files.insert(format!("definitions/{name}"), (*text).to_string());
        }
        load_from_files(&files, Some(source_schema())).unwrap()
    }

    /// `schema.json` is the file the CLI reads (`{table: {"fields": [{name, type}]}}`).
    fn source_schema() -> kumosql_pipeline::SourceSchema {
        let text = fs::read_to_string(fixture().join("schema.json")).unwrap();
        let file: serde_json::Value = serde_json::from_str(&text).unwrap();
        let tables: serde_json::Map<String, serde_json::Value> = file
            .as_object()
            .unwrap()
            .iter()
            .map(|(table, v)| (table.clone(), v["fields"].clone()))
            .collect();
        parse_source_schema(&serde_json::Value::Object(tables)).unwrap()
    }

    fn collect(root: &Path, path: &Path, into: &mut BTreeMap<String, String>) {
        if path.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                collect(root, &entry.unwrap().path(), into);
            }
        } else {
            let rel = path.strip_prefix(root).unwrap();
            let rel = rel.to_str().unwrap().replace('\\', "/");
            into.insert(rel, fs::read_to_string(path).unwrap());
        }
    }

    fn options() -> MetricConsistencyOptions<'static> {
        MetricConsistencyOptions {
            as_of: Some("2026-12-19".into()),
            ..MetricConsistencyOptions::default()
        }
    }

    fn column(model: &str, column: &str) -> MetricId {
        MetricId::column(model, column)
    }

    /// Every difference of a diff, with the ones nested in a ratio's numerator or denominator.
    fn flatten<'a>(diffs: &'a [MetricDifference], into: &mut Vec<&'a MetricDifference>) {
        for d in diffs {
            into.push(d);
            flatten(&d.nested, into);
        }
    }

    fn all_differences(cluster: &ConsistencyCluster) -> Vec<&MetricDifference> {
        let mut out = Vec::new();
        for pair in &cluster.pairs {
            flatten(&pair.diff.differences, &mut out);
        }
        out
    }

    fn kinds(of: &[&MetricDifference]) -> Vec<DifferenceKind> {
        let mut kinds: Vec<DifferenceKind> = of.iter().map(|d| d.kind).collect();
        kinds.sort();
        kinds.dedup();
        kinds
    }

    #[test]
    fn the_drifted_refund_rate_is_one_cluster_of_three_and_the_other_metrics_stay_out() {
        let report = metric_consistency(&project(&[]), &options());
        assert_eq!(report.clusters.len(), 1, "{:#?}", report.clusters);
        let cluster = &report.clusters[0];
        let mut members: Vec<MetricId> = cluster.members.iter().map(|m| m.id.clone()).collect();
        members.sort();
        assert_eq!(
            members,
            vec![
                column(FINANCE, "refund_rate"),
                column(MARKETING, "refund_pct"),
                column(OPS, "pct_refunded"),
            ]
        );
        // The unrelated metrics (an order count, a signup count) joined nothing.
        for other in ["order_volume", "customer_signups"] {
            assert!(
                cluster.members.iter().all(|m| !m.id.key().contains(other)),
                "{other} joined the cluster"
            );
        }
        assert_eq!(cluster.status, ClusterStatus::Divergent);
        // No tie to break on readers or assertions: the smallest id is the canonical member, and
        // the other two are diffed against it.
        assert_eq!(cluster.canonical.id, column(FINANCE, "refund_rate"));
        assert_eq!(cluster.pairs.len(), 2);
    }

    #[test]
    fn the_diffs_name_distinct_versus_rows_the_extra_filter_with_its_model_and_the_scale() {
        let report = metric_consistency(&project(&[]), &options());
        let cluster = &report.clusters[0];
        let pair_of = |model: &str| {
            cluster
                .pairs
                .iter()
                .find(|p| p.member.key().contains(model))
                .unwrap_or_else(|| panic!("{cluster:#?}"))
        };

        // The union over the cluster. Each pair is against the canonical member (the finance
        // model, which counts distinct orders and has no filter), so `distinct_vs_rows` is in
        // the pairs of both other members (inside the ratio's numerator and denominator, where
        // the diff keeps it), and the filter and the scale are each in the pair of the member
        // that has them. A kind in the union is therefore one of exactly these.
        let all = all_differences(cluster);
        assert_eq!(
            kinds(&all),
            vec![
                DifferenceKind::DistinctVsRows,
                DifferenceKind::RowScopeMissing,
                DifferenceKind::RatioNumerator,
                DifferenceKind::RatioDenominator,
                DifferenceKind::Scale,
            ],
            "{all:#?}"
        );

        // distinct vs rows: in both other pairs, inside the ratio parts, naming the aggregates.
        for model in ["marketing_refunds", "ops_refunds"] {
            let mut flat = Vec::new();
            flatten(&pair_of(model).diff.differences, &mut flat);
            let distinct: Vec<_> = flat
                .iter()
                .filter(|d| d.kind == DifferenceKind::DistinctVsRows)
                .collect();
            assert_eq!(distinct.len(), 2, "numerator and denominator of {model}");
            for d in distinct {
                assert!(d.left.as_ref().unwrap().fragment.contains("COUNT(DISTINCT"));
                assert_eq!(d.right.as_ref().unwrap().fragment, "COUNT(*)");
            }
        }

        // Row scope: only the ops model, only "missing" (the canonical side lacks the filter),
        // naming the test-account filter and the model that wrote it.
        let ops = pair_of("ops_refunds");
        let scope: Vec<_> = ops
            .diff
            .differences
            .iter()
            .filter(|d| d.kind == DifferenceKind::RowScopeMissing)
            .collect();
        assert!(scope.iter().all(|d| d.left.is_none()));
        let filter = scope
            .iter()
            .filter_map(|d| d.right.as_ref())
            .find(|s| s.fragment.contains("is_test"))
            .unwrap_or_else(|| panic!("{scope:#?}"));
        assert_eq!(filter.origin_model.as_deref(), Some("proj.core.stg_orders"));
        assert_eq!(filter.clause, Some(PredicateOrigin::Where));
        assert_eq!(
            filter.location.as_ref().map(|l| l.file.as_str()),
            Some("definitions/stg_orders.sqlx")
        );
        assert!(ops
            .diff
            .differences
            .iter()
            .all(|d| d.kind != DifferenceKind::Scale));

        // Scale: only the marketing model, a multiplier of 1 against 100.
        let marketing = pair_of("marketing_refunds");
        let scale: Vec<_> = marketing
            .diff
            .differences
            .iter()
            .filter(|d| d.kind == DifferenceKind::Scale)
            .collect();
        assert_eq!(scale.len(), 1);
        assert!(scale[0].explanation.contains("100"), "{scale:#?}");
        assert!(marketing
            .diff
            .differences
            .iter()
            .all(|d| d.kind != DifferenceKind::RowScopeMissing
                && d.kind != DifferenceKind::RowScopeExtra));

        // Nothing is unresolved, no pair is acknowledged, and the flat list the gate reads has
        // each difference kind of each pair once.
        assert!(all.iter().all(|d| d.kind != DifferenceKind::Unresolved));
        assert_eq!(report.summary.open_divergences, 6);
        let gate = evaluate_gate(&report, &Default::default());
        assert!(gate.tripped, "an empty baseline makes every divergence new");
        assert_eq!(gate.new_divergences.len(), 6);
    }

    /// The same three models, each written in a different form of one meaning: a conditional
    /// count as `COUNTIF(p)`, `SUM(IF(p, 1, 0))` and `COUNT(CASE WHEN p THEN 1 END)`, over the
    /// same rows and the same denominator.
    fn rewritten(select: &str, name: &str, from: &str, column: &str) -> String {
        format!(
            "config {{\n  type: \"table\",\n  schema: \"core\",\n  columns: {{\n    {name}: \"{column}\"\n  }}\n}}\n\nSELECT\n  region,\n  SAFE_DIVIDE({select}, COUNT(*)) AS {name}\nFROM ${{ref(\"{from}\")}}\nGROUP BY region\n"
        )
    }

    fn equal_forms() -> Pipeline {
        let p = "status = 'refunded'";
        project(&[
            (
                "finance_refunds.sqlx",
                &rewritten(
                    &format!("COUNTIF({p})"),
                    "refund_rate",
                    "orders",
                    "Share of orders that were refunded",
                ),
            ),
            (
                "ops_refunds.sqlx",
                &rewritten(
                    &format!("SUM(IF({p}, 1, 0))"),
                    "pct_refunded",
                    "orders",
                    "Share of orders that were refunded",
                ),
            ),
            (
                "marketing_refunds.sqlx",
                &rewritten(
                    &format!("COUNT(CASE WHEN {p} THEN 1 END)"),
                    "refund_pct",
                    "orders",
                    "Share of orders that were refunded",
                ),
            ),
        ])
    }

    #[test]
    fn forms_of_one_meaning_are_a_cluster_without_a_divergence_and_the_gate_stays_quiet() {
        let report = metric_consistency(&equal_forms(), &options());
        assert_eq!(report.clusters.len(), 1, "{:#?}", report.clusters);
        let cluster = &report.clusters[0];
        assert_eq!(cluster.members.len(), 3);
        assert_eq!(cluster.status, ClusterStatus::Consistent, "{cluster:#?}");
        assert!(all_differences(cluster).is_empty(), "{cluster:#?}");
        assert!(cluster
            .pairs
            .iter()
            .all(|p| p.status == PairStatus::Identical && p.divergences.is_empty()));
        assert_eq!(cluster.ranking.score, 0.0);
        assert!(report.divergences.is_empty());
        assert_eq!(report.summary.divergent_clusters, 0);
        assert_eq!(report.summary.open_divergences, 0);
        let gate = evaluate_gate(&report, &Default::default());
        assert!(!gate.tripped && gate.new_divergences.is_empty());
    }
}
