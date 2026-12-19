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
