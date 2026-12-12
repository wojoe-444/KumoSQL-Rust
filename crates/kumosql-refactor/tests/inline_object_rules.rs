//! Public API exercises using only SQL pairs, object names, and inline data.

use std::collections::{BTreeMap, BTreeSet};

use indexmap::IndexMap;
use kumosql_pipeline::Pipeline;
use kumosql_refactor::catalogs::{self, Catalog};
use kumosql_refactor::data_sources::{JoinedSources, Table};
use kumosql_refactor::scopes::{self, Scope, StaticValues};
use kumosql_refactor::tags::{self, CatalogTable, ObjectRules};
use serde_json::json;

const MODELS: [(&str, &str); 2] = [
    ("mart.orders", "SELECT 1 AS id"),
    ("raw.events", "SELECT 2 AS id"),
];

#[test]
fn standalone_scopes_and_rules_use_inline_models() {
    let scope = Scope::from_fields("published", &json!({"dataset": ["mart"]})).unwrap();
    assert_eq!(
        scope.keys_sql(MODELS).unwrap(),
        BTreeSet::from(["mart.orders".into()])
    );
    let plan = scope.plan(&[]).unwrap();
    assert!(plan.models && !plan.jobs);

    let objects = tags::objects_sql(MODELS);
    let mut inputs = ObjectRules::new(&objects);
    inputs.lookup = scopes::lookup_of(&[scope]);
    inputs.rules.push(
        tags::parse_tag_rule(&json!({
            "tag": "Published", "rule": {"scope": "PUBLISHED"}
        }))
        .unwrap(),
    );
    assert_eq!(
        inputs.preview_rule(&inputs.rules[0], 1).unwrap(),
        json!({"matched": 1, "of": 2, "examples": ["mart.orders"]})
    );
    assert_eq!(inputs.tags_by_object()["mart.orders"], ["Published"]);
    assert_eq!(inputs.snapshot()["rules"][0]["matched"], 1);
    let catalog = catalogs::parse_catalog(&json!({
        "name": "Reports", "rule": {"field": "tag", "op": "eq", "value": "published"}
    }))
    .unwrap();
    assert_eq!(
        catalogs::preview_in(&inputs, &catalog, 0).unwrap()["matched"],
        1
    );
    let definitions = [Catalog::builtin(), catalog];
    let rows = catalogs::evaluate_in(&inputs, &definitions);
    assert_eq!(rows[0].keys.len(), 2);
    let selected = ["Reports".to_owned()];
    let keys = catalogs::members_from(&rows, &selected).unwrap();
    assert_eq!(keys, BTreeSet::from(["mart.orders".into()]));
    let owned = catalogs::owned_from(&rows, &selected, &objects);
    assert_eq!(
        owned.model_keys(&Pipeline::from_queries(MODELS, None)),
        Some(keys)
    );
    let snapshot = catalogs::snapshot_in(&inputs, &definitions, &selected);
    assert_eq!(snapshot["catalogs"][1]["active"], true);
    assert_eq!(snapshot["catalogs"][0]["active"], false);
}

#[test]
fn joined_rows_and_aliases_feed_both_tag_and_catalog_rules() {
    let pipeline = Pipeline::from_queries(MODELS, None);
    let objects = tags::collect_objects(
        Some(&pipeline),
        &[CatalogTable {
            project: "p".into(),
            dataset: "mart".into(),
            name: "orders".into(),
            kind: "TABLE".into(),
        }],
    );
    let mut inputs = ObjectRules::new(&objects);
    inputs.sources = JoinedSources::from_tables(&[
        Table::from_rows(["ignored"], [[Some("x")]]),
        Table::from_rows(
            ["FULL_NAME", "team", "dataset"],
            [
                [Some("`P.mart.orders`"), Some("red"), Some("wrong")],
                [Some("p.mart.orders"), Some("blue"), None],
                [Some("p.mart.orders"), Some("red"), None],
                [None, Some("green"), None],
            ],
        ),
    ]);
    assert_eq!(inputs.sources.tag_fields(), ["team", "dataset"]);
    let records = tags::rule_records_from(&objects, &inputs.sources.index);
    let order = &records["p.mart.orders"];
    assert_eq!(order["team"], json!(["red", "blue"]));
    assert_eq!(order["dataset"], "mart");
    inputs.rules.push(
        tags::parse_tag_rule(&json!({
            "tag": "Shared", "rule": {"field": "team", "op": "eq", "value": "blue"}
        }))
        .unwrap(),
    );
    inputs.manual = tags::changed_manual(
        Default::default(),
        &inputs.rules,
        &[json!("MART.ORDERS")],
        &[json!("shared"), json!("Reviewed")],
        &[],
        &objects,
    )
    .unwrap();
    assert_eq!(inputs.tag_lookup()["mart.orders"], ["Shared", "Reviewed"]);
    let catalog = catalogs::parse_catalog(&json!({"name": "Combined", "rule": {"all": [
        {"field": "team", "op": "eq", "value": "red"},
        {"field": "tag", "op": "eq", "value": "Reviewed"}
    ]}}))
    .unwrap();
    let rows = catalogs::evaluate_in(&inputs, &[catalog]);
    assert_eq!(
        catalogs::lookup_from(&rows, &objects)["mart.orders"],
        ["Combined"]
    );
    let owned = catalogs::owned_from(&rows, &["combined".into()], &objects);
    assert!(owned.contains("mart.orders") && owned.contains("p.mart.orders"));
    assert!(!owned.contains("raw.events"));
}

#[test]
fn scope_domains_and_planning_use_source_columns_even_without_rows() {
    let mut joined = JoinedSources::default();
    joined.add(&Table::from_rows(
        ["full_name", "team"],
        Vec::<[Option<&str>; 2]>::new(),
    ));
    let columns = IndexMap::from([("source:teams".into(), joined.columns.clone())]);
    let base = Scope::from_fields("base", &json!({"team": ["red"]})).unwrap();
    let reference = Scope::new(
        "ref",
        scopes::parse_rule(&json!({"scope": "base"})).unwrap(),
        None,
    );
    let prepared = scopes::prepare_scopes(vec![base.clone(), reference], &columns).unwrap();
    assert_eq!(prepared[1].applies_to(), ["source:teams"]);
    let lookup = scopes::lookup_of(&prepared);
    let mut labels = scopes::builtin_domains();
    labels.insert("source:teams".into(), "Teams".into());
    let plan =
        scopes::plan_scope_with(&prepared[1], &[], &lookup, &labels, &joined.columns).unwrap();
    assert!(!plan.models && !plan.jobs && plan.note.unwrap().contains("Teams"));
    let models = Scope::new("by team", base.rule, Some(vec!["models".into()]));
    assert!(
        scopes::plan_scope_with(&models, &[], &lookup, &labels, &joined.columns)
            .unwrap()
            .models
    );
    let cycle = Scope::new(
        "loop",
        scopes::parse_rule(&json!({"scope":"loop"})).unwrap(),
        None,
    );
    assert!(scopes::prepare_scopes(vec![cycle], &columns).is_err());
}

#[test]
fn failed_rules_do_not_leak_partial_matches_or_run_queries() {
    let objects = tags::objects_sql(MODELS);
    let values = StaticValues(BTreeMap::from([(
        "SELECT 'events'".into(),
        vec!["events".into()],
    )]));
    let mut inputs = ObjectRules::new(&objects);
    let rule = json!({"any": [
        {"field":"name", "op":"eq", "value":"orders"},
        {"field":"name", "op":"in_query", "query":"SELECT 'events'"}
    ]});
    inputs
        .rules
        .push(tags::parse_tag_rule(&json!({"tag":"Query", "rule":rule})).unwrap());
    let catalogs = [catalogs::parse_catalog(&json!({"name":"Query", "rule":rule})).unwrap()];
    let (assigned, status) = inputs.assign();
    assert!(assigned.is_empty() && status[0]["error"].is_string());
    let rows = catalogs::evaluate_in(&inputs, &catalogs);
    assert!(rows[0].keys.is_empty());
    assert!(catalogs::members_from(&rows, &["query".into()]).is_err());
    inputs.values = &values;
    assert_eq!(inputs.assign().0.len(), 2);
    assert_eq!(catalogs::evaluate_in(&inputs, &catalogs)[0].keys.len(), 2);
    for field in ["tag", "catalog", "unknown"] {
        let rule = scopes::parse_rule(&json!({"field":field,"op":"eq","value":"x"})).unwrap();
        assert!(tags::check_rule_with(&rule, &inputs.lookup, &[]).is_err());
        assert_eq!(
            catalogs::check_rule_with(&rule, &inputs.lookup, &[]).is_ok(),
            field == "tag"
        );
    }
}
