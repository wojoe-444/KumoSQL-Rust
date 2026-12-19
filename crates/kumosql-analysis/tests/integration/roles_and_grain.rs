use super::common;

use std::collections::BTreeMap;

use common::schema;
use kumosql_analysis::source_grain::{self, ClaimKind};
use kumosql_analysis::table_profile::{profile_pipeline, GrainStatus};
use kumosql_analysis::table_roles::{infer_roles, RoleOptions, TableRole};
use kumosql_pipeline::docs_keys::DocKey;
use kumosql_pipeline::malloy::MalloyKey;
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};

fn build(models: &[(&str, &str)], sources: &[&str], schema: SourceSchema) -> Pipeline {
    let models: Vec<Model> = models
        .iter()
        .map(|(n, sql)| Model::new(Target::new("p", "m", *n), ModelKind::Table, *sql))
        .collect();
    let sources: Vec<Target> = sources
        .iter()
        .map(|n| Target::new("p", "raw", *n))
        .collect();
    Pipeline::new(models, sources, schema)
}

const ENTITY: &[(&str, &str)] = &[
    ("entity_key", "INT64"),
    ("label", "STRING"),
    ("kind", "STRING"),
    ("active", "BOOL"),
    ("created", "DATE"),
];
const EVENTS: &[(&str, &str)] = &[
    ("entity_key", "INT64"),
    ("group_id", "INT64"),
    ("amount", "FLOAT64"),
    ("quantity", "INT64"),
    ("happened", "DATE"),
];
const LOOKUP: &str = "SELECT e.entity_key, d.label FROM `p.raw.events` e JOIN `p.raw.entity` d ON e.entity_key = d.entity_key";

fn two_way() -> Pipeline {
    build(
        &[("r1", LOOKUP), ("r2", LOOKUP)],
        &["events", "entity"],
        schema(&[("p.raw.events", EVENTS), ("p.raw.entity", ENTITY)]),
    )
}

fn sig<'a>(role: &'a TableRole, kind: &str) -> Vec<&'a kumosql_analysis::table_roles::RoleSignal> {
    role.signals.iter().filter(|s| s.kind == kind).collect()
}

#[test]
fn dimension_from_usage_and_shape_is_high() {
    let roles = infer_roles(&two_way(), &RoleOptions::default());
    let role = &roles["p.raw.entity"];
    assert_eq!(role.role, "dimension", "{role:?}");
    assert_eq!(role.confidence, "high");
    assert_eq!((role.readers_examined, role.readers_unexamined), (2, 0));
    assert!(!sig(role, "size")[0].available);
    assert!(!sig(role, "declared")[0].available);
}

#[test]
fn fact_from_aggregation_and_shape() {
    let agg = "SELECT group_id, SUM(amount) AS total FROM `p.raw.events` GROUP BY group_id";
    let p = build(
        &[("a1", agg), ("a2", agg)],
        &["events"],
        schema(&[("p.raw.events", EVENTS)]),
    );
    let role = &infer_roles(&p, &RoleOptions::default())["p.raw.events"];
    assert_eq!(role.role, "fact", "{role:?}");
    assert_eq!(role.confidence, "high");
}

#[test]
fn single_signal_is_at_most_medium() {
    let p = build(
        &[("r1", LOOKUP), ("r2", LOOKUP)],
        &["events", "entity"],
        SourceSchema::new(),
    );
    let role = &infer_roles(&p, &RoleOptions::default())["p.raw.entity"];
    assert_eq!(role.role, "dimension");
    assert_eq!(role.confidence, "medium");
    assert!(!sig(role, "schema_shape")[0].available);
}

#[test]
fn declared_wins_and_invalid_is_unknown() {
    let mut options = RoleOptions::default();
    options
        .declared
        .insert("p.raw.entity".into(), "fact".into());
    let role = &infer_roles(&two_way(), &options)["p.raw.entity"];
    assert_eq!(
        (
            role.role.as_str(),
            role.confidence.as_str(),
            role.reason.as_str()
        ),
        ("fact", "high", "declared")
    );
    assert_eq!(role.signals.len(), 1);
    options
        .declared
        .insert("p.raw.entity".into(), "banana".into());
    let role = &infer_roles(&two_way(), &options)["p.raw.entity"];
    assert_eq!(role.role, "unknown");
    assert!(role.reason.contains("invalid"));
}

#[test]
fn table_used_both_ways_is_unknown_with_conflict() {
    let rep = "SELECT kind, SUM(quantity) AS q FROM `p.raw.entity` GROUP BY kind";
    let mut entity = ENTITY.to_vec();
    entity.push(("quantity", "INT64"));
    let p = build(
        &[("r1", LOOKUP), ("r2", LOOKUP), ("rep1", rep), ("rep2", rep)],
        &["events", "entity"],
        schema(&[("p.raw.events", EVENTS), ("p.raw.entity", &entity)]),
    );
    let role = &infer_roles(&p, &RoleOptions::default())["p.raw.entity"];
    assert_eq!(role.role, "unknown");
    assert!(role.reason.contains("conflicting"), "{}", role.reason);
}

#[test]
fn scd_validity_range_stays_dimension_with_note() {
    let scd: &[(&str, &str)] = &[
        ("entity_key", "INT64"),
        ("label", "STRING"),
        ("kind", "STRING"),
        ("valid_from", "DATE"),
        ("valid_to", "DATE"),
    ];
    let q = "SELECT e.entity_key, d.label FROM `p.raw.events` e JOIN `p.raw.scd` d ON e.entity_key = d.entity_key AND e.happened >= d.valid_from AND e.happened < d.valid_to";
    let p = build(
        &[("h1", q), ("h2", q)],
        &["events", "scd"],
        schema(&[("p.raw.events", EVENTS), ("p.raw.scd", scd)]),
    );
    let role = &infer_roles(&p, &RoleOptions::default())["p.raw.scd"];
    assert_eq!(role.role, "dimension", "{role:?}");
    let text: String = role
        .signals
        .iter()
        .map(|s| s.detail.clone())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(text.contains("validity") && text.contains("not be unique"));
}

#[test]
fn size_alone_never_decides() {
    let p = build(&[], &["events", "entity"], SourceSchema::new());
    let options = RoleOptions {
        row_counts: BTreeMap::from([
            ("p.raw.events".to_string(), 1000),
            ("p.raw.entity".to_string(), 10),
        ]),
        ..RoleOptions::default()
    };
    let role = &infer_roles(&p, &options)["p.raw.entity"];
    assert_eq!(role.role, "unknown");
}

// ------------------------------------------------------------------ source grain

#[test]
fn assertion_shape_is_a_grain_claim() {
    let mut p = build(
        &[],
        &["orders"],
        schema(&[("p.raw.orders", &[("id", "INT64"), ("amount", "FLOAT64")])]),
    );
    let assertion = Model::new(
        Target::new("p", "assertions", "orders_unique"),
        ModelKind::Assertion,
        "SELECT id FROM p.raw.orders GROUP BY id HAVING COUNT(*) > 1",
    );
    p.models.insert(assertion.key(), assertion);
    let filtered = Model::new(
        Target::new("p", "assertions", "orders_partial"),
        ModelKind::Assertion,
        "SELECT amount FROM p.raw.orders WHERE amount > 0 GROUP BY amount HAVING COUNT(*) > 1",
    );
    p.models.insert(filtered.key(), filtered);
    p.invalidate();
    let resolve = |t: &str| p.resolve(t);
    let claims = source_grain::collect(&p, &resolve, &[], &[]);
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert_eq!(claims[0].kind, ClaimKind::Assertion);
    assert_eq!(claims[0].keys, vec!["id"]);
    assert!(claims[0].origin.contains("orders_unique"));
}

#[test]
fn best_claim_prefers_trust_then_shortest() {
    let mut p = build(
        &[("t", "SELECT id, amount FROM p.raw.orders")],
        &["orders"],
        schema(&[(
            "p.raw.orders",
            &[("id", "INT64"), ("amount", "FLOAT64"), ("day", "DATE")],
        )]),
    );
    p.source_unique_keys
        .insert("p.raw.orders".into(), vec![vec!["id".into(), "day".into()]]);
    p.invalidate();
    let resolve = |t: &str| p.resolve(t);
    let docs = vec![DocKey {
        table_text: "raw.orders".into(),
        columns: vec!["id".into()],
        file: "docs/orders.md".into(),
        section: "Orders".into(),
    }];
    let malloy = vec![MalloyKey {
        source: "orders".into(),
        table: "elsewhere.customers".into(),
        column: "customer_id".into(),
        file: "m.malloy".into(),
    }];
    let claims = source_grain::collect(&p, &resolve, &docs, &malloy);
    let best = source_grain::best(&claims);
    assert_eq!(best["p.raw.orders"].kind, ClaimKind::Config);
    assert_eq!(best["p.raw.orders"].keys, vec!["id", "day"]);
    assert!(!best["elsewhere.customers"].in_project);

    let mut with_assume = claims.clone();
    with_assume.push(source_grain::assumed(&p, "p.raw.orders", vec!["id".into()]));
    let declared = source_grain::declared_grains(&with_assume);
    assert!(declared["p.raw.orders"].origin.contains("assume"));
    let profiles = profile_pipeline(&p, &declared);
    let t = &profiles["p.m.t"];
    assert_eq!(t.grain.status, GrainStatus::Derived);
    assert_eq!(t.grain.keys, vec!["id"]);
}
