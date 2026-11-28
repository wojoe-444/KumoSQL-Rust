//! Scopes, in_query conditions, tags, catalogs, data sources and repositories, all against an
//! isolated `state.json` in a temporary folder.

use std::cell::Cell;
use std::collections::BTreeMap;

use kumosql_bq::util::ManualClock;
use kumosql_pipeline::{Model, ModelKind, Pipeline, Target};
use kumosql_refactor::catalogs;
use kumosql_refactor::data_sources;
use kumosql_refactor::repositories;
use kumosql_refactor::scope_queries::{
    self, QueryExecutor, QueryOutput, QueryValues, ScopeQueries,
};
use kumosql_refactor::scopes::{
    self, delete_scope, get_scope, list_scopes, lookup_of, parse_rule, parse_scope, plan_scope,
    save_scope, NoQueries, Scope, ScopeError, ScopeLookup, StaticValues,
};
use kumosql_refactor::tags::{self, CatalogTable};
use kumosql_refactor::Workspace;
use serde_json::{json, Map, Value};
use tempfile::TempDir;

fn record(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap()
}

fn rule_scope(rule: Value, name: &str) -> Scope {
    parse_scope(&json!({"name": name, "rule": rule})).unwrap()
}

fn cond(field: &str, op: &str, value: Value) -> Value {
    let mut c = json!({"field": field, "op": op});
    if !value.is_null() {
        c["value"] = value;
    }
    c
}

fn workspace() -> (TempDir, Workspace) {
    let dir = TempDir::new().unwrap();
    let ws = Workspace::at(dir.path());
    (dir, ws)
}

#[test]
fn operators_match_like_the_reference() {
    let empty = ScopeLookup::new();
    let cases: Vec<(Value, Value, bool)> = vec![
        (cond("a", "eq", json!("X")), json!({"a": "x"}), true),
        (
            json!({"field": "a", "op": "eq", "value": "X", "case_sensitive": true}),
            json!({"a": "x"}),
            false,
        ),
        (cond("a", "ne", json!("x")), json!({"a": "y"}), true),
        (cond("a", "ne", json!("x")), json!({}), true),
        (
            cond("a", "not_in", json!(["x", "y"])),
            json!({"a": "y"}),
            false,
        ),
        (
            cond("a", "prefix", json!("growth-")),
            json!({"a": "Growth-eu"}),
            true,
        ),
        (
            cond("a", "suffix", json!("_v2")),
            json!({"a": "t_v2"}),
            true,
        ),
        (
            cond("a", "contains", json!("ro")),
            json!({"a": "growth"}),
            true,
        ),
        (
            cond("a", "glob", json!("g?owth-*")),
            json!({"a": "growth-eu"}),
            true,
        ),
        (
            cond("a", "regex", json!(r"^t\d+$")),
            json!({"a": "T42"}),
            true,
        ),
        (
            cond("a", "regex", json!(r"^t\d+$")),
            json!({"a": "t4x"}),
            false,
        ),
        (
            cond("bytes", "gt", json!("1000")),
            json!({"bytes": 2500}),
            true,
        ),
        (
            cond("bytes", "lt", json!(1000)),
            json!({"bytes": "20"}),
            true,
        ),
        (
            cond("bytes", "gte", json!(10)),
            json!({"bytes": "9"}),
            false,
        ),
        (
            cond("created", "gte", json!("2026-01-01")),
            json!({"created": "2026-03-05T10:00:00Z"}),
            true,
        ),
        (
            cond("created", "lt", json!("2026-01-01")),
            json!({"created": "2026-03-05T10:00:00Z"}),
            false,
        ),
        (cond("a", "is_null", Value::Null), json!({"a": null}), true),
        (cond("a", "is_null", Value::Null), json!({"a": []}), true),
        (cond("a", "is_null", Value::Null), json!({"a": "x"}), false),
        (cond("a", "not_null", Value::Null), json!({"a": "x"}), true),
        (
            cond("columns", "eq", json!("user_id")),
            json!({"columns": ["id", "User_ID"]}),
            true,
        ),
        (
            cond("labels.team", "eq", json!("growth")),
            json!({"labels": {"team": "Growth"}}),
            true,
        ),
        (
            cond("Submitter", "eq", json!("ana")),
            json!({"submitter": "ana"}),
            true,
        ),
        (cond("a", "==", json!("x")), json!({"a": "x"}), true),
        (cond("n", ">=", json!(3)), json!({"n": 3}), true),
    ];
    for (rule, data, expected) in cases {
        let scope = rule_scope(rule.clone(), "r");
        assert_eq!(
            scope.matches(&record(data.clone()), &empty).unwrap(),
            expected,
            "{rule} on {data}"
        );
    }
}

#[test]
fn groups_nest_and_describe() {
    let scope = rule_scope(
        json!({"all": [
            cond("submitter", "in", json!(["ana", "bo"])),
            {"any": [cond("dataset", "prefix", json!("raw")), {"not": cond("project", "eq", json!("sandbox"))}]}
        ]}),
        "s",
    );
    let empty = ScopeLookup::new();
    assert!(scope
        .matches(
            &record(json!({"submitter": "ana", "dataset": "raw_x", "project": "sandbox"})),
            &empty
        )
        .unwrap());
    assert!(scope
        .matches(
            &record(json!({"submitter": "bo", "dataset": "core", "project": "prod"})),
            &empty
        )
        .unwrap());
    assert!(!scope
        .matches(
            &record(json!({"submitter": "bo", "dataset": "core", "project": "sandbox"})),
            &empty
        )
        .unwrap());
    assert!(!scope
        .matches(
            &record(json!({"submitter": "cy", "dataset": "raw_x", "project": "prod"})),
            &empty
        )
        .unwrap());
    assert_eq!(
        scope.describe(),
        "submitter is one of [ana, bo] AND (dataset starts with raw OR NOT project equals sandbox)"
    );
    // a pasted list splits on commas, semicolons and lines
    let pasted = parse_rule(&cond("a", "in", json!("x, y;z\nx"))).unwrap();
    assert_eq!(pasted.to_json()["value"], json!(["x", "y", "z"]));
}

#[test]
fn malformed_rules_are_rejected() {
    let bad = vec![
        json!({}),
        json!({"all": []}),
        json!({"all": [], "any": []}),
        json!({"field": ""}),
        cond("a", "bogus", json!("x")),
        cond("a", "in", json!([])),
        cond("a", "eq", Value::Null),
        cond("a", "is_null", json!("x")),
        cond("a", "regex", json!("(")),
        json!({"not": "x"}),
        json!({"all": [cond("a", "eq", json!("x"))], "field": "b"}),
        json!({"scope": ""}),
        cond("a", "in", json!([[1]])),
    ];
    for rule in bad {
        assert!(parse_rule(&rule).is_err(), "{rule}");
    }
    let mut deep = cond("a", "eq", json!("x"));
    for _ in 0..12 {
        deep = json!({ "not": deep });
    }
    let error = parse_rule(&deep).unwrap_err();
    assert!(error.to_string().contains("nest"));
    let unknown = parse_rule(&cond("a", "bogus", json!("x")))
        .unwrap_err()
        .to_string();
    assert!(
        unknown.contains("unknown operator 'bogus' for 'a'"),
        "{unknown}"
    );
}

#[test]
fn legacy_scopes_migrate_to_rules() {
    let single =
        parse_scope(&json!({"name": "s", "fields": {"author": ["ana@co.com", "bo@co.com"]}}))
            .unwrap();
    assert_eq!(
        single.rule.to_json(),
        cond("author", "in", json!(["ana@co.com", "bo@co.com"]))
    );
    let both =
        parse_scope(&json!({"name": "s", "fields": {"author": ["ana"], "project": ["growth-*"]}}))
            .unwrap();
    assert_eq!(
        both.rule.to_json(),
        json!({"all": [cond("author", "in", json!(["ana"])), cond("project", "prefix", json!("growth-"))]})
    );
    let empty = ScopeLookup::new();
    assert!(both
        .matches(
            &record(json!({"author": "ANA", "project": "Growth-eu"})),
            &empty
        )
        .unwrap());
    assert!(!both
        .matches(&record(json!({"author": "ana", "project": "core"})), &empty)
        .unwrap());
    for bad in [
        json!(null),
        json!({}),
        json!({"name": "", "fields": {"a": ["x"]}}),
        json!({"name": "n"}),
        json!({"name": "n", "fields": {}}),
        json!({"name": "n", "fields": {"a": []}}),
        json!({"name": "n", "fields": {"a": [1]}}),
        json!({"name": "n", "fields": {"a": "x"}}),
    ] {
        assert!(parse_scope(&bad).is_err(), "{bad}");
    }
}

#[test]
fn stored_legacy_scopes_are_rewritten_in_state_json() {
    let (dir, ws) = workspace();
    ws.set_section(
        "scopes",
        json!([{"name": "Old", "fields": {"author": ["ana"]}}]),
    )
    .unwrap();
    let scopes = list_scopes(&ws);
    assert_eq!(
        scopes[0].rule.to_json(),
        cond("author", "in", json!(["ana"]))
    );
    // the migrated shape is written back to the file, readable by any other KumoSQL tool
    let text = std::fs::read_to_string(dir.path().join("state.json")).unwrap();
    let saved: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        saved["scopes"],
        json!([{"name": "Old", "rule": cond("author", "in", json!(["ana"])), "applies_to": ["jobs"]}])
    );
}

#[test]
fn unknown_fields_are_reported_with_the_closest_match() {
    let scope = rule_scope(cond("submiter", "eq", json!("x")), "r");
    let empty = ScopeLookup::new();
    let error = scope
        .require_fields(
            &["submitter".into(), "project".into()],
            "job-history records",
            &empty,
        )
        .unwrap_err();
    assert!(matches!(error, ScopeError::UnknownField(_)));
    assert!(
        error.to_string().contains("did you mean 'submitter'"),
        "{error}"
    );
    assert!(
        error.to_string().contains("Available: project, submitter"),
        "{error}"
    );
    scope
        .require_fields(&["Submiter".into()], "records", &empty)
        .unwrap();
    let dotted = rule_scope(cond("labels.team", "eq", json!("x")), "d");
    assert!(dotted
        .unknown_fields(&["labels".into()], &empty)
        .unwrap()
        .is_empty());
}

fn save_team_scopes(ws: &Workspace) {
    save_scope(
        ws,
        rule_scope(
            cond("user_email", "in", json!(["ana@co.com", "bo@co.com"])),
            "my_team",
        ),
    )
    .unwrap();
    save_scope(
        ws,
        rule_scope(
            cond("user_email", "in", json!(["cy@co.com"])),
            "partner_team",
        ),
    )
    .unwrap();
}

#[test]
fn scopes_combine_other_scopes_and_refuse_cycles() {
    let (_dir, ws) = workspace();
    save_team_scopes(&ws);
    let lookup = scopes::saved_lookup(&ws);
    let either = rule_scope(
        json!({"any": [{"scope": "my_team"}, {"scope": "partner_team"}]}),
        "our_department",
    );
    let both = rule_scope(
        json!({"all": [{"scope": "my_team"}, {"scope": "partner_team"}]}),
        "overlap",
    );
    let not_mine = rule_scope(
        json!({"all": [{"scope": "partner_team"}, {"not": {"scope": "my_team"}}]}),
        "partners_only",
    );
    let hits: Vec<bool> = ["ana@co.com", "CY@co.com", "zed@co.com"]
        .iter()
        .map(|e| {
            either
                .matches(&record(json!({"user_email": e})), &lookup)
                .unwrap()
        })
        .collect();
    assert_eq!(hits, vec![true, true, false]);
    assert!(!both
        .matches(&record(json!({"user_email": "ana@co.com"})), &lookup)
        .unwrap());
    assert!(not_mine
        .matches(&record(json!({"user_email": "cy@co.com"})), &lookup)
        .unwrap());
    assert!(!not_mine
        .matches(&record(json!({"user_email": "bo@co.com"})), &lookup)
        .unwrap());
    assert_eq!(
        either.describe(),
        "in scope “my_team” OR in scope “partner_team”"
    );
    assert_eq!(
        either.fields_used(&lookup).unwrap(),
        vec!["user_email".to_string()]
    );
    assert_eq!(
        either.references(),
        vec!["my_team".to_string(), "partner_team".to_string()]
    );

    // references are checked on save: unknown scopes and cycles are refused
    let missing = save_scope(&ws, rule_scope(json!({"scope": "nope"}), "broken")).unwrap_err();
    assert!(missing.to_string().contains("not saved"), "{missing}");
    let selfref = save_scope(
        &ws,
        rule_scope(
            json!({"any": [{"scope": "self_ref"}, cond("a", "eq", json!("x"))]}),
            "self_ref",
        ),
    )
    .unwrap_err();
    assert!(
        selfref.to_string().contains("cannot refer to themselves"),
        "{selfref}"
    );
    save_scope(&ws, rule_scope(json!({"scope": "my_team"}), "a_scope")).unwrap();
    let cycle = save_scope(&ws, rule_scope(json!({"scope": "a_scope"}), "my_team")).unwrap_err();
    assert!(
        cycle
            .to_string()
            .contains("cannot refer to themselves: a_scope → my_team → a_scope"),
        "{cycle}"
    );
    let names: Vec<String> = list_scopes(&ws).iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["my_team", "partner_team", "a_scope"]);

    // a referenced scope cannot be deleted
    let used = delete_scope(&ws, "my_team").unwrap_err();
    assert!(used.to_string().contains("used by 'a_scope'"), "{used}");
    assert!(delete_scope(&ws, "a_scope").unwrap());
    assert!(delete_scope(&ws, "my_team").unwrap());
    assert!(!delete_scope(&ws, "my_team").unwrap());

    // an unsaved reference fails loudly when used
    let orphan = rule_scope(json!({"scope": "ghost"}), "orphan");
    assert!(orphan
        .matches(&record(json!({"a": 1})), &ScopeLookup::new())
        .unwrap_err()
        .to_string()
        .contains("not saved"));
}

#[test]
fn scopes_persist_replace_and_delete_case_insensitively() {
    let (_dir, ws) = workspace();
    save_scope(
        &ws,
        parse_scope(
            &json!({"name": "My Team", "fields": {"author": ["ana@co.com", " Bo@co.com "]}}),
        )
        .unwrap(),
    )
    .unwrap();
    save_scope(
        &ws,
        Scope::from_fields("Projects", &json!({"project": ["a"]})).unwrap(),
    )
    .unwrap();
    let names: Vec<String> = list_scopes(&ws).iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["My Team", "Projects"]);
    assert_eq!(
        get_scope(&ws, "my team").unwrap().fields()["author"],
        vec!["ana@co.com", "Bo@co.com"]
    );
    save_scope(
        &ws,
        parse_scope(&json!({"name": "MY TEAM", "fields": {"author": ["z"]}})).unwrap(),
    )
    .unwrap();
    let names: Vec<String> = list_scopes(&ws).iter().map(|s| s.name.clone()).collect();
    assert_eq!(names, vec!["Projects", "MY TEAM"]);
    assert!(delete_scope(&ws, "projects").unwrap());
    assert!(!delete_scope(&ws, "projects").unwrap());
}

#[test]
fn applies_to_is_validated_ordered_and_migrated() {
    let scope = parse_scope(&json!({"name": "s", "rule": cond("a", "eq", json!("x")), "applies_to": ["bigquery", "models"]})).unwrap();
    assert_eq!(scope.to_json()["applies_to"], json!(["models", "bigquery"]));
    for bad in [json!([]), json!(["nope"]), json!("models")] {
        assert!(parse_scope(
            &json!({"name": "s", "rule": cond("a", "eq", json!("x")), "applies_to": bad})
        )
        .is_err());
    }
    let (_dir, ws) = workspace();
    ws.set_section("scopes", json!([
        {"name": "Models", "rule": cond("dataset", "eq", json!("raw"))},
        {"name": "Team", "rule": cond("user_email", "in", json!(["a@x.com"]))},
        {"name": "Explicit", "rule": cond("dataset", "eq", json!("raw")), "applies_to": ["jobs"]},
    ])).unwrap();
    let by_name: BTreeMap<String, Scope> = list_scopes(&ws)
        .into_iter()
        .map(|s| (s.name.clone(), s))
        .collect();
    assert_eq!(by_name["Models"].applies_to(), vec!["models", "bigquery"]);
    assert_eq!(by_name["Team"].applies_to(), vec!["jobs"]);
    assert_eq!(by_name["Explicit"].applies_to(), vec!["jobs"]);
    let saved = ws.section("scopes", json!([]));
    assert!(saved
        .as_array()
        .unwrap()
        .iter()
        .all(|s| s.get("applies_to").is_some()));
}

#[test]
fn plans_apply_a_scope_only_to_its_domains() {
    let (_dir, ws) = workspace();
    let reads = vec![record(
        json!({"job_id": "1", "user_email": "a@x.com", "referenced_tables": []}),
    )];
    let rule = parse_rule(&cond("project", "eq", json!("p"))).unwrap();
    let empty = ScopeLookup::new();
    let both = plan_scope(
        &ws,
        &Scope::new(
            "s",
            rule.clone(),
            Some(vec!["models".into(), "jobs".into()]),
        ),
        &reads,
        &empty,
    )
    .unwrap();
    assert!(both.models);
    let only_models = plan_scope(
        &ws,
        &Scope::new("s", rule.clone(), Some(vec!["models".into()])),
        &reads,
        &empty,
    )
    .unwrap();
    assert!(only_models.models && !only_models.jobs && only_models.note.is_none());
    let bq_only = plan_scope(
        &ws,
        &Scope::new("s", rule, Some(vec!["bigquery".into()])),
        &reads,
        &empty,
    )
    .unwrap();
    assert!(!bq_only.models && !bq_only.jobs && bq_only.note.unwrap().contains("BigQuery tables"));
    // a job field: models cannot be filtered, job history can
    let team = Scope::new(
        "team",
        parse_rule(&cond("user_email", "eq", json!("a@x.com"))).unwrap(),
        Some(vec!["models".into(), "jobs".into()]),
    );
    let plan = plan_scope(&ws, &team, &reads, &empty).unwrap();
    assert!(
        plan.jobs && !plan.models && plan.note.unwrap().contains("Applied to job history only")
    );
    // a field nothing has is an error naming it
    let nothing = Scope::new(
        "x",
        parse_rule(&cond("zzz", "eq", json!("a"))).unwrap(),
        Some(vec!["models".into(), "jobs".into()]),
    );
    assert!(matches!(
        plan_scope(&ws, &nothing, &reads, &empty),
        Err(ScopeError::UnknownField(_))
    ));
}

// ---------------------------------------------------------------------------------- in_query

struct Executor {
    calls: Cell<usize>,
    caps: std::cell::RefCell<Vec<u64>>,
    fail: Cell<bool>,
}

impl QueryExecutor for Executor {
    fn run(&self, sql: &str, max_bytes_billed: u64, label: &str) -> Result<QueryOutput, String> {
        assert!(sql.to_uppercase().starts_with("SELECT"));
        assert!(!label.is_empty());
        self.calls.set(self.calls.get() + 1);
        self.caps.borrow_mut().push(max_bytes_billed);
        if self.fail.get() {
            return Err("quota exceeded".into());
        }
        Ok(QueryOutput {
            columns: vec!["email".into(), "full_name".into(), "team".into()],
            rows: vec![
                vec![
                    Some("Ana@co.com".into()),
                    Some("p.d.orders".into()),
                    Some("growth".into()),
                ],
                vec![
                    Some("bo@co.com".into()),
                    Some("p.d.stage".into()),
                    Some("core".into()),
                ],
                vec![None, None, None],
            ],
            estimated_bytes: Some(100),
            bytes_billed: Some(10_485_760),
            cache_hit: false,
        })
    }
}

fn executor() -> Executor {
    Executor {
        calls: Cell::new(0),
        caps: Default::default(),
        fail: Cell::new(false),
    }
}

#[test]
fn in_query_conditions_are_read_only_and_never_run_silently() {
    // only one read-only query is accepted, before anything can run it
    for bad in [
        "DELETE FROM `p.d.t` WHERE TRUE",
        "SELECT 1; SELECT 2",
        "INSERT INTO `p.d.t` SELECT 1",
        "CREATE TABLE `p.d.t` AS SELECT 1",
    ] {
        let rule = json!({"field": "user_email", "op": "in_query", "query": bad});
        assert!(parse_rule(&rule).is_err(), "{bad}");
    }
    assert!(parse_rule(
        &json!({"field": "a", "op": "in_query", "query": "SELECT 1", "value": "x"})
    )
    .is_err());
    let scope = rule_scope(
        json!({"field": "user_email", "op": "in_query", "query": "SELECT email FROM `p.d.team`"}),
        "team",
    );
    assert!(scope
        .describe()
        .starts_with("user_email is returned by SQL query “SELECT email FROM"));
    // offline: an error, nothing runs
    let error = scope
        .matches(
            &record(json!({"user_email": "ana@co.com"})),
            &ScopeLookup::new(),
        )
        .unwrap_err();
    assert!(matches!(error, ScopeError::Query(_)));
    // fixed values
    let values = StaticValues(BTreeMap::from([(
        "SELECT email FROM `p.d.team`".to_string(),
        vec!["Ana@co.com".to_string()],
    )]));
    assert!(scope
        .matches_with(
            &record(json!({"user_email": "ana@CO.com"})),
            &ScopeLookup::new(),
            &values
        )
        .unwrap());
}

#[test]
fn in_query_values_are_cached_under_the_byte_cap_and_lifetime() {
    let (dir, ws) = workspace();
    let clock = ManualClock::new(1_000_000.0);
    let ws = ws.with_clock(clock.clock()).with_context("ctx-a");
    scope_queries::save_settings(&ws, &json!({"max_bytes_billed": 50_000_000})).unwrap();
    assert!(scope_queries::save_settings(&ws, &json!({"max_bytes_billed": 5})).is_err());
    assert!(scope_queries::save_settings(&ws, &json!({"max_bytes_billed": true})).is_err());
    let cache = ScopeQueries::new();
    let exec = executor();
    let scope = rule_scope(
        json!({"field": "user_email", "op": "in_query", "query": "SELECT email FROM `p.d.team`"}),
        "team",
    );
    let values = QueryValues {
        cache: &cache,
        ws: &ws,
        executor: Some(&exec),
    };
    let lookup = ScopeLookup::new();
    assert!(scope
        .matches_with(
            &record(json!({"user_email": "ana@co.com"})),
            &lookup,
            &values
        )
        .unwrap());
    assert!(!scope
        .matches_with(
            &record(json!({"user_email": "cy@co.com"})),
            &lookup,
            &values
        )
        .unwrap());
    assert_eq!(exec.calls.get(), 1, "the second evaluation is a cache hit");
    assert_eq!(*exec.caps.borrow(), vec![50_000_000]);
    // the disk file holds counts and times only: never SQL or values
    let disk = std::fs::read_to_string(dir.path().join("scope-query-cache.json")).unwrap();
    assert!(!disk.contains("ana") && !disk.contains("SELECT"), "{disk}");
    assert!(disk.contains("\"count\":2"));
    // a failed refresh reuses the unexpired copy, flagged stale
    exec.fail.set(true);
    let stale = cache
        .result_for(&ws, "SELECT email FROM `p.d.team`", None, true, Some(&exec))
        .unwrap();
    assert!(stale.stale && stale.error.as_deref() == Some("quota exceeded"));
    // past the lifetime the copy is gone, and a failure is an error
    clock.advance(49.0 * 3600.0);
    assert!(cache
        .result_for(
            &ws,
            "SELECT email FROM `p.d.team`",
            None,
            false,
            Some(&exec)
        )
        .is_err());
    // without an executor nothing runs
    exec.fail.set(false);
    assert!(cache
        .result_for(&ws, "SELECT email FROM `p.d.team`", None, false, None)
        .is_err());
    // another execution context never sees these values
    let other = ws.clone().with_context("ctx-b");
    assert!(cache
        .peek(&other, "SELECT email FROM `p.d.team`", None)
        .unwrap()
        .is_none());
    // a column that does not exist is named
    let missing = cache
        .result_for(
            &ws,
            "SELECT email FROM `p.d.team`",
            Some("nope"),
            true,
            Some(&exec),
        )
        .unwrap_err();
    assert!(missing.contains("no column 'nope'"), "{missing}");
}

// ---------------------------------------------------------------------------------- tags & catalogs

fn small_pipeline() -> Pipeline {
    let models = vec![
        Model::new(
            Target::new("p", "d", "stage"),
            ModelKind::View,
            "SELECT id FROM `p.raw.orders`",
        )
        .with_path("definitions/stage.sqlx"),
        Model::new(
            Target::new("p", "d", "orders"),
            ModelKind::Table,
            "SELECT id FROM `p.d.stage`",
        )
        .with_path("definitions/orders.sqlx"),
    ];
    Pipeline::new(
        models,
        vec![Target::new("p", "raw", "orders")],
        Default::default(),
    )
}

fn catalog() -> Vec<CatalogTable> {
    vec![
        CatalogTable {
            project: "p".into(),
            dataset: "d".into(),
            name: "orders".into(),
            kind: "TABLE".into(),
        },
        CatalogTable {
            project: "p".into(),
            dataset: "archive".into(),
            name: "old".into(),
            kind: "TABLE".into(),
        },
    ]
}

#[test]
fn tags_come_from_manual_edits_and_rules() {
    let (_dir, ws) = workspace();
    let objects = tags::collect_objects(Some(&small_pipeline()), &catalog());
    assert!(objects.contains_key("p.d.orders"));
    assert_eq!(objects["p.d.orders"].sources, vec!["dataform", "bigquery"]);
    assert_eq!(
        objects["p.d.orders"].fields["type"],
        json!("TABLE"),
        "BigQuery's type wins"
    );
    assert!(
        objects["p.d.orders"].aliases.is_empty()
            || objects["p.d.orders"]
                .aliases
                .iter()
                .all(|a| a != "p.d.orders")
    );
    tags::save_rules(
        &ws,
        &json!([{"tag": "Archived", "rule": cond("dataset", "eq", json!("ARCHIVE"))}]),
    )
    .unwrap();
    // a tag rule cannot use its own output, nor catalogs
    assert!(tags::save_rules(
        &ws,
        &json!([{"tag": "X", "rule": cond("tag", "eq", json!("a"))}])
    )
    .unwrap_err()
    .contains("cannot use 'tag'"));
    assert!(tags::save_rules(
        &ws,
        &json!([{"tag": "X", "rule": cond("catalog", "eq", json!("a"))}])
    )
    .unwrap_err()
    .contains("catalog"));
    assert!(tags::save_rules(
        &ws,
        &json!([{"tag": "X", "rule": cond("nope", "eq", json!("a"))}])
    )
    .unwrap_err()
    .contains("objects have no field 'nope'"));
    tags::change_manual(
        &ws,
        &[json!("p.d.stage")],
        &[json!("  Retired  ")],
        &[],
        &objects,
    )
    .unwrap();
    tags::change_manual(
        &ws,
        &[json!("P.D.Orders")],
        &[json!("retired")],
        &[],
        &objects,
    )
    .unwrap();
    let lookup = tags::tag_lookup(&ws, &objects, &NoQueries);
    assert_eq!(lookup["p.archive.old"], vec!["Archived"]);
    assert_eq!(lookup["p.d.stage"], vec!["Retired"]);
    assert_eq!(
        lookup["p.d.orders"],
        vec!["Retired"],
        "casing already in use is reused"
    );
    let snapshot = tags::snapshot(&ws, &objects, &NoQueries);
    assert_eq!(
        snapshot["tags"],
        json!([{"tag": "Archived", "count": 1}, {"tag": "Retired", "count": 2}])
    );
    assert_eq!(snapshot["rules"][0]["matched"], json!(1));
    tags::change_manual(
        &ws,
        &[json!("p.d.stage")],
        &[],
        &[json!("RETIRED")],
        &objects,
    )
    .unwrap();
    assert!(!tags::tag_lookup(&ws, &objects, &NoQueries).contains_key("p.d.stage"));
    assert!(tags::parse_tag(&json!("x".repeat(61))).is_err());
    assert!(tags::change_manual(&ws, &[json!("p.d.stage")], &[], &[], &objects).is_err());
}

#[test]
fn tag_rules_refuse_a_scope_that_does_not_apply_to_bigquery() {
    let (_dir, ws) = workspace();
    save_scope(
        &ws,
        Scope::new(
            "jobs_only",
            parse_rule(&cond("name", "eq", json!("x"))).unwrap(),
            Some(vec!["jobs".into()]),
        ),
    )
    .unwrap();
    let error =
        tags::save_rules(&ws, &json!([{"tag": "T", "rule": {"scope": "jobs_only"}}])).unwrap_err();
    assert!(error.contains("does not apply"), "{error}");
}

#[test]
fn catalogs_own_objects_and_feed_the_catalog_field() {
    let (_dir, ws) = workspace();
    let pipeline = small_pipeline();
    let objects = tags::collect_objects(Some(&pipeline), &catalog());
    let listed = catalogs::list_catalogs(&ws, true);
    assert_eq!(listed[0].name, catalogs::DEFAULT);
    assert_eq!(
        catalogs::active_names(&ws),
        vec![catalogs::DEFAULT.to_string()]
    );
    let owned = catalogs::owned(&ws, &objects, &NoQueries);
    assert!(owned.contains("p.d.orders") && owned.contains("P.D.STAGE"));
    assert!(!owned.contains("p.archive.old") && !owned.contains("p.raw.orders"));
    assert!(catalogs::save_catalogs(
        &ws,
        &json!([{"name": "Dataform repository", "rule": cond("name", "eq", json!("x"))}])
    )
    .is_err());
    assert!(catalogs::save_catalogs(
        &ws,
        &json!([{"name": "A", "rule": cond("catalog", "eq", json!("x"))}])
    )
    .unwrap_err()
    .contains("cannot use 'catalog'"));
    catalogs::save_catalogs(
        &ws,
        &json!([{"name": "Archive team", "rule": cond("dataset", "eq", json!("archive"))}]),
    )
    .unwrap();
    catalogs::set_active(&ws, &json!(["archive TEAM"])).unwrap();
    assert_eq!(
        catalogs::active_names(&ws),
        vec!["Archive team".to_string()]
    );
    assert!(catalogs::set_active(&ws, &json!([])).is_err());
    assert!(catalogs::set_active(&ws, &json!(["ghost"]))
        .unwrap_err()
        .contains("no catalog named 'ghost'"));
    let names = catalogs::lookup(&ws, &objects, &NoQueries);
    assert_eq!(names["p.archive.old"], vec!["Archive team"]);
    assert!(names["p.d.orders"].contains(&catalogs::DEFAULT.to_string()));
    let keys = catalogs::model_keys(&ws, &pipeline, &objects, &NoQueries);
    assert_eq!(
        keys,
        Some(Default::default()),
        "no model is in the active archive catalog"
    );
    let snapshot = catalogs::snapshot(&ws, &objects, &NoQueries);
    assert_eq!(snapshot["active"], json!(["Archive team"]));
    // removing the catalog falls back to the built-in one
    catalogs::save_catalogs(&ws, &json!([])).unwrap();
    assert_eq!(
        catalogs::active_names(&ws),
        vec![catalogs::DEFAULT.to_string()]
    );
}

#[test]
fn scope_records_carry_tags_catalogs_and_source_columns() {
    let (_dir, ws) = workspace();
    let pipeline = small_pipeline();
    let objects = tags::collect_objects(Some(&pipeline), &[]);
    tags::change_manual(&ws, &[json!("p.d.orders")], &[json!("Gold")], &[], &objects).unwrap();
    let context = scopes::RecordContext {
        tags: tags::tag_lookup(&ws, &objects, &NoQueries),
        catalogs: catalogs::lookup(&ws, &objects, &NoQueries),
        sources: data_sources::join_index(&ws),
    };
    let gold = rule_scope(cond("tag", "eq", json!("gold")), "gold");
    let keys = scopes::scope_keys(
        &pipeline,
        &gold,
        &ScopeLookup::new(),
        None,
        &context,
        &[],
        &NoQueries,
    )
    .unwrap();
    assert_eq!(
        keys.into_iter().collect::<Vec<_>>(),
        vec!["p.d.orders".to_string()]
    );
    let job_field = rule_scope(cond("user_email", "eq", json!("x")), "jobs");
    assert!(matches!(
        scopes::scope_keys(
            &pipeline,
            &job_field,
            &ScopeLookup::new(),
            None,
            &context,
            &[],
            &NoQueries
        ),
        Err(ScopeError::UnknownField(_))
    ));
    let fields = scopes::discover_fields(
        Some(&pipeline),
        &[record(
            json!({"user_email": "a@x.com", "labels": {"team": "x"}}),
        )],
        None,
        &context,
        5,
        100,
    );
    assert!(fields
        .iter()
        .any(|f| f.name == "labels.team" && f.source == "job"));
    assert!(fields
        .iter()
        .any(|f| f.name == "grain_status" && f.source == "profile"));
    assert!(fields
        .iter()
        .any(|f| f.name == "kind" && f.examples.contains(&"view".to_string())));
}

// ---------------------------------------------------------------------------------- data sources

#[test]
fn data_sources_run_only_through_an_executor_and_join_objects() {
    let (dir, ws) = workspace();
    let clock = ManualClock::new(2_000_000.0);
    let ws = ws.with_clock(clock.clock()).with_context("ctx");
    assert!(data_sources::save_sources(
        &ws,
        &json!([{"name": "Owners", "query": "DELETE FROM t WHERE TRUE"}])
    )
    .is_err());
    let saved = data_sources::save_sources(&ws, &json!([
        {"name": "Owners", "query": "SELECT full_name, team FROM `p.meta.owners`", "cache_hours": 1},
        {"name": "owners 2", "query": "SELECT 1 AS x"},
    ]))
    .unwrap();
    assert_eq!(saved[0].id, "owners");
    assert_eq!(saved[1].id, "owners-2");
    assert!(data_sources::save_sources(
        &ws,
        &json!([{"name": "A", "query": "SELECT 1 AS x"}, {"name": "a", "query": "SELECT 1 AS x"}])
    )
    .unwrap_err()
    .contains("unique"));
    let source = data_sources::get_source(&ws, "owners").unwrap();
    assert!(data_sources::peek(&ws, &source).is_none());
    assert!(
        data_sources::populate(&ws, &source, None, false).is_err(),
        "no executor: nothing runs"
    );
    let exec = executor();
    let table = data_sources::populate(&ws, &source, Some(&exec), false).unwrap();
    assert_eq!(table.columns, vec!["email", "full_name", "team"]);
    assert!(dir.path().join("data-sources").join("owners.json").exists());
    data_sources::populate(&ws, &source, Some(&exec), false).unwrap();
    assert_eq!(exec.calls.get(), 1, "fresh rows are reused");
    // rows feed the scope domains, tag fields and object records
    assert!(scopes::all_domains(&ws).contains_key("source:owners"));
    assert_eq!(data_sources::tag_fields(&ws), vec!["email", "team"]);
    let objects = tags::collect_objects(Some(&small_pipeline()), &[]);
    let records = tags::rule_records(&ws, &objects);
    assert_eq!(records["p.d.orders"]["team"], json!("growth"));
    tags::save_rules(
        &ws,
        &json!([{"tag": "Growth", "rule": cond("team", "eq", json!("growth"))}]),
    )
    .unwrap();
    assert_eq!(
        tags::tag_lookup(&ws, &objects, &NoQueries)["p.d.orders"],
        vec!["Growth"]
    );
    // a scope that applies only to a source blocks its removal
    save_scope(
        &ws,
        Scope::new(
            "by_owner",
            parse_rule(&cond("team", "eq", json!("core"))).unwrap(),
            Some(vec!["source:owners".into()]),
        ),
    )
    .unwrap();
    assert!(data_sources::save_sources(&ws, &json!([]))
        .unwrap_err()
        .contains("applies only to this data source"));
    // past the lifetime the rows are gone
    clock.advance(2.0 * 3600.0);
    assert!(data_sources::peek(&ws, &source).is_none());
}

// ---------------------------------------------------------------------------------- repositories

#[test]
fn repositories_are_saved_without_credentials() {
    let (_dir, ws) = workspace();
    assert!(repositories::replace(
        &ws,
        &json!([{"url": "https://github.com/acme/dataform.git"}]),
        None,
        false
    )
    .unwrap_err()
    .contains("data folder"));
    let listing = repositories::replace(
        &ws,
        &json!([{"url": "https://github.com/acme/dataform.git", "branch": "main"}]),
        None,
        true,
    )
    .unwrap();
    let id = listing["repositories"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(listing["active"], json!(id));
    let outcome = repositories::load(&ws, &id, false, |url, branch, refresh| {
        assert_eq!(url, "https://github.com/acme/dataform.git");
        assert_eq!(branch, Some("main"));
        assert!(!refresh);
        Err("fatal: https://user:secret@github.com/acme denied".into())
    });
    let message = outcome.unwrap_err();
    assert!(!message.contains("secret"), "{message}");
    let listed = repositories::listing(&ws);
    assert!(!listed.to_string().contains("secret"));
    assert!(listed["repositories"][0]["error"].is_string());
    repositories::load(&ws, &id, true, |_, _, _| {
        Ok(repositories::LoadOutcome {
            label: "acme".into(),
            files: 3,
            ..Default::default()
        })
    })
    .unwrap();
    let listed = repositories::listing(&ws);
    assert!(listed["repositories"][0].get("error").is_none());
    assert_eq!(listed["repositories"][0]["files"], json!(3));
    // stored credentials from an older version are removed on read
    ws.set_section("repositories", json!({"items": [{"id": "x", "url": "https://u:p@host/r.git", "error": "https://u:p@host"}], "active": "x"})).unwrap();
    let cleaned = repositories::listing(&ws).to_string();
    assert!(!cleaned.contains("u:p@"), "{cleaned}");
    assert_eq!(repositories::clear_all(&ws).unwrap(), 1);
    assert!(repositories::activate(&ws, "x").is_err());
}

#[test]
fn lookup_of_folds_names() {
    let scopes = vec![rule_scope(cond("a", "eq", json!("x")), "My Scope")];
    assert!(lookup_of(&scopes).contains_key("my scope"));
    assert!(get_scope(&Workspace::in_memory(), "nothing").is_none());
}
