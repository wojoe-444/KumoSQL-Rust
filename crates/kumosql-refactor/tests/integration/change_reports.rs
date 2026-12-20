//! Change reports between two snapshots, the CI check rendered from them, and query sources.

use kumosql_pipeline::{Model, ModelKind, Pipeline, SourceSchema, Target};
use kumosql_refactor::catalogs::Owned;
use kumosql_refactor::change_report::{
    build_change_report, contract_delta, normalize_cost, ReportOptions,
};
use kumosql_refactor::ci_check::{
    build_check, conclude, render_comment, report_of, summarize, MARKER,
};
use kumosql_refactor::live_insights;
use kumosql_refactor::query_sources::{ObservedReadsSource, RepoFilesSource, SourceRegistry};
use serde_json::{json, Value};

fn schema(columns: &[&str]) -> SourceSchema {
    let mut schema = SourceSchema::new();
    schema.insert(
        "p.raw.orders".into(),
        columns
            .iter()
            .map(|c| (c.to_string(), "STRING".to_string()))
            .collect(),
    );
    schema
}

fn snapshot(models: Vec<(&str, ModelKind, &str)>, columns: &[&str]) -> Pipeline {
    Pipeline::new(
        models.into_iter().map(|(name, kind, sql)| {
            Model::new(Target::new("p", "d", name), kind, sql)
                .with_path(format!("definitions/{name}.sqlx"))
        }),
        vec![Target::new("p", "raw", "orders")],
        schema(columns),
    )
}

fn change<'a>(report: &'a Value, model: &str) -> &'a Value {
    report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["model"] == model)
        .unwrap_or_else(|| panic!("{model}: {report}"))
}

#[test]
fn reports_label_each_changed_model() {
    let base = snapshot(
        vec![
            (
                "a",
                ModelKind::View,
                "SELECT id, status FROM `p.raw.orders` WHERE 1 = 1",
            ),
            ("b", ModelKind::Table, "SELECT id FROM `p.d.a`"),
            ("gone", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
            ("same", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
            (
                "wider",
                ModelKind::Table,
                "SELECT id FROM `p.raw.orders` WHERE status = 'x'",
            ),
        ],
        &["id", "status"],
    );
    let head = snapshot(
        vec![
            (
                "a",
                ModelKind::View,
                "SELECT id, status FROM `p.raw.orders`",
            ),
            ("b", ModelKind::Table, "SELECT id FROM `p.d.a`"),
            ("new", ModelKind::View, "SELECT id FROM `p.d.b`"),
            ("same", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
            ("wider", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
        ],
        &["id", "status"],
    );
    let mut options = ReportOptions {
        generated_at: Some("2026-01-01T00:00:00Z".into()),
        title: Some("main → feature".into()),
        skip_overlaps: true,
        ..ReportOptions::default()
    };
    options.costs.insert(
        "d.a".into(),
        json!({"basis": "estimate", "before": 10, "after": 4}),
    );
    options.owned = Some((Owned::everything(), Owned::everything()));
    let report = build_change_report(&base, &head, &options);
    assert_eq!(report["title"], json!("main → feature"));
    assert_eq!(report["generated_at"], json!("2026-01-01T00:00:00Z"));
    let a = change(&report, "d.a");
    assert_eq!(a["kind"], json!("modified"));
    assert_eq!(a["verification"]["label"], json!("proven"), "{a}");
    assert_eq!(
        a["cost"],
        json!({"basis": "estimate", "before": 10, "after": 4})
    );
    assert_eq!(a["consumers"]["models"], json!(["d.b", "d.new"]));
    assert_eq!(a["owned"], json!(true));
    let wider = change(&report, "d.wider");
    assert_ne!(
        wider["verification"]["label"],
        json!("proven"),
        "dropping a filter is not proven"
    );
    assert_eq!(wider["cost"]["basis"], json!("unavailable"));
    assert!(
        wider["cost"]["missing_input"]
            .as_str()
            .is_some_and(|m| m.contains("before and an after figure")),
        "{wider}"
    );
    // every unproven label says why, where and what would settle it
    for model in ["d.wider", "d.new", "d.gone"] {
        let verification = &change(&report, model)["verification"];
        let label = verification["label"].as_str().unwrap();
        // a refuted pair is a decided difference, not an unknown
        let refuted = verification.to_string().contains("witnessed_difference");
        if matches!(label, "unproven" | "planner_checked") && !refuted {
            let reason = &verification["unknown_reason"];
            assert!(reason["code"].is_string(), "{model}: {verification}");
            assert!(!reason["location"]["scope"].as_str().unwrap().is_empty());
            assert!(!reason["resolution"]["detail"].as_str().unwrap().is_empty());
        }
    }
    assert_eq!(change(&report, "d.new")["kind"], json!("added"));
    assert_eq!(change(&report, "d.gone")["kind"], json!("removed"));
    assert_eq!(
        change(&report, "d.gone")["verification"]["label"],
        json!("unproven")
    );
    assert!(
        report["changes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["model"] != "d.same"),
        "unchanged models are left out"
    );
}

#[test]
fn identical_text_with_a_moved_contract_is_unproven() {
    let base = snapshot(
        vec![("s", ModelKind::View, "SELECT * FROM `p.raw.orders`")],
        &["id"],
    );
    let head = snapshot(
        vec![("s", ModelKind::View, "SELECT * FROM `p.raw.orders`")],
        &["id", "extra"],
    );
    let report = build_change_report(
        &base,
        &head,
        &ReportOptions {
            skip_overlaps: true,
            ..ReportOptions::default()
        },
    );
    let s = change(&report, "d.s");
    assert_eq!(s["verification"]["label"], json!("unproven"));
    assert!(
        s["verification"]["reason"]
            .as_str()
            .unwrap()
            .contains("output columns added extra"),
        "{s}"
    );
    assert_eq!(s["contract"]["columns_added"], json!(["extra"]));
    let delta = contract_delta(
        &json!({"columns": ["a", "b"], "lineage": {}, "reads": []}),
        &json!({"columns": ["b", "a"], "lineage": {}, "reads": []}),
    );
    assert_eq!(delta["columns_reordered"], json!(true));
}

#[test]
fn definition_changes_block_a_proof() {
    let base = snapshot(
        vec![(
            "t",
            ModelKind::Table,
            "SELECT id FROM `p.raw.orders` WHERE 1 = 1",
        )],
        &["id"],
    );
    let head = snapshot(
        vec![("t", ModelKind::View, "SELECT id FROM `p.raw.orders`")],
        &["id"],
    );
    let report = build_change_report(
        &base,
        &head,
        &ReportOptions {
            skip_overlaps: true,
            ..ReportOptions::default()
        },
    );
    let t = change(&report, "d.t");
    assert_eq!(t["verification"]["label"], json!("unproven"));
    assert!(
        t["verification"]["reason"]
            .as_str()
            .unwrap()
            .contains("kind changed"),
        "{t}"
    );
}

#[test]
fn costs_are_validated() {
    // an unavailable cost names the missing input
    let none = normalize_cost(None).unwrap();
    assert_eq!(none["basis"], json!("unavailable"));
    assert!(none["missing_input"]
        .as_str()
        .unwrap()
        .contains("no cost figures"));
    let figureless = normalize_cost(Some(&json!({"basis": "measured"}))).unwrap();
    assert_eq!(figureless["basis"], json!("unavailable"));
    assert!(figureless["missing_input"]
        .as_str()
        .unwrap()
        .contains("neither a before nor an after"));
    assert!(normalize_cost(Some(&json!({"basis": "guess", "before": 1}))).is_err());
    assert!(normalize_cost(Some(&json!({"basis": "measured", "before": "1"}))).is_err());
}

#[test]
fn overlaps_are_advisory_and_attached_to_changed_models() {
    let base = snapshot(
        vec![("a", ModelKind::Table, "SELECT id FROM `p.raw.orders`")],
        &["id", "status"],
    );
    let head = snapshot(
        vec![
            ("a", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
            ("copy", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
        ],
        &["id", "status"],
    );
    let report = build_change_report(&base, &head, &ReportOptions::default());
    let copy = change(&report, "d.copy");
    assert!(
        copy["overlaps"]["status"] == json!("ok")
            || copy["overlaps"]["status"] == json!("unavailable"),
        "{copy}"
    );
}

fn report(changes: Value, diagnostics: Value) -> Value {
    json!({"title": "t", "base": "main", "head": "feature", "changes": changes, "diagnostics": diagnostics})
}

fn entry(model: &str, label: &str, complete: bool) -> Value {
    json!({"model": model, "kind": "modified", "verification": {"label": label, "reason": format!("{label} | reason")},
           "cost": {"basis": "measured", "before": 2.5, "after": 1}, "consumers": {"models": ["x"], "complete": complete}})
}

#[test]
fn the_ci_check_is_conservative() {
    assert_eq!(conclude(None, false), "neutral");
    assert_eq!(
        conclude(
            Some(&report(json!([entry("a", "proven", true)]), json!([]))),
            false
        ),
        "success"
    );
    assert_eq!(
        conclude(
            Some(&report(json!([entry("a", "proven", false)]), json!([]))),
            false
        ),
        "neutral"
    );
    assert_eq!(
        conclude(
            Some(&report(json!([entry("a", "unproven", true)]), json!([]))),
            false
        ),
        "neutral"
    );
    assert_eq!(
        conclude(
            Some(&report(json!([entry("a", "unproven", true)]), json!([]))),
            true
        ),
        "failure"
    );
    assert_eq!(
        conclude(
            Some(&report(json!([entry("a", "failed", true)]), json!([]))),
            false
        ),
        "failure"
    );
    assert_eq!(
        conclude(
            Some(&report(
                json!([entry("a", "proven", true)]),
                json!([{"asset": "x", "message": "y"}])
            )),
            false
        ),
        "neutral"
    );
    assert_eq!(
        conclude(
            Some(&report(
                json!([{"verification": {"label": "bogus"}}]),
                json!([])
            )),
            false
        ),
        "neutral"
    );
    let r = report(
        json!([
            entry("a", "proven", true),
            entry("b", "unproven", false),
            entry("c", "unchanged", true)
        ]),
        json!([{"asset": "m", "message": "bad | text"}]),
    );
    assert_eq!(
        summarize(Some(&r)),
        "2 changed models · 1 proven · 1 unproven · 1 diagnostic"
    );
    let check = build_check(Some(&r), false);
    assert_eq!(check["check_name"], json!("KumoSQL change report"));
    let comment = render_comment(Some(&r), false);
    assert!(comment.starts_with(MARKER));
    assert!(comment.contains("### KumoSQL change report: Needs attention"));
    assert!(comment.contains("| `a`") || comment.contains("| a |"));
    assert!(comment.contains("2.5 to 1 (measured)"));
    assert!(
        comment.contains("unproven \\| reason"),
        "pipes are escaped: {comment}"
    );
    assert!(comment.contains("x (list may be incomplete)"));
    assert!(comment.contains("1 model unchanged."));
    assert!(comment.contains("#### Could not be analyzed"));
    assert!(comment.contains("missing evidence is never counted as a pass"));
    let missing = render_comment(None, false);
    assert!(missing.contains("This is not a pass."));
    assert_eq!(
        report_of(&json!({"report": {"changes": []}})).unwrap(),
        &json!({"changes": []})
    );
    let passed = render_comment(
        Some(&report(json!([entry("a", "proven", true)]), json!([]))),
        false,
    );
    assert!(passed.contains(": Passed") && !passed.contains("never counted"));
}

#[test]
fn query_sources_are_enabled_only_when_every_asset_matches() {
    let p = snapshot(
        vec![("a", ModelKind::Table, "SELECT id FROM `p.raw.orders`")],
        &["id"],
    );
    let mut registry = SourceRegistry::new();
    registry
        .register(Box::new(ObservedReadsSource::new(vec![json!({"job_id": "1", "destination_table": "p.d.a", "referenced_tables": ["p.raw.orders"]})], "Jobs")))
        .unwrap();
    registry
        .register(Box::new(RepoFilesSource::new(
            vec![
                "definitions/a.sqlx".into(),
                "definitions/missing.sqlx".into(),
            ],
            "Repo",
        )))
        .unwrap();
    assert!(registry
        .register(Box::new(RepoFilesSource::new(vec![], "Repo")))
        .is_err());
    let statuses = registry.evaluate(&p);
    assert!(statuses[0].enabled());
    assert_eq!(statuses[0].matched(), Some(1.0));
    assert!(!statuses[1].enabled());
    assert_eq!(statuses[1].assets_unmatched(), 1);
    assert_eq!(
        registry.to_json(&p)[1]["unmatched_samples"],
        json!(["definitions/missing.sqlx"])
    );
    let sources = live_insights::sources(&p, "acme", false, &[]);
    assert_eq!(sources[1]["state"], json!("not_enabled"));
    let payload = live_insights::changes_payload(
        Some(&report(json!([entry("a", "proven", true)]), json!([]))),
        vec![],
        sources,
    );
    assert_eq!(payload["ci"]["conclusion"], json!("success"));
    assert_eq!(payload["evidence_coverage"]["proven"], json!(1));
}

// ---------------------------------------------------------------------------- change classes

fn model(name: &str, kind: ModelKind, sql: &str) -> Model {
    Model::new(Target::new("p", "d", name), kind, sql).with_path(format!("definitions/{name}.sqlx"))
}

fn pipeline_with(models: Vec<Model>, columns: &[&str]) -> Pipeline {
    Pipeline::new(
        models,
        vec![Target::new("p", "raw", "orders")],
        schema(columns),
    )
}

fn pipeline(models: Vec<Model>) -> Pipeline {
    pipeline_with(models, &["id", "status", "amount"])
}

/// The class of the only change of a report between two one-model snapshots, with the number of
/// prover runs the report made.
fn classified(base: Model, head: Model) -> (Value, usize) {
    let runs = std::sync::atomic::AtomicUsize::new(0);
    let report = build_change_report(
        &pipeline(vec![base]),
        &pipeline(vec![head]),
        &ReportOptions {
            skip_overlaps: true,
            prover_runs: Some(&runs),
            ..ReportOptions::default()
        },
    );
    let changes = report["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1, "{report}");
    (
        changes[0].clone(),
        runs.load(std::sync::atomic::Ordering::SeqCst),
    )
}

const ORDERS: &str = "SELECT id, amount FROM `p.raw.orders` WHERE amount > 10";

#[test]
fn a_description_edit_is_config_only_and_never_runs_the_prover() {
    let base = model("o", ModelKind::Table, ORDERS);
    let mut head = model("o", ModelKind::Table, ORDERS);
    head.description = Some("Orders above the floor".into());
    head.tags = vec!["finance".into()];
    let (change, runs) = classified(base, head);
    assert_eq!(runs, 0, "{change}");
    assert_eq!(change["class"], json!("config_only"), "{change}");
    assert_eq!(
        change["class_evidence"]["changed"],
        json!(["description", "tags"])
    );
    assert_eq!(change["class_evidence"]["prover_run"], json!(false));
    assert_eq!(
        change["class_evidence"]["sql"],
        json!("identical_after_normalization")
    );
    assert_eq!(change["verification"]["label"], json!("unchanged"));
    assert!(change["verification"]["checks"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn assertions_and_layout_with_a_config_change_stay_config_only() {
    let base = model("o", ModelKind::Table, ORDERS);
    let mut head = model(
        "o",
        ModelKind::Table,
        "select id,\n       amount\nfrom `p.raw.orders`\nwhere amount > 10",
    );
    head.non_null = vec!["id".into()];
    let (change, runs) = classified(base, head);
    assert_eq!(runs, 0, "{change}");
    assert_eq!(change["class"], json!("config_only"), "{change}");
    assert_eq!(change["class_evidence"]["changed"], json!(["assertions"]));
}

#[test]
fn a_config_edit_together_with_a_query_change_is_not_config_only() {
    let base = model("o", ModelKind::Table, ORDERS);
    let mut head = model(
        "o",
        ModelKind::Table,
        "SELECT id, amount FROM `p.raw.orders`",
    );
    head.description = Some("now all orders".into());
    let (change, runs) = classified(base, head);
    assert!(runs > 0);
    assert_ne!(change["class"], json!("config_only"), "{change}");
}

#[test]
fn a_changed_where_predicate_is_a_behavior_change_with_the_predicate_diff() {
    let base = model("o", ModelKind::Table, ORDERS);
    let head = model(
        "o",
        ModelKind::Table,
        "SELECT id, amount FROM `p.raw.orders` WHERE amount > 100",
    );
    let (change, _) = classified(base, head);
    assert_eq!(change["class"], json!("behavior_change"), "{change}");
    let evidence = &change["class_evidence"];
    assert_eq!(
        evidence["predicate_changes"],
        json!([{"in": "main query", "clause": "where", "before": "amount > ?", "after": "amount > ?"}]),
        "{evidence}"
    );
    assert!(!evidence["bases"].as_array().unwrap().is_empty());
    assert!(evidence["affected_rows"].is_string(), "{evidence}");
}

#[test]
fn a_proven_rewrite_is_a_refactor_with_its_assumption_categories() {
    let base = model(
        "o",
        ModelKind::Table,
        "SELECT id, amount FROM `p.raw.orders` WHERE amount > 10 AND 1 = 1",
    );
    let head = model("o", ModelKind::Table, ORDERS);
    let (change, runs) = classified(base, head);
    assert!(runs > 0);
    assert_eq!(change["verification"]["label"], json!("proven"), "{change}");
    assert_eq!(change["class"], json!("refactor"), "{change}");
    let evidence = &change["class_evidence"];
    assert_eq!(evidence["admitted"], json!(true));
    assert_eq!(
        evidence["assumption_categories"],
        json!(["universal"]),
        "{evidence}"
    );
    assert_eq!(evidence["proof_methods"], json!(["canonical"]));
}

#[test]
fn an_execution_setting_change_is_a_behavior_change_with_the_setting_named() {
    let base = model("o", ModelKind::Table, ORDERS);
    let mut head = model("o", ModelKind::Table, ORDERS);
    head.disabled = true;
    let (change, _) = classified(base, head);
    assert_eq!(change["class"], json!("behavior_change"), "{change}");
    assert_eq!(
        change["class_evidence"]["definition_changed"],
        json!(["disabled"])
    );
    assert_eq!(
        change["class_evidence"]["bases"],
        json!(["execution_settings"])
    );
}

#[test]
fn a_moved_output_contract_names_the_affected_columns() {
    let sql = "SELECT * FROM `p.raw.orders`";
    let base = pipeline(vec![model("s", ModelKind::View, sql)]);
    let other = pipeline_with(
        vec![model("s", ModelKind::View, sql)],
        &["id", "status", "amount", "extra"],
    );
    let report = build_change_report(
        &base,
        &other,
        &ReportOptions {
            skip_overlaps: true,
            ..ReportOptions::default()
        },
    );
    let change = change(&report, "d.s");
    assert_eq!(change["class"], json!("behavior_change"), "{change}");
    assert_eq!(
        change["class_evidence"]["affected_columns"],
        json!(["extra"])
    );
}

#[test]
fn only_modified_models_are_classified() {
    let base = pipeline(vec![model("gone", ModelKind::Table, ORDERS)]);
    let head = pipeline(vec![model("new", ModelKind::Table, ORDERS)]);
    let report = build_change_report(
        &base,
        &head,
        &ReportOptions {
            skip_overlaps: true,
            ..ReportOptions::default()
        },
    );
    for c in report["changes"].as_array().unwrap() {
        assert!(c.get("class").is_none(), "{c}");
    }
}

#[test]
fn an_unproven_change_with_no_evidence_of_a_difference_is_unclassified() {
    // the prover has no rule for either pattern: nothing says the rows differ
    let base = model(
        "o",
        ModelKind::Table,
        "SELECT id FROM `p.raw.orders` WHERE REGEXP_CONTAINS(status, r'^a')",
    );
    let head = model(
        "o",
        ModelKind::Table,
        "SELECT id FROM `p.raw.orders` WHERE REGEXP_CONTAINS(status, r'^b')",
    );
    let (change, _) = classified(base, head);
    assert_eq!(change["verification"]["label"], json!("unproven"));
    assert_eq!(change["class"], json!("unclassified"), "{change}");
    let evidence = &change["class_evidence"];
    assert_eq!(
        evidence["unknown_reason"],
        change["verification"]["unknown_reason"]
    );
    assert_eq!(evidence["unknown_reason"]["code"], json!("missing_rule"));
    // the predicate diff is still shown, as text, without claiming a difference
    assert_eq!(evidence["predicate_changes"][0]["clause"], json!("where"));
    assert!(evidence.get("bases").is_none());
}

#[test]
fn a_proof_the_policy_does_not_admit_is_not_a_refactor() {
    // proven only under an assumption about float aggregation order that nothing authorizes
    let base = model(
        "o",
        ModelKind::Table,
        "SELECT id, SUM(amount) s FROM `p.raw.orders` GROUP BY id",
    );
    let head = model(
        "o",
        ModelKind::Table,
        "SELECT id, SUM(amount) s FROM `p.raw.orders` GROUP BY 1",
    );
    let (change, _) = classified(base, head);
    assert_ne!(change["verification"]["label"], json!("proven"), "{change}");
    assert_eq!(change["class"], json!("unclassified"), "{change}");
    assert!(change["class_evidence"]["unknown_reason"]["code"].is_string());
}

#[test]
fn every_modified_model_has_exactly_one_known_class() {
    let base = pipeline(vec![
        model("a", ModelKind::Table, ORDERS),
        model("b", ModelKind::Table, ORDERS),
        model("c", ModelKind::Table, ORDERS),
    ]);
    let mut described = model("a", ModelKind::Table, ORDERS);
    described.description = Some("x".into());
    let head = pipeline(vec![
        described,
        model(
            "b",
            ModelKind::Table,
            "SELECT id, amount FROM `p.raw.orders` WHERE amount > 11",
        ),
        model(
            "c",
            ModelKind::Table,
            "SELECT id, amount FROM `p.raw.orders` WHERE amount > 10 AND TRUE",
        ),
    ]);
    let report = build_change_report(
        &base,
        &head,
        &ReportOptions {
            skip_overlaps: true,
            ..ReportOptions::default()
        },
    );
    let mut classes = Vec::new();
    for c in report["changes"].as_array().unwrap() {
        let class = c["class"].as_str().unwrap_or_else(|| panic!("{c}"));
        assert!(kumosql_refactor::change_report::CLASSES.contains(&class));
        assert!(c["class_evidence"]["reason"].is_string(), "{c}");
        classes.push(class.to_string());
    }
    classes.sort();
    assert_eq!(classes, ["behavior_change", "config_only", "refactor"]);
}

// ---------------------------------------------------------------------------- compiled input

/// A raw file whose text still holds template syntax the verifier cannot read.
const TEMPLATE: &str =
    "config { type: \"table\" }\nSELECT id, ${helper.today()} AS d FROM ${ref(\"orders\")}";

fn compiled_snapshot(models: &[(&str, ModelKind, &str)], compiled: bool) -> Pipeline {
    let mut pipeline = snapshot(models.to_vec(), &["id", "status"]);
    if compiled {
        pipeline.compiled_keys = pipeline.models.keys().cloned().collect();
    }
    pipeline
}

fn compiled_report(compiled: bool) -> Value {
    let texts: std::collections::BTreeMap<String, String> =
        [("definitions/a.sqlx".to_string(), TEMPLATE.to_string())].into();
    let base = compiled_snapshot(
        &[(
            "a",
            ModelKind::Table,
            "SELECT id, CURRENT_DATE() AS d FROM `p.raw.orders` WHERE 1 = 1",
        )],
        compiled,
    );
    let head = compiled_snapshot(
        &[(
            "a",
            ModelKind::Table,
            "SELECT id, CURRENT_DATE() AS d FROM `p.raw.orders`",
        )],
        compiled,
    );
    build_change_report(
        &base,
        &head,
        &ReportOptions {
            base_texts: Some(&texts),
            head_texts: Some(&texts),
            skip_overlaps: true,
            ..ReportOptions::default()
        },
    )
}

#[test]
fn a_compiled_model_is_verified_on_its_sql_not_the_raw_text() {
    // the raw text is the same on both sides, so without a graph the SQL change goes unseen
    assert_eq!(compiled_report(false)["changes"], json!([]));
    // with one, the compiled queries are compared and a proof is attempted
    let report = compiled_report(true);
    let verification = &change(&report, "d.a")["verification"];
    assert!(
        !verification["checks"].as_array().unwrap().is_empty(),
        "{verification}"
    );
    assert_ne!(
        verification["unknown_reason"]["code"],
        json!("masked_template"),
        "{verification}"
    );
}

#[test]
fn consumers_list_assertions_apart_and_give_reasons() {
    let models = [
        ("a", ModelKind::Table, "SELECT id FROM `p.raw.orders`"),
        ("b", ModelKind::Table, "SELECT id FROM `p.d.a`"),
        (
            "a_ok",
            ModelKind::Assertion,
            "SELECT id FROM `p.d.a` WHERE id < 0",
        ),
    ];
    let base = compiled_snapshot(&models, false);
    let mut changed = models;
    changed[0].2 = "SELECT id FROM `p.raw.orders` WHERE 1 = 1";
    let head = compiled_snapshot(&changed, false);
    let report = build_change_report(
        &base,
        &head,
        &ReportOptions {
            skip_overlaps: true,
            ..ReportOptions::default()
        },
    );
    let consumers = &change(&report, "d.a")["consumers"];
    assert_eq!(consumers["models"], json!(["d.b"]), "{consumers}");
    assert_eq!(consumers["assertions"], json!(["d.a_ok"]));
    assert_eq!(consumers["complete"], json!(true));
    assert_eq!(consumers["incomplete_reasons"], json!([]));
}

#[test]
fn the_ci_comment_names_assertions_and_the_reasons_for_an_incomplete_list() {
    let change = json!({
        "model": "a", "kind": "modified",
        "verification": {"label": "proven", "checks": []},
        "cost": {"basis": "unavailable", "missing_input": "x"},
        "consumers": {
            "models": ["d.b"], "assertions": ["d.a_ok"], "complete": false,
            "incomplete_reasons": [{"code": "parse_error", "affected": ["d.c"]}]
        },
    });
    let comment = render_comment(Some(&report(json!([change]), json!([]))), false);
    assert!(
        comment.contains("d.b; assertions: d.a_ok (list may be incomplete: parse_error)"),
        "{comment}"
    );
}

#[test]
fn predicate_changes_redact_literals_and_subquery_tables() {
    let base = model(
        "o",
        ModelKind::Table,
        "SELECT id FROM `p.raw.orders` WHERE status = 'pending_secret' AND id IN (SELECT id FROM `proj.priv.users` WHERE tier = 'gold')",
    );
    let head = model(
        "o",
        ModelKind::Table,
        "SELECT id FROM `p.raw.orders` WHERE status = 'closed_secret' AND id IN (SELECT id FROM `proj.priv.users` WHERE tier = 'silver')",
    );
    let (change, _) = classified(base, head);
    let serialized = change["class_evidence"]["predicate_changes"].to_string();
    assert!(!serialized.contains("pending_secret"), "{serialized}");
    assert!(!serialized.contains("closed_secret"), "{serialized}");
    assert!(!serialized.contains("gold"), "{serialized}");
    assert!(!serialized.contains("silver"), "{serialized}");
    assert!(!serialized.contains("proj.priv.users"), "{serialized}");
    assert!(serialized.contains('?'), "{serialized}");
    assert!(serialized.contains("redacted_table"), "{serialized}");

    let reason_json = change["verification"]["unknown_reason"].to_string();
    assert!(!reason_json.contains("pending_secret"), "{reason_json}");
    assert!(!reason_json.contains("closed_secret"), "{reason_json}");
    assert!(!reason_json.contains("gold"), "{reason_json}");
    assert!(!reason_json.contains("silver"), "{reason_json}");
    assert!(!reason_json.contains("proj.priv.users"), "{reason_json}");
    assert!(
        reason_json.contains("redacted_table"),
        "expected redacted table in unknown_reason: {reason_json}"
    );
}

#[test]
fn unknown_reason_location_redacts_table_and_join_fragments() {
    let base = model(
        "o",
        ModelKind::Table,
        "SELECT a.id FROM `proj.ds.tbl_a` a WHERE REGEXP_CONTAINS(a.status, r'^x')",
    );
    let head = model(
        "o",
        ModelKind::Table,
        "SELECT a.id FROM `proj.ds.tbl_b` a WHERE REGEXP_CONTAINS(a.status, r'^y')",
    );
    let (change, _) = classified(base, head);
    let reason_json = change["verification"]["unknown_reason"].to_string();
    assert!(!reason_json.contains("proj.ds.tbl_a"), "{reason_json}");
    assert!(!reason_json.contains("proj.ds.tbl_b"), "{reason_json}");
    assert!(!reason_json.contains("tbl_a"), "{reason_json}");
    assert!(!reason_json.contains("tbl_b"), "{reason_json}");
    assert!(reason_json.contains("redacted_table"), "{reason_json}");
    assert_eq!(
        change["class_evidence"]["unknown_reason"],
        change["verification"]["unknown_reason"]
    );
}

#[test]
fn unknown_reason_location_redacts_backticked_table_and_literals_in_expr() {
    let base = model(
        "o",
        ModelKind::Table,
        "SELECT id FROM `proj.ds.orders` WHERE `proj.ds.orders`.region = 'secret_region_a' AND amount > 42",
    );
    let head = model(
        "o",
        ModelKind::Table,
        "SELECT id FROM `proj.ds.orders` WHERE `proj.ds.orders`.region = 'secret_region_b' AND amount > 99",
    );
    let (change, _) = classified(base, head);
    let reason_json = change["verification"]["unknown_reason"].to_string();
    assert!(!reason_json.contains("secret_region_a"), "{reason_json}");
    assert!(!reason_json.contains("secret_region_b"), "{reason_json}");
    assert!(!reason_json.contains("proj.ds.orders"), "{reason_json}");
    assert!(!reason_json.contains("42"), "{reason_json}");
    assert!(!reason_json.contains("99"), "{reason_json}");
}

#[test]
fn constant_false_where_conjunct_is_classified_as_behavior_change() {
    let base = model(
        "o",
        ModelKind::Table,
        "SELECT id, amount FROM `p.raw.orders` WHERE order_date >= CURRENT_DATE()",
    );
    for head_sql in [
        "SELECT id, amount FROM `p.raw.orders` WHERE (1 = 0) AND order_date >= CURRENT_DATE()",
        "SELECT id, amount FROM `p.raw.orders` WHERE FALSE AND order_date >= CURRENT_DATE()",
    ] {
        let head = model("o", ModelKind::Table, head_sql);
        let (change, _) = classified(base.clone(), head);
        assert_eq!(change["class"], json!("behavior_change"), "{change}");
        assert!(
            change["class_evidence"]["bases"]
                .as_array()
                .unwrap()
                .contains(&json!("constant_false_predicate")),
            "{change}"
        );
    }
}

#[test]
fn existing_constant_false_filter_on_both_sides_does_not_trigger_flag() {
    let base = model(
        "o",
        ModelKind::Table,
        "SELECT id FROM `p.raw.orders` WHERE FALSE AND REGEXP_CONTAINS(status, r'^a')",
    );
    let head = model(
        "o",
        ModelKind::Table,
        "SELECT id FROM `p.raw.orders` WHERE (1 = 0) AND REGEXP_CONTAINS(status, r'^b')",
    );
    let (change, _) = classified(base, head);
    assert_eq!(change["class"], json!("unclassified"), "{change}");
}
