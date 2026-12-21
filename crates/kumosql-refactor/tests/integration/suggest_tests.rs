//! `suggest-tests`: ranked read-only checks that unlock conditional refactors, and stand-in
//! hypotheses between root tables. Synthetic projects with invented names, offline.

use std::collections::BTreeMap;

use kumosql_contracts::stand_in::{
    ColumnMapping, KeyColumn, KeyCoverage, StandInContract, StandInMode,
};
use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_prover::smt::Condition;
use kumosql_refactor::test_advice::{
    suggest_tests, Budget, PremiseKey, RecommendationKind, SuggestTestsOptions,
};

fn columns(cols: &[(&str, &str)]) -> indexmap::IndexMap<String, String> {
    cols.iter()
        .map(|(c, t)| (c.to_string(), t.to_string()))
        .collect()
}

fn model(name: &str, sql: &str) -> Model {
    Model::new(Target::new("p", "d", name), ModelKind::Table, sql)
}

/// Near-duplicate pairs that differ by a predicate of a LEFT JOIN: equal when the joined table's
/// key is unique. Three pairs join `dim`, one pair joins `stores`.
fn orders() -> Pipeline {
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.raw.orders".into(),
        columns(&[
            ("id", "INT64"),
            ("k", "INT64"),
            ("region", "STRING"),
            ("amount", "INT64"),
        ]),
    );
    schema.insert(
        "p.raw.dim".into(),
        columns(&[("k", "INT64"), ("name", "STRING")]),
    );
    schema.insert(
        "p.raw.refunds".into(),
        columns(&[("id", "INT64"), ("store", "INT64"), ("amount", "INT64")]),
    );
    schema.insert(
        "p.raw.stores".into(),
        columns(&[("store", "INT64"), ("city", "STRING")]),
    );
    let mut models = Vec::new();
    for region in ["east", "west", "north"] {
        let base = format!(
            "SELECT o.id, o.amount FROM `p.raw.orders` AS o LEFT JOIN `p.raw.dim` AS d ON o.k = d.k{{extra}} WHERE o.region = '{region}'"
        );
        models.push(model(&format!("{region}_a"), &base.replace("{extra}", "")));
        models.push(model(
            &format!("{region}_b"),
            &base.replace("{extra}", " AND d.name IS NOT NULL"),
        ));
    }
    let refunds = "SELECT r.id, r.amount FROM `p.raw.refunds` AS r LEFT JOIN `p.raw.stores` AS s ON r.store = s.store{extra} WHERE r.amount > 0";
    models.push(model("refunds_a", &refunds.replace("{extra}", "")));
    models.push(model(
        "refunds_b",
        &refunds.replace("{extra}", " AND s.city IS NOT NULL"),
    ));
    Pipeline::new(
        models,
        ["orders", "dim", "refunds", "stores"]
            .into_iter()
            .map(|t| Target::new("p", "raw", t))
            .collect::<Vec<_>>(),
        schema,
    )
}

fn premise_options() -> SuggestTestsOptions<'static> {
    SuggestTestsOptions {
        min_nodes: 4,
        discover_stand_ins: false,
        ..SuggestTestsOptions::default()
    }
}

fn unique_on<'a>(
    out: &'a kumosql_refactor::test_advice::SuggestTests,
    table: &str,
) -> Vec<&'a kumosql_refactor::test_advice::Recommendation> {
    out.recommendations
        .iter()
        .filter(|r| matches!(&r.premise, Some(PremiseKey::Unique { table: t, .. }) if t == table))
        .collect()
}

#[test]
fn a_shared_uniqueness_premise_is_deduplicated_and_ranked_first() {
    let pipeline = orders();
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &premise_options());
    let dump = serde_json::to_string_pretty(&out).unwrap();
    let first = &out.recommendations[0];
    assert_eq!(first.kind, RecommendationKind::UniquenessCheck, "{dump}");
    let Some(PremiseKey::Unique { table, columns }) = &first.premise else {
        panic!("{dump}")
    };
    assert_eq!(table, "p.raw.dim", "{dump}");
    assert_eq!(columns, &["k".to_string()]);
    assert_eq!(
        first.unlocks.sole_blocker.near_duplicate_merges, 3,
        "{dump}"
    );
    assert_eq!(first.unlocks.sole_blocker.models, 6, "{dump}");
    assert_eq!(
        first.check_sql,
        Condition::unique("p.raw.dim", columns).check_sql
    );
    // one recommendation per premise: three proofs, one check
    assert_eq!(unique_on(&out, "p.raw.dim").len(), 1, "{dump}");
    let stores = unique_on(&out, "p.raw.stores");
    assert_eq!(stores.len(), 1, "{dump}");
    assert_eq!(stores[0].unlocks.sole_blocker.near_duplicate_merges, 1);
    assert!(first.score > stores[0].score);
    assert_eq!(first.evidence["origin"], "unlocker");
    assert_eq!(first.evidence["parsed"], "typed");
    let draft = first.draft_contract.as_ref().unwrap();
    assert_eq!(draft["format"], "dataform_assertion");
    assert!(kumosql_sql::validate_generated_readonly_query(
        draft["assertion"]["sql"].as_str().unwrap()
    )
    .is_ok());
    assert!(kumosql_sql::validate_generated_readonly_query(&first.check_sql).is_ok());
    assert!(!out.partial);
    assert!(
        out.collected["model_merges"]["conditional"]
            .as_u64()
            .unwrap()
            >= 4
    );
}

#[test]
fn suggest_tests_is_deterministic() {
    let pipeline = orders();
    let a = serde_json::to_string(&suggest_tests(
        &pipeline,
        &BTreeMap::new(),
        &premise_options(),
    ))
    .unwrap();
    let b = serde_json::to_string(&suggest_tests(
        &pipeline,
        &BTreeMap::new(),
        &premise_options(),
    ))
    .unwrap();
    assert_eq!(a, b);
}

#[test]
fn a_tiny_budget_returns_a_partial_result() {
    let pipeline = orders();
    let options = SuggestTestsOptions {
        budget: Budget::from_max_seconds(Some(0.000_001)),
        ..premise_options()
    };
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &options);
    assert!(out.partial);
    assert!(out.skipped.keys().any(|k| k.ends_with("_deadline")));
}

#[test]
fn proved_pairs_yield_no_recommendation() {
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.raw.orders".into(),
        columns(&[("id", "INT64"), ("amount", "INT64")]),
    );
    let pipeline = Pipeline::new(
        [
            model(
                "a",
                "SELECT id, amount FROM `p.raw.orders` WHERE amount > 10",
            ),
            model(
                "b",
                "SELECT o.id, o.amount FROM `p.raw.orders` AS o WHERE o.amount > 10",
            ),
        ],
        vec![Target::new("p", "raw", "orders")],
        schema,
    );
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &premise_options());
    assert_eq!(
        out.total,
        0,
        "{}",
        serde_json::to_string_pretty(&out).unwrap()
    );
}

#[test]
fn selected_collectors_and_kinds_are_honoured() {
    let pipeline = orders();
    let options = SuggestTestsOptions {
        collectors: ["folds".to_string()].into_iter().collect(),
        ..premise_options()
    };
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &options);
    assert_eq!(out.total, 0);
    assert!(!out.collected.contains_key("model_merges"));
    let options = SuggestTestsOptions {
        kinds: [RecommendationKind::NotNullCheck].into_iter().collect(),
        ..premise_options()
    };
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &options);
    assert!(out
        .recommendations
        .iter()
        .all(|r| r.kind == RecommendationKind::NotNullCheck));
}

// ---------------------------------------------------------------------------------- stand-ins

fn routes_columns(extra: bool) -> indexmap::IndexMap<String, String> {
    let mut cols = vec![
        ("route_id", "INT64"),
        ("origin", "STRING"),
        ("destination", "STRING"),
        ("distance_km", "FLOAT64"),
        ("updated_at", "TIMESTAMP"),
    ];
    if extra {
        cols.push(("region", "STRING"));
    }
    columns(&cols)
}

/// Two declarations holding the same routes, read by twin models, and an unrelated one.
fn routes() -> Pipeline {
    let mut schema = SourceSchema::new();
    schema.insert("p.legacy_raw.routes".into(), routes_columns(false));
    schema.insert("p.curated_raw.routes".into(), routes_columns(true));
    schema.insert(
        "p.other_raw.customers".into(),
        columns(&[("customer_id", "INT64"), ("name", "STRING")]),
    );
    let stats = "SELECT origin, COUNT(*) AS n, SUM(distance_km) AS km FROM `{t}` GROUP BY origin";
    let long =
        "SELECT route_id, origin, destination, distance_km FROM `{t}` WHERE distance_km > 500";
    let models = vec![
        model(
            "legacy_route_stats",
            &stats.replace("{t}", "p.legacy_raw.routes"),
        ),
        model("route_stats", &stats.replace("{t}", "p.curated_raw.routes")),
        model(
            "legacy_long_routes",
            &long.replace("{t}", "p.legacy_raw.routes"),
        ),
        model(
            "long_routes",
            &(long.replace("{t}", "p.curated_raw.routes") + " AND origin <> destination"),
        ),
        model(
            "dashboard_feed",
            "SELECT s.origin, s.km, l.route_id FROM `p.d.legacy_route_stats` AS s JOIN `p.d.legacy_long_routes` AS l ON l.origin = s.origin",
        ),
        model(
            "customer_names",
            "SELECT customer_id, name FROM `p.other_raw.customers`",
        ),
    ];
    let mut pipeline = Pipeline::new(
        models,
        vec![
            Target::new("p", "legacy_raw", "routes"),
            Target::new("p", "curated_raw", "routes"),
            Target::new("p", "other_raw", "customers"),
        ],
        schema,
    );
    pipeline
        .source_unique_keys
        .insert("p.curated_raw.routes".into(), vec![vec!["route_id".into()]]);
    pipeline
}

fn discovery_options() -> SuggestTestsOptions<'static> {
    SuggestTestsOptions {
        min_nodes: 4,
        ..SuggestTestsOptions::default()
    }
}

#[test]
fn twin_readers_of_two_declarations_rank_as_a_stand_in_candidate() {
    let pipeline = routes();
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &discovery_options());
    let dump = serde_json::to_string_pretty(&out).unwrap();
    let stand_ins: Vec<_> = out
        .recommendations
        .iter()
        .filter(|r| r.kind == RecommendationKind::StandInCandidate)
        .collect();
    assert_eq!(stand_ins.len(), 1, "{dump}");
    let rec = stand_ins[0];
    assert_eq!(out.recommendations[0].id, rec.id, "{dump}");
    assert!(rec.id.starts_with("si-"));
    let evidence = &rec.evidence;
    assert_eq!(evidence["stand_in"], "p.legacy_raw.routes", "{dump}");
    assert_eq!(evidence["canonical"], "p.curated_raw.routes");
    assert_eq!(evidence["direction_basis"], "name_tokens");
    assert_eq!(evidence["hypothesis"], true);
    assert!(evidence["twins"].as_f64().unwrap() > 0.0, "{dump}");
    let kinds: Vec<&str> = evidence["twin_pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["kind"].as_str().unwrap())
        .collect();
    assert!(kinds.contains(&"congruent"), "{dump}");
    assert!(kinds.contains(&"near"), "{dump}");
    assert!(rec.confidence >= 0.8, "{dump}");
    assert_eq!(rec.unlocks.sole_blocker.stand_in_replacements, 2, "{dump}");
    assert!(rec.unlocks.sole_blocker.twin_merges >= 1);
    assert!(rec.unlocks.sole_blocker.downstream_models >= 1, "{dump}");
    assert!(kumosql_sql::validate_generated_readonly_query(&rec.check_sql).is_ok());

    let draft = rec.draft_contract.as_ref().unwrap();
    assert_eq!(draft["schema"], "kumosql/stand-in/v1");
    let contract =
        StandInContract::from_json(&serde_json::to_string(&draft["document"]).unwrap()).unwrap();
    contract.validate().unwrap();
    assert_eq!(contract.mode, StandInMode::Equivalent);
    assert_eq!(contract.key_coverage, KeyCoverage::Exact);
    assert_eq!(contract.keys, vec![KeyColumn::Same("route_id".into())]);
    let mapped: Vec<&str> = contract
        .column_map
        .iter()
        .map(|m| m.stand_in.as_str())
        .collect();
    assert_eq!(
        mapped,
        ["destination", "distance_km", "origin", "updated_at"]
    );
    assert_eq!(contract.violation_sql().unwrap(), rec.check_sql);
    assert!(contract
        .description
        .as_deref()
        .unwrap()
        .starts_with("Unverified suggestion from kumosql suggest-tests"));
    // the unrelated declaration pairs with nothing
    assert!(!dump.contains("p.other_raw.customers"), "{dump}");
}

#[test]
fn discovery_can_be_turned_off_and_raises_its_confidence_gate() {
    let pipeline = routes();
    let off = SuggestTestsOptions {
        discover_stand_ins: false,
        ..discovery_options()
    };
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &off);
    assert!(out.stand_in_discovery.is_none());
    assert!(out
        .recommendations
        .iter()
        .all(|r| r.kind != RecommendationKind::StandInCandidate));
    let strict = SuggestTestsOptions {
        min_confidence: 0.99,
        ..discovery_options()
    };
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &strict);
    assert_eq!(out.total, 0);
    assert_eq!(
        out.skipped.get("stand_in_discovery_below_min_confidence"),
        Some(&1)
    );
}

#[test]
fn a_supplied_contract_pair_is_not_discovered_again() {
    let pipeline = routes();
    let contracts = vec![StandInContract {
        id: "routes".into(),
        stand_in: "p.legacy_raw.routes".into(),
        canonical: "p.curated_raw.routes".into(),
        mode: StandInMode::Equivalent,
        key_coverage: KeyCoverage::Subset,
        keys: vec![KeyColumn::Same("route_id".into())],
        column_map: ["origin", "destination", "distance_km"]
            .iter()
            .map(|c| ColumnMapping {
                stand_in: c.to_string(),
                canonical: c.to_string(),
                ..Default::default()
            })
            .collect(),
        ..StandInContract::default()
    }];
    let options = SuggestTestsOptions {
        stand_ins: &contracts,
        ..discovery_options()
    };
    // no project files: the supplied-contract collector says so, and discovery skips the pair
    let out = suggest_tests(&pipeline, &BTreeMap::new(), &options);
    assert!(out
        .recommendations
        .iter()
        .all(|r| r.kind != RecommendationKind::StandInCandidate));
    assert_eq!(
        out.skipped.get("stand_in_discovery_already_declared"),
        Some(&1)
    );
    assert!(out
        .notes
        .iter()
        .any(|n| n.starts_with("supplied_stand_ins")));
}

fn wrapper_and_overlap_project() -> (Pipeline, BTreeMap<String, String>) {
    let mut files = BTreeMap::new();
    files.insert(
        "workflow_settings.yaml".into(),
        "defaultProject: p\ndefaultDataset: d\n".into(),
    );
    files.insert(
        "definitions/sources/raw_routes.sqlx".into(),
        "config { type: \"declaration\", schema: \"raw_ops\", name: \"routes\", columns: { route_id: \"INT64\", origin: \"STRING\", dest: \"STRING\", service_date: \"DATE\", active: \"BOOL\" } }\n".into(),
    );
    files.insert(
        "definitions/sources/cal_legacy.sqlx".into(),
        "config { type: \"declaration\", schema: \"raw\", name: \"calendar_legacy\", columns: { cal_date: \"DATE\", fiscal_week: \"INT64\" } }\n".into(),
    );
    files.insert(
        "definitions/sources/cal_curated.sqlx".into(),
        "config { type: \"declaration\", schema: \"curated\", name: \"calendar\", columns: { cal_date: \"DATE\", fiscal_week: \"INT64\" } }\n".into(),
    );
    files.insert(
        "definitions/stg_a_routes.sqlx".into(),
        "config { type: \"table\", schema: \"stg_src\", name: \"routes\" }\nSELECT route_id, origin, dest, service_date FROM ${ref(\"raw_ops\", \"routes\")} WHERE active = TRUE\n".into(),
    );
    files.insert(
        "definitions/stg_b_routes.sqlx".into(),
        "config { type: \"view\", schema: \"stg_alt\", name: \"routes\" }\nSELECT route_id, origin, dest, service_date FROM ${ref(\"raw_ops\", \"routes\")} WHERE active = TRUE QUALIFY ROW_NUMBER() OVER (PARTITION BY route_id ORDER BY service_date DESC) = 1\n".into(),
    );
    files.insert(
        "definitions/ops_route_base.sqlx".into(),
        "config { type: \"table\", schema: \"ops\", name: \"route_base\" }\nWITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref(\"stg_src\", \"routes\")} AS r)\nSELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b LEFT JOIN ${ref(\"raw\", \"calendar_legacy\")} AS c ON b.service_date = c.cal_date\n".into(),
    );
    files.insert(
        "definitions/rpt_base_route.sqlx".into(),
        "config { type: \"table\", schema: \"rpt\", name: \"base_route\" }\nWITH base AS (SELECT r.route_id, r.origin, r.dest, r.service_date FROM ${ref(\"stg_alt\", \"routes\")} AS r)\nSELECT b.route_id, b.origin, b.dest, b.service_date, c.fiscal_week FROM base AS b LEFT JOIN ${ref(\"curated\", \"calendar\")} AS c ON b.service_date = c.cal_date\n".into(),
    );
    files.insert(
        "definitions/mart_ops.sqlx".into(),
        "config { type: \"table\", schema: \"mart\", name: \"ops_summary\" }\nSELECT route_id, origin, fiscal_week FROM ${ref(\"ops\", \"route_base\")}\n".into(),
    );
    let pipeline = kumosql_pipeline::loader::load_from_files(&files, None).unwrap();
    (pipeline, files)
}

#[test]
fn wrapper_stand_ins_and_model_overlaps_rank_with_downstream_impact() {
    let (pipeline, files) = wrapper_and_overlap_project();
    let consumers = |model: &str| -> Vec<(String, f64)> {
        if model == "p.ops.route_base" {
            vec![("ops_dashboard".into(), 5.0)]
        } else {
            Vec::new()
        }
    };
    let options = SuggestTestsOptions {
        min_nodes: 4,
        consumers: Some(&consumers),
        ..SuggestTestsOptions::default()
    };
    let first = suggest_tests(&pipeline, &files, &options);
    let second = suggest_tests(&pipeline, &files, &options);
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );

    let wrapper = first
        .recommendations
        .iter()
        .find(|r| {
            r.kind == RecommendationKind::StandInCandidate
                && r.evidence["stand_in"] == "p.stg_src.routes"
                && r.evidence["canonical"] == "p.raw_ops.routes"
        })
        .unwrap_or_else(|| panic!("expected wrapper stand-in in {:?}", first.recommendations));
    assert_eq!(wrapper.evidence["direction_basis"], "wrapper");
    assert_eq!(wrapper.evidence["relationship"], "wrapper_vs_root");
    assert_eq!(wrapper.evidence["hypothesis"], true);
    assert!(kumosql_sql::validate_generated_readonly_query(&wrapper.check_sql).is_ok());
    assert!(wrapper.unlocks.sole_blocker.stand_in_replacements >= 1);

    let overlap = first
        .recommendations
        .iter()
        .find(|r| r.kind == RecommendationKind::ModelOverlapCandidate)
        .unwrap_or_else(|| panic!("expected model overlap in {:?}", first.recommendations));
    assert!(overlap.id.starts_with("mo-"));
    assert_eq!(overlap.evidence["hypothesis"], true);
    assert_eq!(
        overlap.evidence["models"],
        serde_json::json!(["p.ops.route_base", "p.rpt.base_route"])
    );
    assert_eq!(overlap.unlocks.sole_blocker.model_overlaps, 1);
    assert!(overlap.unlocks.sole_blocker.downstream_models >= 1);
    assert_eq!(overlap.unlocks.sole_blocker.consumers, 1);
    assert!(kumosql_sql::validate_generated_readonly_query(&overlap.check_sql).is_ok());
}
