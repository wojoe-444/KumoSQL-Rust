use super::common;

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::repeated_work::{find_repeated_work, RepeatOptions, RepeatedWork};
use kumosql_analysis::shared_logic::*;
use kumosql_pipeline::{Model, ModelKind, ObservedRead, Pipeline, SourceSchema, Target};

const BODY: &str = "SELECT o.customer_id, SUM(o.amount) AS total, COUNT(*) AS n FROM `proj.raw.orders` AS o WHERE o.status = 'paid' AND o.amount > 0 GROUP BY o.customer_id";
const BASE: &str = "SELECT o.id, o.customer_id, o.amount, o.created_at FROM `proj.raw.orders` AS o JOIN `proj.raw.customers` AS c ON o.customer_id = c.id WHERE o.amount > 0";

fn mart(
    models: &[(&str, String)],
    sources: &[(&str, &str, &str)],
    schema: SourceSchema,
) -> Pipeline {
    let models: Vec<Model> = models
        .iter()
        .map(|(n, sql)| {
            Model::new(
                Target::new("proj", "mart", *n),
                ModelKind::Table,
                sql.clone(),
            )
        })
        .collect();
    let sources: Vec<Target> = sources
        .iter()
        .map(|(p, d, n)| Target::new(*p, *d, *n))
        .collect();
    Pipeline::new(models, sources, schema)
}

fn raw() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("proj", "raw", "orders"),
        ("proj", "raw", "customers"),
        ("other", "raw", "orders"),
    ]
}

fn by_kind(items: &[RepeatedWork], kind: &str) -> Vec<RepeatedWork> {
    items.iter().filter(|i| i.kind == kind).cloned().collect()
}

#[test]
fn repeat_within_one_query() {
    let p = mart(
        &[(
            "a",
            format!("WITH p AS ({BODY}) SELECT * FROM p UNION ALL SELECT * FROM ({BODY}) AS q"),
        )],
        &raw(),
        SourceSchema::new(),
    );
    let items = by_kind(
        &find_repeated_work(&p, &RepeatOptions::default()),
        "identical_logic",
    );
    assert_eq!(items.len(), 1, "{items:#?}");
    assert_eq!(items[0].scope, "within_query");
    assert_eq!(items[0].certainty, "identical_text");
    let places: BTreeSet<(String, String)> = items[0]
        .repeats
        .iter()
        .map(|r| (r.node.clone(), r.r#where.clone()))
        .collect();
    assert_eq!(
        places,
        [("proj.mart.a", "cte:p"), ("proj.mart.a", "subquery:q")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    );
}

#[test]
fn repeat_across_assets_and_both_scope() {
    let p = mart(
        &[
            ("a", format!("WITH p AS ({BODY}) SELECT * FROM p")),
            ("b", format!("SELECT * FROM ({BODY}) AS q")),
            (
                "c",
                format!(
                    "WITH p AS ({BODY}), r AS ({BODY}) SELECT * FROM p JOIN r USING (customer_id)"
                ),
            ),
        ],
        &raw(),
        SourceSchema::new(),
    );
    let items = by_kind(
        &find_repeated_work(&p, &RepeatOptions::default()),
        "identical_logic",
    );
    assert_eq!(items.len(), 1, "{items:#?}");
    assert_eq!(items[0].scope, "both");
    assert_eq!(
        items[0].models(),
        vec!["proj.mart.a", "proj.mart.b", "proj.mart.c"]
    );
    assert_eq!(items[0].repeats.len(), 4);
}

#[test]
fn same_text_over_different_tables_is_not_grouped() {
    let other = BODY.replace("proj.raw.orders", "other.raw.orders");
    let p = mart(
        &[
            ("a", format!("WITH p AS ({BODY}) SELECT * FROM p")),
            ("b", format!("WITH p AS ({other}) SELECT * FROM p")),
        ],
        &raw(),
        SourceSchema::new(),
    );
    assert!(by_kind(
        &find_repeated_work(&p, &RepeatOptions::default()),
        "identical_logic"
    )
    .is_empty());
}

#[test]
fn repeated_scans_across_readers() {
    let p = mart(
        &[
            ("a", "SELECT id FROM `proj.raw.orders`".to_string()),
            ("b", "SELECT amount FROM `proj.raw.orders`".to_string()),
            (
                "c",
                "SELECT x.id FROM `proj.raw.orders` x JOIN `proj.raw.orders` y ON x.id = y.id"
                    .to_string(),
            ),
        ],
        &raw(),
        SourceSchema::new(),
    );
    let scans = by_kind(
        &find_repeated_work(&p, &RepeatOptions::default()),
        "repeated_scan",
    );
    assert_eq!(scans.len(), 1);
    assert_eq!(scans[0].tables, vec!["proj.raw.orders"]);
    assert_eq!(scans[0].repeats.len(), 4);
    assert_eq!(scans[0].scope, "both");
    assert_eq!(scans[0].certainty, "same_source");
}

fn exact_graph(extra: &[(&str, String)]) -> Pipeline {
    let mut models = vec![
        ("a", format!("WITH base AS ({BASE}) SELECT id FROM base")),
        (
            "b",
            format!("WITH base AS ({BASE}) SELECT amount FROM base"),
        ),
        ("down_a", "SELECT id FROM `proj.mart.a`".to_string()),
        ("down_down", "SELECT id FROM `proj.mart.down_a`".to_string()),
        ("unrelated", "SELECT 1 AS x".to_string()),
    ];
    models.extend(extra.iter().cloned());
    mart(&models, &raw(), SourceSchema::new())
}

fn by_node(p: &SharedLogicProposal) -> BTreeMap<String, Consumer> {
    p.consumers
        .iter()
        .map(|c| (c.node.clone(), c.clone()))
        .collect()
}

fn no_verify() -> SharedLogicOptions {
    SharedLogicOptions {
        verify: false,
        ..SharedLogicOptions::default()
    }
}

#[test]
fn exact_duplicate_lists_edit_sites_and_transitive_readers() {
    let proposals = propose_shared_logic(&exact_graph(&[]), &[], &no_verify());
    assert_eq!(
        proposals.len(),
        1,
        "{:#?}",
        proposals.iter().map(|p| p.to_json()).collect::<Vec<_>>()
    );
    let proposal = &proposals[0];
    assert_eq!(proposal.origin, "exact_duplicate");
    let sites: BTreeSet<(String, String)> = proposal.sites.iter().cloned().collect();
    assert_eq!(
        sites,
        [("proj.mart.a", "cte:base"), ("proj.mart.b", "cte:base")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    );
    let consumers = by_node(proposal);
    assert_eq!(
        consumers.keys().cloned().collect::<BTreeSet<_>>(),
        [
            "proj.mart.a",
            "proj.mart.b",
            "proj.mart.down_a",
            "proj.mart.down_down"
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    );
    assert_eq!(consumers["proj.mart.a"].role, "edit_site");
    assert_eq!(consumers["proj.mart.down_down"].role, "downstream");
    assert_eq!(consumers["proj.mart.down_down"].via, vec!["proj.mart.a"]);
    assert!(proposal.consumers_complete());
    assert!(!proposal.ready());
    let data = proposals_json(&proposals)["proposals"][0].clone();
    assert_eq!(data["kind"], "shared_logic");
    assert_eq!(data["cost_rationale"], "unknown");
    assert_eq!(data["ready"], false);
}

#[test]
fn exact_duplicate_refactor_is_proven_and_ready() {
    let proposals = propose_shared_logic(&exact_graph(&[]), &[], &SharedLogicOptions::default());
    assert_eq!(proposals.len(), 1);
    let proposal = &proposals[0];
    assert!(proposal.ready(), "{:#}", proposal.to_json());
    let data = proposal.to_json();
    let labels: BTreeMap<String, String> = data["consumers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["node"].as_str().unwrap().to_string(),
                c["label"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(labels["proj.mart.a"], "proven");
    assert_eq!(labels["proj.mart.b"], "proven");
    assert_eq!(labels["proj.mart.down_a"], "unchanged");
    assert_eq!(labels["proj.mart.down_down"], "unchanged");
}

#[test]
fn unparseable_model_marks_consumer_list_incomplete() {
    let proposals = propose_shared_logic(
        &exact_graph(&[("broken", "SELECT FROM WHERE ((".to_string())]),
        &[],
        &SharedLogicOptions::default(),
    );
    assert_eq!(proposals.len(), 1);
    assert!(!proposals[0].consumers_complete());
    assert!(proposals[0]
        .incomplete_reasons
        .iter()
        .any(|r| r.contains("broken")));
    assert!(!proposals[0].ready());
    assert!(proposals[0]
        .unready_reasons
        .iter()
        .any(|r| r.contains("incomplete")));
}

#[test]
fn observed_reader_outside_the_project_is_listed() {
    let observed = vec![ObservedRead {
        job_id: "j1".into(),
        creation_time: Some("2026-09-01T00:00:00Z".into()),
        destination: Some("proj.reporting.dash".into()),
        referenced_tables: vec!["proj.mart.a".into()],
        attributes: BTreeMap::new(),
    }];
    let proposals = propose_shared_logic(&exact_graph(&[]), &observed, &no_verify());
    assert!(proposals[0].observed_reads_included);
    assert!(
        proposals[0]
            .consumers
            .iter()
            .any(|c| c.node.contains("dash")),
        "{:#?}",
        proposals[0].consumers
    );
}

#[test]
fn no_repeated_logic_gives_no_proposals() {
    let p = Pipeline::new(
        vec![Model::new(
            Target::new("p", "d", "x"),
            ModelKind::Table,
            "SELECT 1 AS a",
        )],
        vec![],
        SourceSchema::new(),
    );
    assert!(propose_shared_logic(&p, &[], &SharedLogicOptions::default()).is_empty());
}

#[test]
fn reader_cycle_terminates() {
    let p = exact_graph(&[
        ("c1", "SELECT id FROM `proj.mart.c2`".to_string()),
        (
            "c2",
            "SELECT id FROM `proj.mart.c1` UNION ALL SELECT id FROM `proj.mart.a`".to_string(),
        ),
    ]);
    let proposals = propose_shared_logic(&p, &[], &no_verify());
    let nodes = by_node(&proposals[0]);
    assert!(nodes.contains_key("proj.mart.c1") && nodes.contains_key("proj.mart.c2"));
}

#[test]
fn near_duplicate_with_extra_filter_gets_residuals_and_is_verified() {
    let renamed = BASE.replace("o.", "x.").replace("AS o", "AS x");
    let p = mart(
        &[
            (
                "a",
                format!("WITH base AS ({BASE}) SELECT id, amount FROM base"),
            ),
            (
                "b",
                format!("WITH us AS ({renamed} AND c.country = 'US') SELECT id FROM us"),
            ),
            ("reader", "SELECT id FROM `proj.mart.b`".to_string()),
        ],
        &raw(),
        SourceSchema::new(),
    );
    let proposals = propose_shared_logic(&p, &[], &SharedLogicOptions::default());
    let found: Vec<&SharedLogicProposal> = proposals
        .iter()
        .filter(|p| p.origin == "extra_filters")
        .collect();
    assert_eq!(
        found.len(),
        1,
        "{:#?}",
        proposals.iter().map(|p| p.to_json()).collect::<Vec<_>>()
    );
    let proposal = found[0];
    assert_eq!(
        by_node(proposal).keys().cloned().collect::<BTreeSet<_>>(),
        ["proj.mart.a", "proj.mart.b", "proj.mart.reader"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    );
    let site = ("proj.mart.b".to_string(), "cte:us".to_string());
    assert_eq!(
        proposal.residual_filters.get(&site),
        Some(&vec!["country = 'US'".to_string()])
    );
    let after = refactor_sql(proposal, &p.models["proj.mart.b"].sql, &site, None).unwrap();
    assert!(
        after.contains("country = 'US'") && after.contains("_shared"),
        "{after}"
    );
    assert!(proposal.ready(), "{:#}", proposal.to_json());
}

#[test]
fn a_refactor_that_drops_a_filter_is_never_verified() {
    let p = exact_graph(&[]);
    let proposal = propose_shared_logic(&p, &[], &no_verify()).remove(0);
    let mut broken = proposal.clone();
    broken.shared_sql = proposal.shared_sql.replace("o.amount > 0", "o.amount > 1");
    assert_ne!(broken.shared_sql, proposal.shared_sql);
    let result = verify_proposal(&p, &broken);
    assert!(!result.ready());
    assert_ne!(
        result.verification.get("proj.mart.a").map(String::as_str),
        Some("proven")
    );
}

#[test]
fn copies_that_read_a_cte_the_model_defines_are_not_ready() {
    let model = |filter: &str| {
        format!(
            "WITH base AS (SELECT o.id, o.amount, o.status FROM `proj.raw.orders` AS o WHERE {filter}), agg AS (SELECT b.id, b.amount FROM base AS b WHERE b.amount > 5 AND b.status = 'paid' AND b.id > 0) SELECT id FROM agg"
        )
    };
    let p = mart(
        &[("a", model("o.amount > 0")), ("b", model("o.amount > 0"))],
        &raw(),
        SourceSchema::new(),
    );
    let proposals = propose_shared_logic(
        &p,
        &[],
        &SharedLogicOptions {
            min_nodes: 8,
            ..SharedLogicOptions::default()
        },
    );
    assert!(!proposals.is_empty());
    assert!(!proposals
        .iter()
        .any(|p| p.ready() && p.sites.iter().any(|s| s.1.contains("agg"))));
}

fn scalar(subquery: &str, schema: SourceSchema) -> Vec<SharedLogicProposal> {
    let query = |t: &str| format!("SELECT s.x, ({subquery}) AS n FROM `proj.raw.{t}` AS s");
    let p = mart(
        &[("a", query("t")), ("b", query("v"))],
        &[
            ("proj", "raw", "t"),
            ("proj", "raw", "v"),
            ("proj", "raw", "u"),
        ],
        schema,
    );
    propose_shared_logic(&p, &[], &SharedLogicOptions::default())
        .into_iter()
        .filter(|p| p.sites.iter().any(|s| s.1.contains("subquery")))
        .collect()
}

fn scalar_schema() -> SourceSchema {
    common::schema(&[
        ("proj.raw.t", &[("x", "INT64")]),
        ("proj.raw.v", &[("x", "INT64")]),
        ("proj.raw.u", &[("k", "INT64")]),
    ])
}

#[test]
fn correlated_scalar_subquery_is_not_a_ready_shared_table() {
    let proposals = scalar(
        "SELECT COUNT(*) AS n FROM `proj.raw.u` WHERE k = x AND k >= 0",
        scalar_schema(),
    );
    assert!(!proposals.is_empty());
    for p in &proposals {
        assert!(!p.ready());
        assert!(!p.verification.values().any(|v| v == "proven"));
        assert!(
            p.unready_reasons
                .iter()
                .any(|r| r.contains("reads x from the query around it")),
            "{:?}",
            p.unready_reasons
        );
    }
    let without = scalar(
        "SELECT COUNT(*) AS n FROM `proj.raw.u` WHERE k = x AND k >= 0",
        SourceSchema::new(),
    );
    assert!(!without.is_empty() && !without.iter().any(|p| p.ready()));
}

#[test]
fn a_shared_select_that_picks_any_row_is_not_a_ready_shared_table() {
    let proposals = scalar(
        "SELECT ANY_VALUE(k) AS n FROM `proj.raw.u` WHERE k >= 0",
        scalar_schema(),
    );
    assert!(!proposals.is_empty());
    for p in &proposals {
        assert!(!p.ready());
        assert!(
            p.unready_reasons
                .iter()
                .any(|r| r.contains("order-dependent aggregate")),
            "{:?}",
            p.unready_reasons
        );
    }
}

#[test]
fn closed_scalar_subquery_with_known_columns_stays_ready() {
    let proposals = scalar(
        "SELECT COUNT(*) AS n FROM `proj.raw.u` WHERE k >= 0",
        scalar_schema(),
    );
    assert!(!proposals.is_empty());
    assert!(
        proposals.iter().all(|p| p.ready()),
        "{:#?}",
        proposals.iter().map(|p| p.to_json()).collect::<Vec<_>>()
    );
}

// ----------------------------------------------------------------- repeated joins

fn join_items(p: &Pipeline) -> Vec<RepeatedWork> {
    by_kind(
        &find_repeated_work(p, &RepeatOptions::default()),
        "repeated_join",
    )
}

#[test]
fn a_multi_table_join_repeated_across_models_is_one_cluster() {
    // Aliases, filters, projections, join order and the side of each equality differ; the
    // joined tables and keys are the same.
    let p = mart(
        &[
            (
                "a",
                "SELECT o.id FROM `proj.raw.orders` o JOIN `proj.raw.customers` c ON o.customer_id = c.id"
                    .to_string(),
            ),
            (
                "b",
                "SELECT cu.id, ord.amount FROM `proj.raw.customers` AS cu JOIN `proj.raw.orders` AS ord ON cu.id = ord.customer_id WHERE ord.amount > 10"
                    .to_string(),
            ),
            (
                "c",
                "SELECT COUNT(*) AS n FROM `proj.raw.orders` x, `proj.raw.customers` y WHERE y.id = x.customer_id AND x.status = 'paid'"
                    .to_string(),
            ),
        ],
        &raw(),
        SourceSchema::new(),
    );
    let items = join_items(&p);
    assert_eq!(items.len(), 1, "{items:#?}");
    let item = &items[0];
    assert_eq!(item.certainty, "same_source");
    assert_eq!(item.scope, "across_assets");
    assert_eq!(
        item.tables,
        vec![
            "proj.raw.customers".to_string(),
            "proj.raw.orders".to_string()
        ]
    );
    assert_eq!(
        item.join_keys,
        vec!["proj.raw.customers.id = proj.raw.orders.customer_id".to_string()]
    );
    assert_eq!(
        item.models(),
        vec!["proj.mart.a", "proj.mart.b", "proj.mart.c"]
    );
    assert!(item.id.starts_with("rw-join-"));
    assert_eq!(item.to_json()["join_keys"][0], item.join_keys[0]);
    // Single-table behavior is unchanged: the tables are still reported as repeated scans.
    let scans = by_kind(
        &find_repeated_work(&p, &RepeatOptions::default()),
        "repeated_scan",
    );
    assert_eq!(scans.len(), 2, "{scans:#?}");
    // The result is deterministic.
    assert_eq!(
        find_repeated_work(&p, &RepeatOptions::default()),
        find_repeated_work(&p, &RepeatOptions::default())
    );
}

#[test]
fn different_join_keys_or_table_sets_do_not_cluster() {
    let p = mart(
        &[
            (
                "a",
                "SELECT o.id FROM `proj.raw.orders` o JOIN `proj.raw.customers` c ON o.customer_id = c.id"
                    .to_string(),
            ),
            (
                "b",
                "SELECT o.id FROM `proj.raw.orders` o JOIN `proj.raw.customers` c ON o.id = c.id"
                    .to_string(),
            ),
            (
                "c",
                "SELECT o.id FROM `proj.raw.orders` o LEFT JOIN `proj.raw.customers` c ON o.customer_id = c.id"
                    .to_string(),
            ),
            (
                "d",
                "SELECT o.id FROM `proj.raw.orders` o JOIN `other.raw.orders` x ON o.id = x.id"
                    .to_string(),
            ),
        ],
        &raw(),
        SourceSchema::new(),
    );
    assert!(join_items(&p).is_empty(), "{:#?}", join_items(&p));
}

#[test]
fn a_join_repeated_inside_one_model_clusters_by_its_places() {
    let p = mart(
        &[(
            "a",
            "SELECT * FROM (SELECT o.id FROM `proj.raw.orders` o JOIN `proj.raw.customers` c ON o.customer_id = c.id) p JOIN (SELECT c.id FROM `proj.raw.customers` c JOIN `proj.raw.orders` o ON c.id = o.customer_id WHERE o.amount > 5) q ON p.id = q.id"
                .to_string(),
        )],
        &raw(),
        SourceSchema::new(),
    );
    // With the logic detectors out of the way (they already report these two selects as similar
    // logic, which the join cluster then defers to), the join itself is the repeat.
    let items = by_kind(
        &find_repeated_work(
            &p,
            &RepeatOptions {
                min_nodes: 10_000,
                ..RepeatOptions::default()
            },
        ),
        "repeated_join",
    );
    assert_eq!(items.len(), 1, "{items:#?}");
    assert_eq!(items[0].scope, "within_query");
    assert!(
        join_items(&p).is_empty(),
        "already reported as similar logic"
    );
    assert_eq!(items[0].repeats.len(), 2);
    let places: BTreeSet<&str> = items[0]
        .repeats
        .iter()
        .map(|r| r.r#where.as_str())
        .collect();
    assert_eq!(places.len(), 2, "{places:?}");
    assert!(places
        .iter()
        .all(|p| p.starts_with("join of proj.raw.customers, proj.raw.orders (")));
}

#[test]
fn joins_already_reported_as_identical_logic_are_not_reported_twice() {
    let p = mart(
        &[
            ("a", format!("WITH base AS ({BASE}) SELECT id FROM base")),
            (
                "b",
                format!("WITH base AS ({BASE}) SELECT amount FROM base"),
            ),
            (
                "c",
                format!("WITH base AS ({BASE}) SELECT created_at FROM base"),
            ),
        ],
        &raw(),
        SourceSchema::new(),
    );
    let all = find_repeated_work(&p, &RepeatOptions::default());
    assert_eq!(by_kind(&all, "identical_logic").len(), 1, "{all:#?}");
    assert!(by_kind(&all, "repeated_join").is_empty(), "{all:#?}");
}
