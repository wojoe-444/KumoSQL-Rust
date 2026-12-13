//! Declared BigQuery policy tags through the public path: SQLX and compiled projects, nested
//! fields, serialization and snapshot comparison.

use std::collections::BTreeMap;

use kumosql_pipeline::*;
use serde_json::json;

fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const PII: &str = "projects/p/locations/us/taxonomies/1/policyTags/pii";
const RESTRICTED: &str = "projects/p/locations/us/taxonomies/1/policyTags/restricted";

fn customers(columns: &str) -> String {
    format!(
        "config {{ type: \"table\", columns: {columns} }}\nSELECT 1 AS id, STRUCT('a' AS email) AS billing, STRUCT('b' AS email) AS shipping, 'n' AS note"
    )
}

const TAGGED: &str = r#"{
    id: { description: "the key", bigqueryPolicyTags: ["projects/p/locations/us/taxonomies/1/policyTags/pii", "projects/p/locations/us/taxonomies/1/policyTags/restricted"] },
    billing: { description: "billing record", columns: { email: { description: "billing email", bigqueryPolicyTags: ["projects/p/locations/us/taxonomies/1/policyTags/pii"] } } },
    shipping: { columns: { email: { bigqueryPolicyTags: "projects/p/locations/us/taxonomies/1/policyTags/restricted" } } },
    note: "plain text",
    secret: { bigqueryPolicyTags: [constants.secretTag] },
    cleared: { bigqueryPolicyTags: [] }
}"#;

fn project(columns: &str) -> Pipeline {
    let customers = customers(columns);
    let f = files(&[
        (
            "workflow_settings.yaml",
            "defaultProject: p\ndefaultDataset: d\n",
        ),
        ("definitions/customers.sqlx", &customers),
        (
            "definitions/emails.sqlx",
            "config { type: \"table\" }\nSELECT billing.email AS email FROM ${ref(\"customers\")}",
        ),
    ]);
    load_from_files(&f, None).unwrap()
}

#[test]
fn sqlx_tags_are_kept_per_field_path() {
    let p = project(TAGGED);
    let m = &p.models["p.d.customers"];
    assert_eq!(m.policy_tags_at(&["id"]).unwrap().tags, [PII, RESTRICTED]);
    // nested fields that share a leaf name stay apart
    assert_eq!(m.policy_tags_at(&["billing", "email"]).unwrap().tags, [PII]);
    assert_eq!(
        m.policy_tags_at(&["SHIPPING", "Email"]).unwrap().tags,
        [RESTRICTED]
    );
    assert!(m.policy_tags_at(&["email"]).is_none());
    assert!(m.policy_tags_at(&["billing"]).is_none());
    // no declaration is not an empty one
    assert!(m.policy_tags_at(&["note"]).is_none());
    let cleared = m.policy_tags_at(&["cleared"]).unwrap();
    assert!(cleared.tags.is_empty() && cleared.is_complete());
    // a computed tag is unresolved, and the expression is not echoed
    let secret = m.policy_tags_at(&["secret"]).unwrap();
    assert!(!secret.is_complete());
    assert!(secret.tags.is_empty());
    assert!(!secret.unresolved.as_deref().unwrap().contains("secretTag"));
    for d in &p.diagnostics {
        assert!(!d.message.contains("secretTag") && !d.message.contains("policyTags/"));
    }
    // descriptions are unchanged
    assert_eq!(m.columns_doc["id"]["description"], "the key");
    assert_eq!(m.columns_doc["billing"]["description"], "billing record");
    assert_eq!(m.columns_doc["note"]["description"], "plain text");
}

#[test]
fn declarations_are_not_lineage() {
    let p = project(TAGGED);
    // `emails.email` comes from the tagged `billing.email`, but declares nothing itself
    assert!(p.models["p.d.emails"].policy_tags.is_empty());
}

#[test]
fn a_computed_columns_block_is_unresolved_for_every_column() {
    let p = project("constants.columns");
    let tags = &p.models["p.d.customers"].policy_tags;
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].path, ["*"]);
    assert!(!tags[0].is_complete());
    let nested = project("{ billing: { columns: helpers.fields() } }");
    let tags = &nested.models["p.d.customers"].policy_tags;
    assert_eq!(tags[0].path, ["billing", "*"]);
}

#[test]
fn tags_serialize_and_load_back() {
    let p = project(TAGGED);
    let model = &p.models["p.d.customers"];
    let value = serde_json::to_value(model).unwrap();
    assert_eq!(value["policy_tags"][1]["path"], json!(["billing", "email"]));
    let back: Model = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(&back, model);
    // a model with no declaration writes no field, and an older record still loads
    let plain = serde_json::to_value(&p.models["p.d.emails"]).unwrap();
    assert!(plain.get("policy_tags").is_none());
    let mut old = value;
    old.as_object_mut().unwrap().remove("policy_tags");
    let old: Model = serde_json::from_value(old).unwrap();
    assert!(old.policy_tags.is_empty());
}

#[test]
fn a_tag_only_change_shows_in_the_snapshot_diff() {
    let before = project(TAGGED);
    // `id` loses one tag, `billing.email` loses its tags, `shipping.email` is unchanged
    let changed = TAGGED
        .replace(
            r#"bigqueryPolicyTags: ["projects/p/locations/us/taxonomies/1/policyTags/pii", "projects/p/locations/us/taxonomies/1/policyTags/restricted"]"#,
            r#"bigqueryPolicyTags: ["projects/p/locations/us/taxonomies/1/policyTags/pii"]"#,
        )
        .replace(
            r#"description: "billing email", bigqueryPolicyTags: ["projects/p/locations/us/taxonomies/1/policyTags/pii"]"#,
            r#"description: "billing email""#,
        );
    let after = project(&changed);
    let diff = diff_pipelines(&before, &after);
    assert_eq!(diff.changed.len(), 1);
    let table = &diff.changed[0];
    assert_eq!(table.table, "p.d.customers");
    assert!(!table.sql_changed && table.changed_lineage.is_empty());
    assert!(table.added_columns.is_empty() && table.removed_columns.is_empty());
    let paths: Vec<String> = table
        .policy_tags_changed
        .iter()
        .map(|c| c.path.join("."))
        .collect();
    assert_eq!(paths, ["billing.email", "id"]);
    let removed = &table.policy_tags_changed[0];
    assert_eq!(removed.before.as_ref().unwrap().tags, [PII]);
    assert!(removed.after.is_none());
    let narrowed = &table.policy_tags_changed[1];
    assert_eq!(narrowed.after.as_ref().unwrap().tags, [PII]);
    // the reader of the tagged column is not reported as changed
    assert!(diff.changed.iter().all(|t| t.table != "p.d.emails"));
    // the change serializes
    let value = serde_json::to_value(&diff).unwrap();
    assert!(value["changed"][0]["policy_tags_changed"].is_array());
}

#[test]
fn unchanged_and_untagged_projects_diff_empty() {
    assert!(diff_pipelines(&project(TAGGED), &project(TAGGED)).is_empty());
    let plain = project("{ note: \"plain text\" }");
    assert!(plain.models["p.d.customers"].policy_tags.is_empty());
    assert!(diff_pipelines(&plain, &project("{ note: \"plain text\" }")).is_empty());
    let diff = serde_json::to_value(diff_pipelines(&plain, &project(TAGGED))).unwrap();
    assert!(diff["changed"][0].get("policy_tags_changed").is_some());
}

fn compiled(columns: serde_json::Value) -> Pipeline {
    let graph = json!({"tables": [
        {"target": {"database": "p", "schema": "d", "name": "customers"}, "type": "table",
         "query": "SELECT 1 AS id",
         "actionDescriptor": {"description": "people", "columns": columns}},
    ]});
    load_compiled_graph_value(&graph, None).unwrap()
}

#[test]
fn compiled_descriptors_keep_tags_and_descriptions() {
    let p = compiled(json!([
        {"path": ["id"], "description": "the key", "bigqueryPolicyTags": [PII, RESTRICTED]},
        {"path": ["billing", "email"], "bigqueryPolicyTags": [PII]},
        {"path": ["shipping", "email"], "bigqueryPolicyTags": [RESTRICTED]},
        {"path": ["note"], "description": "plain text"},
    ]));
    let m = &p.models["p.d.customers"];
    assert_eq!(m.policy_tags_at(&["id"]).unwrap().tags, [PII, RESTRICTED]);
    assert_eq!(m.policy_tags_at(&["billing", "email"]).unwrap().tags, [PII]);
    assert_eq!(
        m.policy_tags_at(&["shipping", "email"]).unwrap().tags,
        [RESTRICTED]
    );
    assert!(m.policy_tags_at(&["note"]).is_none());
    assert_eq!(m.columns_doc["id"]["description"], "the key");
    assert_eq!(m.columns_doc["note"]["description"], "plain text");

    let removed = compiled(json!([
        {"path": ["id"], "description": "the key", "bigqueryPolicyTags": [PII, RESTRICTED]},
        {"path": ["billing", "email"]},
        {"path": ["shipping", "email"], "bigqueryPolicyTags": [RESTRICTED]},
        {"path": ["note"], "description": "plain text"},
    ]));
    let diff = diff_pipelines(&p, &removed);
    assert_eq!(diff.changed.len(), 1);
    let change = &diff.changed[0].policy_tags_changed;
    assert_eq!(change.len(), 1);
    assert_eq!(change[0].path, ["billing", "email"]);
    assert!(change[0].after.is_none());

    // a compiled project without tags: no entries
    let plain = compiled(json!([{"path": ["id"], "description": "the key"}]));
    assert!(plain.models["p.d.customers"].policy_tags.is_empty());
}
