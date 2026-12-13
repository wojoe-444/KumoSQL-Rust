//! Production schedules through the public path: loaded projects, workflow and release records,
//! disabled actions, release compilation overrides and every case that stays unresolved.

use std::collections::BTreeMap;

use kumosql_pipeline::workflow_configs::{
    parse_release_configs, parse_release_configs_in, parse_workflow_configs, release_target,
    resolve_schedules, scheduled_models, ReleaseConfig, ScheduleOptions, ScheduleStatus,
    WorkflowConfig,
};
use kumosql_pipeline::*;
use serde_json::{json, Value};

fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const SETTINGS: (&str, &str) = (
    "workflow_settings.yaml",
    "defaultProject: p\ndefaultDataset: d\n",
);

/// `a` <- `b` (disabled) <- `c`; `e` is tagged and disabled; `f` stands alone.
fn chain(b_disabled: bool) -> Pipeline {
    let b = format!(
        "config {{ type: \"table\", disabled: {b_disabled} }}\nSELECT x FROM ${{ref(\"a\")}}"
    );
    let f = files(&[
        SETTINGS,
        (
            "definitions/a.sqlx",
            "config { type: \"table\", tags: [\"daily\"] }\nSELECT 1 AS x",
        ),
        ("definitions/b.sqlx", &b),
        (
            "definitions/c.sqlx",
            "config { type: \"table\" }\nSELECT x FROM ${ref(\"b\")}",
        ),
        (
            "definitions/e.sqlx",
            "config { type: \"table\", tags: [\"daily\"], disabled: true }\nSELECT 2 AS y",
        ),
        (
            "definitions/f.sqlx",
            "config { type: \"table\", schema: \"other\" }\nSELECT 3 AS z",
        ),
    ]);
    load_from_files(&f, None).unwrap()
}

fn workflow(name: &str, invocation: Value) -> Value {
    json!({
        "name": format!("projects/p/locations/l/repositories/r/workflowConfigs/{name}"),
        "cronSchedule": "0 2 * * *",
        "timeZone": "Europe/Paris",
        "releaseConfig": "projects/p/locations/l/repositories/r/releaseConfigs/production",
        "invocationConfig": invocation,
    })
}

fn rows(configs: Vec<Value>) -> Vec<WorkflowConfig> {
    parse_workflow_configs(&json!({ "workflowConfigs": configs }), "r", "production")
}

fn plain_release() -> Vec<ReleaseConfig> {
    parse_release_configs(&json!({"releaseConfigs": [
        {"name": "projects/p/locations/l/repositories/r/releaseConfigs/production", "gitCommitish": "main"}
    ]}))
}

fn keys<T>(map: &BTreeMap<String, T>) -> Vec<&str> {
    map.keys().map(String::as_str).collect()
}

// ------------------------------------------------------------------------ disabled actions

#[test]
fn select_all_leaves_disabled_actions_out_and_keeps_schedule_metadata() {
    let p = chain(true);
    let scheduled = scheduled_models(&p, &rows(vec![workflow("all", json!({}))]));
    assert_eq!(keys(&scheduled), ["p.d.a", "p.d.c", "p.other.f"]);
    let entry = &scheduled["p.d.a"][0];
    assert_eq!(entry.config, "all");
    assert_eq!(entry.repo, "r");
    assert_eq!(entry.cron.as_deref(), Some("0 2 * * *"));
    assert_eq!(entry.time_zone.as_deref(), Some("Europe/Paris"));
}

#[test]
fn toggling_one_action_disabled_removes_only_that_action() {
    let all = rows(vec![workflow("all", json!({}))]);
    let enabled = scheduled_models(&chain(false), &all);
    let disabled = scheduled_models(&chain(true), &all);
    assert!(enabled.contains_key("p.d.b"));
    assert!(!disabled.contains_key("p.d.b"));
    let mut without_b = enabled.clone();
    without_b.remove("p.d.b");
    assert_eq!(without_b, disabled);
}

#[test]
fn tags_and_explicit_targets_skip_disabled_actions() {
    let p = chain(true);
    let scheduled = scheduled_models(
        &p,
        &rows(vec![
            workflow("tagged", json!({"includedTags": ["daily"]})),
            workflow(
                "named",
                json!({"includedTargets": [{"database": "p", "schema": "d", "name": "b"}]}),
            ),
        ]),
    );
    assert_eq!(keys(&scheduled), ["p.d.a"]);
    assert_eq!(scheduled["p.d.a"][0].config, "tagged");
}

#[test]
fn upstream_expansion_passes_through_a_disabled_intermediate() {
    let p = chain(true);
    let scheduled = scheduled_models(
        &p,
        &rows(vec![workflow(
            "up",
            json!({"includedTargets": [{"database": "p", "schema": "d", "name": "c"}],
                   "transitiveDependenciesIncluded": true}),
        )]),
    );
    assert_eq!(keys(&scheduled), ["p.d.a", "p.d.c"]);
}

#[test]
fn downstream_expansion_passes_through_a_disabled_intermediate() {
    let p = chain(true);
    let scheduled = scheduled_models(
        &p,
        &rows(vec![workflow(
            "down",
            json!({"includedTags": ["daily"], "transitiveDependentsIncluded": true}),
        )]),
    );
    assert_eq!(keys(&scheduled), ["p.d.a", "p.d.c"]);
}

#[test]
fn disabled_workflows_and_other_releases_select_nothing() {
    let p = chain(false);
    let mut off = workflow("off", json!({}));
    off["disabled"] = json!(true);
    let mut staging = workflow("staging", json!({}));
    staging["releaseConfig"] =
        json!("projects/p/locations/l/repositories/r/releaseConfigs/staging");
    let rows = rows(vec![off, staging]);
    assert!(scheduled_models(&p, &rows).is_empty());
    let resolved = resolve_schedules(&p, &rows, &plain_release(), &ScheduleOptions::default());
    assert!(resolved.schedules.is_empty());
    assert!(resolved
        .workflows
        .iter()
        .all(|w| w.status == ScheduleStatus::Inactive));
}

#[test]
fn resolution_reports_the_disabled_actions_it_skipped() {
    let p = chain(true);
    let resolved = resolve_schedules(
        &p,
        &rows(vec![workflow(
            "up",
            json!({"includedTargets": [{"database": "p", "schema": "d", "name": "c"}],
                   "transitiveDependenciesIncluded": true}),
        )]),
        &plain_release(),
        &ScheduleOptions::default(),
    );
    let w = &resolved.workflows[0];
    assert_eq!(w.status, ScheduleStatus::Resolved);
    assert_eq!(w.models, ["p.d.a", "p.d.c"]);
    assert_eq!(w.disabled_skipped, ["p.d.b"]);
    assert_eq!(w.git_commitish.as_deref(), Some("main"));
    assert_eq!(keys(&resolved.schedules), ["p.d.a", "p.d.c"]);
}

#[test]
fn a_computed_disabled_flag_is_reported() {
    let f = files(&[
        SETTINGS,
        (
            "definitions/a.sqlx",
            "config { type: \"table\", disabled: dataform.projectConfig.vars.off == \"yes\" }\nSELECT 1 AS x",
        ),
    ]);
    let p = load_from_files(&f, None).unwrap();
    let resolved = resolve_schedules(
        &p,
        &rows(vec![workflow("all", json!({}))]),
        &plain_release(),
        &ScheduleOptions::default(),
    );
    assert_eq!(resolved.workflows[0].models, ["p.d.a"]);
    assert_eq!(resolved.workflows[0].disabled_unknown, ["p.d.a"]);
}

// ------------------------------------------------------------------------ release overrides

/// `orders` takes the defaults, `fixed` names its project, `other` names its dataset, `chk` is an
/// assertion; `tagged` carries a tag and `child` reads it.
fn release_project() -> Pipeline {
    let f = files(&[
        SETTINGS,
        (
            "definitions/orders.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id",
        ),
        (
            "definitions/fixed.sqlx",
            "config { type: \"table\", database: \"shared\" }\nSELECT 1 AS id",
        ),
        (
            "definitions/other.sqlx",
            "config { type: \"table\", schema: \"mart\" }\nSELECT 1 AS id",
        ),
        (
            "definitions/chk.sqlx",
            "config { type: \"assertion\" }\nSELECT * FROM ${ref(\"orders\")} WHERE id IS NULL",
        ),
        (
            "definitions/tagged.sqlx",
            "config { type: \"table\", tags: [\"hourly\"] }\nSELECT id FROM ${ref(\"orders\")}",
        ),
        (
            "definitions/child.sqlx",
            "config { type: \"table\" }\nSELECT id FROM ${ref(\"tagged\")}",
        ),
    ]);
    load_from_files(&f, None).unwrap()
}

fn release(compilation: Value) -> Vec<ReleaseConfig> {
    parse_release_configs(&json!({"releaseConfigs": [{
        "name": "projects/p/locations/l/repositories/r/releaseConfigs/production",
        "gitCommitish": "v1",
        "codeCompilationConfig": compilation,
    }]}))
}

fn target(database: &str, schema: &str, name: &str) -> Value {
    json!({"database": database, "schema": schema, "name": name})
}

#[test]
fn suffix_prefix_and_database_overrides_rename_targets() {
    let p = release_project();
    let releases = release(json!({
        "defaultDatabase": "prodproj", "schemaSuffix": "prod", "tablePrefix": "x",
        "databaseSuffix": "eu", "assertionSchema": "qa"
    }));
    let rel = &releases[0];
    let named = |key: &str| release_target(&p, &p.models[key], rel).unwrap().key();
    assert_eq!(named("p.d.orders"), "prodproj_eu.d_prod.x_orders");
    assert_eq!(named("shared.d.fixed"), "shared_eu.d_prod.x_fixed");
    assert_eq!(named("p.mart.other"), "prodproj_eu.mart_prod.x_other");
    assert_eq!(named("p.d.chk"), "prodproj_eu.qa_prod.x_chk");

    let resolved = resolve_schedules(
        &p,
        &rows(vec![workflow(
            "named",
            json!({"includedTargets": [
                target("prodproj_eu", "d_prod", "x_orders"),
                target("shared_eu", "d_prod", "x_fixed"),
                target("p", "d", "orders"),
            ]}),
        )]),
        &releases,
        &ScheduleOptions::default(),
    );
    let w = &resolved.workflows[0];
    assert_eq!(w.status, ScheduleStatus::Resolved);
    // keyed by the pipeline's models as loaded
    assert_eq!(keys(&resolved.schedules), ["p.d.orders", "shared.d.fixed"]);
    // the target as the project names it is not the release's table
    assert_eq!(w.unmatched_targets, ["p.d.orders"]);
    assert!(w.ambiguous_targets.is_empty() && w.collisions.is_empty());
}

#[test]
fn without_overrides_targets_match_as_loaded() {
    let p = release_project();
    let rows = rows(vec![workflow(
        "named",
        json!({"includedTargets": [target("p", "d", "orders")]}),
    )]);
    let releases = plain_release();
    let resolved = resolve_schedules(&p, &rows, &releases, &ScheduleOptions::default());
    assert_eq!(keys(&resolved.schedules), ["p.d.orders"]);
    assert_eq!(resolved.schedules, scheduled_models(&p, &rows));
    assert!(resolved.workflows[0].unmatched_targets.is_empty());
}

#[test]
fn tags_and_dependencies_resolve_under_a_renaming_release() {
    let p = release_project();
    let releases = release(json!({"schemaSuffix": "prod"}));
    let resolved = resolve_schedules(
        &p,
        &rows(vec![
            workflow(
                "hourly",
                json!({"includedTags": ["hourly"], "transitiveDependenciesIncluded": true}),
            ),
            workflow(
                "down",
                json!({"includedTargets": [target("p", "d_prod", "orders")],
                       "transitiveDependentsIncluded": true}),
            ),
        ]),
        &releases,
        &ScheduleOptions::default(),
    );
    assert_eq!(
        by_name(&resolved, "hourly").models,
        ["p.d.orders", "p.d.tagged"]
    );
    assert_eq!(
        by_name(&resolved, "down").models,
        ["p.d.child", "p.d.chk", "p.d.orders", "p.d.tagged"]
    );
}

#[test]
fn disabled_actions_stay_out_under_a_release() {
    let p = chain(true);
    let resolved = resolve_schedules(
        &p,
        &rows(vec![workflow(
            "named",
            json!({"includedTargets": [target("p", "d_prod", "b"), target("p", "d_prod", "c")],
                   "transitiveDependenciesIncluded": true}),
        )]),
        &release(json!({"schemaSuffix": "prod"})),
        &ScheduleOptions::default(),
    );
    let w = &resolved.workflows[0];
    assert_eq!(w.models, ["p.d.a", "p.d.c"]);
    assert_eq!(w.disabled_skipped, ["p.d.b"]);
}

#[test]
fn a_release_default_that_collides_selects_neither_model() {
    let f = files(&[
        SETTINGS,
        (
            "definitions/orders.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id",
        ),
        (
            "definitions/mart_orders.sqlx",
            "config { type: \"table\", schema: \"mart\", name: \"orders\" }\nSELECT 2 AS id",
        ),
    ]);
    let p = load_from_files(&f, None).unwrap();
    let rows = rows(vec![workflow(
        "named",
        json!({"includedTargets": [target("p", "mart", "orders")]}),
    )]);
    // control: without the release default the target names one model
    let plain = resolve_schedules(&p, &rows, &plain_release(), &ScheduleOptions::default());
    assert_eq!(keys(&plain.schedules), ["p.mart.orders"]);

    let resolved = resolve_schedules(
        &p,
        &rows,
        &release(json!({"defaultSchema": "mart"})),
        &ScheduleOptions::default(),
    );
    let w = &resolved.workflows[0];
    assert!(resolved.schedules.is_empty());
    assert_eq!(w.collisions, [vec!["p.d.orders", "p.mart.orders"]]);
    assert_eq!(w.ambiguous_targets.len(), 1);
    assert_eq!(
        w.ambiguous_targets[0].models,
        ["p.d.orders", "p.mart.orders"]
    );
}

#[test]
fn repositories_and_missing_or_ambiguous_releases_are_distinguished() {
    let p = chain(false);
    let configs = |repo: &str| {
        parse_workflow_configs(
            &json!({"workflowConfigs": [{"name": "w/all", "cronSchedule": "0 1 * * *",
                "releaseConfig": format!("projects/p/locations/l/repositories/{repo}/releaseConfigs/production")}]}),
            repo,
            "production",
        )
    };
    let mut both = configs("r1");
    both.extend(configs("r2"));
    let releases = parse_release_configs(&json!({"releaseConfigs": [
        {"name": "projects/p/locations/l/repositories/r1/releaseConfigs/production", "gitCommitish": "one"},
        {"name": "projects/p/locations/l/repositories/r2/releaseConfigs/production", "gitCommitish": "two"},
    ]}));

    // each row takes its own repository's release
    let resolved = resolve_schedules(&p, &both, &releases, &ScheduleOptions::default());
    assert_eq!(resolved.workflows[0].git_commitish.as_deref(), Some("one"));
    assert_eq!(resolved.workflows[1].git_commitish.as_deref(), Some("two"));

    // rows of another repository than the pipeline's select nothing
    let options = ScheduleOptions {
        repository: Some("projects/p/locations/l/repositories/r1".into()),
    };
    let resolved = resolve_schedules(&p, &both, &releases, &options);
    assert_eq!(resolved.workflows[0].status, ScheduleStatus::Resolved);
    assert_eq!(
        resolved.workflows[1].status,
        ScheduleStatus::OtherRepository
    );
    assert!(resolved.schedules["p.d.a"].iter().all(|e| e.repo == "r1"));

    // no release for the row's repository
    let missing = resolve_schedules(&p, &configs("r3"), &releases, &ScheduleOptions::default());
    assert_eq!(missing.workflows[0].status, ScheduleStatus::MissingRelease);
    assert!(missing.schedules.is_empty());

    // two releases of that name whose repository is unknown
    let unnamed = parse_release_configs(&json!([
        {"name": "production", "gitCommitish": "one"},
        {"name": "production", "gitCommitish": "two"},
    ]));
    let ambiguous = resolve_schedules(&p, &configs("r1"), &unnamed, &ScheduleOptions::default());
    assert_eq!(
        ambiguous.workflows[0].status,
        ScheduleStatus::AmbiguousRelease
    );
    assert_eq!(ambiguous.workflows[0].release_candidates.len(), 2);
    assert!(ambiguous.schedules.is_empty());

    // a bare list read for one repository
    let one = parse_release_configs_in(&json!([{"name": "production"}]), "repositories/r1");
    assert_eq!(one[0].repo, "r1");
    let resolved = resolve_schedules(&p, &configs("r1"), &one, &ScheduleOptions::default());
    assert_eq!(resolved.workflows[0].status, ScheduleStatus::Resolved);
}

#[test]
fn compiled_graphs_cannot_be_renamed_and_say_so() {
    let graph = json!({"tables": [
        {"target": {"database": "p", "schema": "d", "name": "orders"}, "type": "table",
         "query": "SELECT 1 AS id", "tags": ["hourly"]},
    ]});
    let p = load_compiled_graph_value(&graph, None).unwrap();
    let rows = rows(vec![
        workflow(
            "named",
            json!({"includedTargets": [target("p", "d_prod", "orders")]}),
        ),
        workflow("hourly", json!({"includedTags": ["hourly"]})),
    ]);
    let resolved = resolve_schedules(
        &p,
        &rows,
        &release(json!({"schemaSuffix": "prod"})),
        &ScheduleOptions::default(),
    );
    let named = by_name(&resolved, "named");
    assert!(named.models.is_empty());
    assert_eq!(named.unmatched_targets, ["p.d_prod.orders"]);
    assert_eq!(named.unresolved_models[0].model, "p.d.orders");
    // tags do not depend on names
    assert_eq!(by_name(&resolved, "hourly").models, ["p.d.orders"]);
    // no overrides: the compiled targets stand
    let plain = resolve_schedules(&p, &rows, &plain_release(), &ScheduleOptions::default());
    assert!(by_name(&plain, "named").unresolved_models.is_empty());
}

#[test]
fn computed_names_with_other_release_vars_are_unresolved() {
    let f = files(&[
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\nvars:\n  env: dev\n",
        ),
        (
            "definitions/orders.sqlx",
            "config { type: \"table\", schema: dataform.projectConfig.vars.env }\nSELECT 1 AS id",
        ),
    ]);
    let p = load_from_files(&f, None).unwrap();
    let key = p.models.keys().next().unwrap().clone();
    let rows = rows(vec![workflow(
        "named",
        json!({"includedTargets": [target("p", "prod", "orders")]}),
    )]);
    let releases = release(json!({"vars": {"env": "prod"}, "builtinAssertionNamePrefix": "x"}));
    let resolved = resolve_schedules(&p, &rows, &releases, &ScheduleOptions::default());
    let w = &resolved.workflows[0];
    assert!(w.vars_differ);
    assert_eq!(w.unsupported_settings, ["builtinAssertionNamePrefix"]);
    assert!(w.models.is_empty());
    assert_eq!(w.unresolved_models[0].model, key);
    // the same vars as the project: nothing to recompute
    let same = release(json!({"vars": {"env": "dev"}}));
    let resolved = resolve_schedules(&p, &rows, &same, &ScheduleOptions::default());
    assert!(!resolved.workflows[0].vars_differ);
    assert!(resolved.workflows[0].unresolved_models.is_empty());
}

fn by_name<'r>(
    resolution: &'r kumosql_pipeline::workflow_configs::ScheduleResolution,
    config: &str,
) -> &'r kumosql_pipeline::workflow_configs::WorkflowResolution {
    resolution
        .workflows
        .iter()
        .find(|w| w.config == config)
        .unwrap()
}
