//! Inline assertion scope kept through loading (#56): every `nonNull`, `uniqueKey`, `uniqueKeys` and
//! `rowConditions` claim with its text and place, computed entries kept as unknown, standalone
//! assertion actions with their references and status, and old serialized models still loading.

use std::collections::BTreeMap;

use kumosql_pipeline::*;
use serde_json::json;

fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

const SETTINGS: &str = "defaultProject: p\ndefaultDataset: d\n";

fn load(pairs: &[(&str, &str)]) -> Pipeline {
    let mut all = vec![("workflow_settings.yaml", SETTINGS)];
    all.extend_from_slice(pairs);
    load_from_files(&files(&all), None).unwrap()
}

fn cols(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// The text of `file` a span covers.
fn text_at<'a>(file: &'a str, span: &SourceSpan) -> &'a str {
    let lines: Vec<&str> = file.split('\n').collect();
    assert_eq!(
        span.line, span.end_line,
        "a one-line span in these fixtures"
    );
    let line = lines[span.line as usize - 1];
    let chars: Vec<char> = line.chars().collect();
    let slice: String = chars[span.column as usize - 1..span.end_column as usize - 1]
        .iter()
        .collect();
    Box::leak(slice.into_boxed_str())
}

const ORDERS: &str = r#"config {
  type: "table",
  assertions: {
    nonNull: ["order_id", "customer_id"],
    uniqueKey: ["order_id"],
    uniqueKeys: [["customer_id", "order_date"], {uniqueKey: ["sku", "line_no", "order_id"]}],
    rowConditions: ["amount >= 0", "status IN ('open', 'closed')", "start_date <= end_date"],
  },
}
SELECT 1 AS order_id, 2 AS customer_id"#;

#[test]
fn composite_keys_and_multiple_conditions_keep_text_and_place() {
    let p = load(&[("definitions/orders.sqlx", ORDERS)]);
    let scope = &p.models["p.d.orders"].assertion_scope;
    assert!(scope.is_complete());
    assert_eq!(scope.claims.len(), 2 + 1 + 2 + 3);
    let non_null: Vec<_> = scope.of_kind(AssertionClaimKind::NonNull).collect();
    assert_eq!(non_null[0].columns, cols(&["order_id"]));
    assert_eq!(non_null[1].columns, cols(&["customer_id"]));
    assert_eq!(non_null[0].config_key, "assertions.nonNull");
    assert_eq!(non_null[0].origin, ClaimOrigin::InlineConfig);
    let unique: Vec<_> = scope.of_kind(AssertionClaimKind::UniqueKey).collect();
    assert_eq!(unique.len(), 1);
    assert_eq!(unique[0].columns, cols(&["order_id"]));
    let keys: Vec<_> = scope.of_kind(AssertionClaimKind::UniqueKeys).collect();
    assert_eq!(keys[0].columns, cols(&["customer_id", "order_date"]));
    assert_eq!(keys[1].columns, cols(&["sku", "line_no", "order_id"]));
    assert_eq!(
        keys[1].expression.as_deref(),
        Some(r#"{uniqueKey: ["sku", "line_no", "order_id"]}"#)
    );
    let conditions: Vec<_> = scope.of_kind(AssertionClaimKind::RowCondition).collect();
    let written: Vec<_> = conditions
        .iter()
        .map(|c| c.condition.as_deref().unwrap())
        .collect();
    assert_eq!(
        written,
        vec![
            "amount >= 0",
            "status IN ('open', 'closed')",
            "start_date <= end_date"
        ]
    );
    // every claim points at the text it was read from
    for claim in &scope.claims {
        let span = claim.span.as_ref().expect("a span");
        assert_eq!(span.path, "definitions/orders.sqlx");
        assert_eq!(
            text_at(ORDERS, span),
            claim.expression.as_deref().unwrap(),
            "{claim:?}"
        );
    }
    assert_eq!(conditions[1].span.as_ref().unwrap().line, 7);
    assert_eq!(unique[0].span.as_ref().unwrap().column, 16);
    // the flat lists are what they were
    let m = &p.models["p.d.orders"];
    assert_eq!(m.non_null, cols(&["order_id", "customer_id"]));
    assert_eq!(m.assertion_unique_keys.len(), 3);
    assert_eq!(m.row_conditions.len(), 3);
}

#[test]
fn computed_entries_are_kept_as_unknown() {
    let file = r#"const keys = require("includes/keys");
config {
  type: "table",
  assertions: {
    nonNull: ["id", vars.second],
    uniqueKey: keys.grain,
    uniqueKeys: [["a"], ["b", suffix + "_c"]],
    rowConditions: [`amount > ${vars.floor}`, "ok = TRUE"],
  },
}
SELECT 1 AS id"#;
    let file = file.split_once('\n').unwrap().1;
    let p = load(&[("definitions/t.sqlx", file)]);
    let model = &p.models["p.d.t"];
    let scope = &model.assertion_scope;
    assert!(!scope.is_complete());
    let unknown: Vec<_> = scope
        .unresolved()
        .map(|c| (c.kind, c.expression.clone().unwrap()))
        .collect();
    assert_eq!(
        unknown,
        vec![
            (AssertionClaimKind::NonNull, "vars.second".to_string()),
            (AssertionClaimKind::UniqueKey, "keys.grain".to_string()),
            (
                AssertionClaimKind::UniqueKeys,
                r#"["b", suffix + "_c"]"#.to_string()
            ),
            (
                AssertionClaimKind::RowCondition,
                "`amount > ${vars.floor}`".to_string()
            ),
        ]
    );
    for claim in scope.unresolved() {
        assert!(
            claim.columns.is_empty() && claim.condition.is_none(),
            "{claim:?}"
        );
        assert!(claim.span.is_some());
    }
    // the literal siblings are still read
    let resolved: Vec<_> = scope.claims.iter().filter(|c| c.is_resolved()).collect();
    assert_eq!(resolved.len(), 3);
    assert_eq!(resolved[0].columns, cols(&["id"]));
    // the flat lists keep dropping computed lists, which is why the scope exists
    assert!(model.non_null.is_empty());
    assert!(model
        .config_reads_unread
        .iter()
        .any(|k| k.contains("nonNull")));
}

#[test]
fn a_computed_or_unreadable_config_is_an_unknown_block() {
    let p = load(&[
        (
            "definitions/shared.sqlx",
            "config { type: \"table\", assertions: shared.assertions }\nSELECT 1 AS id",
        ),
        (
            "definitions/spread.sqlx",
            "config { type: \"table\", ...base }\nSELECT 1 AS id",
        ),
        (
            "definitions/plain.sqlx",
            "config { type: \"table\" }\nSELECT 1 AS id",
        ),
    ]);
    let shared = &p.models["p.d.shared"].assertion_scope;
    assert!(!shared.is_complete());
    assert_eq!(shared.claims.len(), 1);
    assert_eq!(shared.claims[0].kind, AssertionClaimKind::Block);
    assert_eq!(
        shared.claims[0].expression.as_deref(),
        Some("shared.assertions")
    );
    assert!(!shared.config_unreadable);
    let spread = &p.models["p.d.spread"].assertion_scope;
    assert!(spread.config_unreadable && !spread.is_complete());
    assert_eq!(spread.claims[0].kind, AssertionClaimKind::Block);
    assert!(spread.claims[0].span.is_none());
    // no assertions block: nothing claimed, nothing unknown, nothing serialized
    let plain = &p.models["p.d.plain"];
    assert!(plain.assertion_scope.is_empty() && plain.assertion_scope.is_complete());
    assert!(!serde_json::to_string(plain)
        .unwrap()
        .contains("assertion_scope"));
}

#[test]
fn an_incremental_models_merge_key_is_not_an_assertion() {
    let p = load(&[(
        "definitions/events.sqlx",
        r#"config {
  type: "incremental",
  uniqueKey: ["event_id"],
  assertions: { uniqueKey: ["event_id", "ts"], nonNull: ["event_id"] },
}
SELECT 1 AS event_id, CURRENT_TIMESTAMP() AS ts"#,
    )]);
    let events = &p.models["p.d.events"];
    assert_eq!(events.kind, ModelKind::Incremental);
    let scope = &events.assertion_scope;
    let merge = scope.merge_key.as_ref().expect("the merge key");
    assert_eq!(merge.columns, cols(&["event_id"]));
    assert_eq!(merge.config_key, "uniqueKey");
    assert_eq!(scope.claims.len(), 2);
    assert!(scope
        .claims
        .iter()
        .all(|c| c.columns != cols(&["event_id"]) || c.kind == AssertionClaimKind::NonNull));
    assert_eq!(
        scope
            .of_kind(AssertionClaimKind::UniqueKey)
            .next()
            .unwrap()
            .columns,
        cols(&["event_id", "ts"])
    );
    // the flat list keeps both, as it always has, the claims-only list does not
    assert_eq!(events.unique_keys.len(), 2);
    assert_eq!(
        events.assertion_unique_keys,
        vec![cols(&["event_id", "ts"])]
    );
    // a computed merge key is unknown, not absent
    let computed = load(&[(
        "definitions/e2.sqlx",
        "config { type: \"incremental\", uniqueKey: keys }\nSELECT 1 AS k",
    )]);
    let merge = computed.models["p.d.e2"]
        .assertion_scope
        .merge_key
        .as_ref()
        .unwrap();
    assert!(merge.unresolved.is_some());
}

#[test]
fn standalone_assertions_keep_sql_references_and_disabled_status() {
    let p = load(&[
        ("definitions/orders.sqlx", "SELECT 1 AS id"),
        ("definitions/customers.sqlx", "SELECT 1 AS id"),
        (
            "definitions/orders_have_customers.sqlx",
            "config { type: \"assertion\", dependencies: [\"customers\"] }\nSELECT o.id FROM ${ref(\"orders\")} o LEFT JOIN ${ref(\"customers\")} c USING (id) WHERE c.id IS NULL",
        ),
        (
            "definitions/off.sqlx",
            "config { type: \"assertion\", disabled: true }\nSELECT id FROM ${ref(\"orders\")} WHERE id < 0",
        ),
        (
            "definitions/maybe_off.sqlx",
            "config { type: \"assertion\", disabled: vars.skip }\nSELECT id FROM ${ref(\"orders\")} WHERE id < 0",
        ),
        (
            "definitions/dynamic.sqlx",
            "config { type: \"assertion\" }\nSELECT id FROM ${ref(\"orders\")} WHERE ${vars.predicate}",
        ),
    ]);
    let joined = &p.models["p.d.orders_have_customers"];
    assert_eq!(joined.kind, ModelKind::Assertion);
    assert!(joined.sql.contains("LEFT JOIN"));
    let standalone = joined.standalone_assertion.as_ref().unwrap();
    let names: Vec<_> = standalone
        .references
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names, vec!["orders", "customers"]);
    assert_eq!(standalone.declared_dependencies.len(), 1);
    assert!(standalone.references_exact && standalone.is_complete());
    assert!(!standalone.is_generated());
    assert_eq!(standalone.disabled, DisabledState::Enabled);

    let off = &p.models["p.d.off"];
    assert!(off.disabled);
    assert_eq!(
        off.standalone_assertion.as_ref().unwrap().disabled,
        DisabledState::Disabled
    );

    // a computed `disabled` is unknown here even though Model::disabled reads it as false
    let maybe = &p.models["p.d.maybe_off"];
    assert!(!maybe.disabled);
    let maybe = maybe.standalone_assertion.as_ref().unwrap();
    assert_eq!(maybe.disabled, DisabledState::Unknown);
    assert!(!maybe.is_complete());

    let dynamic = &p.models["p.d.dynamic"];
    let dynamic = dynamic.standalone_assertion.as_ref().unwrap();
    assert_eq!(dynamic.unresolved_expressions, vec!["${vars.predicate}"]);
    assert!(!dynamic.is_complete());
    // only assertion actions carry the record
    assert!(p.models["p.d.orders"].standalone_assertion.is_none());
}

#[test]
fn a_disabled_model_records_its_status_on_the_scope() {
    let p = load(&[
        (
            "definitions/a.sqlx",
            "config { type: \"table\", disabled: true, assertions: { nonNull: [\"id\"] } }\nSELECT 1 AS id",
        ),
        (
            "definitions/b.sqlx",
            "config { type: \"table\", disabled: flag }\nSELECT 1 AS id",
        ),
    ]);
    assert_eq!(
        p.models["p.d.a"].assertion_scope.model_disabled,
        DisabledState::Disabled
    );
    assert!(p.models["p.d.a"].disabled);
    assert_eq!(p.models["p.d.a"].assertion_scope.claims.len(), 1);
    assert_eq!(
        p.models["p.d.b"].assertion_scope.model_disabled,
        DisabledState::Unknown
    );
}

#[test]
fn js_actions_keep_claims_without_places() {
    let p = load(&[(
        "definitions/t.js",
        r#"publish("t", { type: "table", assertions: { nonNull: ["id"], uniqueKey: ["id", "day"] } })
  .query(ctx => `SELECT 1 AS id, 2 AS day`);
"#,
    )]);
    let scope = &p.models["p.d.t"].assertion_scope;
    assert_eq!(scope.claims.len(), 2);
    assert_eq!(scope.claims[1].columns, cols(&["id", "day"]));
    assert!(scope.claims.iter().all(|c| c.span.is_none()));
}

fn compiled() -> Pipeline {
    let graph = json!({
        "projectConfig": {"defaultDatabase": "p", "defaultSchema": "d"},
        "tables": [
            {
                "target": {"database": "p", "schema": "d", "name": "orders"},
                "type": "incremental",
                "query": "SELECT 1 AS id",
                "uniqueKey": ["id"],
                "assertions": {
                    "nonNull": ["id"],
                    "uniqueKeys": [{"uniqueKey": ["a", "b"]}, 5],
                    "rowConditions": ["amount >= 0", "amount < 100"],
                },
            },
            {
                "target": {"database": "p", "schema": "d", "name": "gen"},
                "type": "table",
                "query": "SELECT 1 AS id",
            },
        ],
        "assertions": [
            {
                "target": {"database": "p", "schema": "d", "name": "d_gen_assertions_uniqueKey_0"},
                "parentAction": {"database": "p", "schema": "d", "name": "gen"},
                "query": "SELECT * FROM (SELECT id, COUNT(1) AS index_row_count FROM `p.d.gen` GROUP BY id) AS data WHERE index_row_count > 1",
                "dependencyTargets": [{"database": "p", "schema": "d", "name": "gen"}],
            },
            {
                "target": {"database": "p", "schema": "d", "name": "hand_written"},
                "query": "SELECT id FROM `p.d.gen` WHERE id < 0",
                "disabled": true,
                "dependencyTargets": [{"database": "p", "schema": "d", "name": "gen"}],
            },
        ],
    });
    load_compiled_graph_value(&graph, None).unwrap()
}

#[test]
fn compiled_graphs_keep_blocks_generated_claims_and_assertion_actions() {
    let p = compiled();
    let orders = &p.models["p.d.orders"].assertion_scope;
    assert!(orders
        .claims
        .iter()
        .all(|c| c.origin == ClaimOrigin::CompiledConfig));
    assert!(orders.claims.iter().all(|c| c.span.is_none()));
    assert_eq!(orders.of_kind(AssertionClaimKind::RowCondition).count(), 2);
    let keys: Vec<_> = orders.of_kind(AssertionClaimKind::UniqueKeys).collect();
    assert_eq!(keys[0].columns, cols(&["a", "b"]));
    assert!(keys[1].unresolved.is_some());
    assert!(!orders.is_complete());
    assert_eq!(orders.merge_key.as_ref().unwrap().columns, cols(&["id"]));

    let gen = &p.models["p.d.gen"].assertion_scope;
    assert_eq!(gen.claims.len(), 1);
    assert_eq!(gen.claims[0].origin, ClaimOrigin::GeneratedAssertionSql);
    assert_eq!(gen.claims[0].columns, cols(&["id"]));
    assert_eq!(
        gen.claims[0].derived_from.as_deref(),
        Some("p.d.d_gen_assertions_uniqueKey_0")
    );

    let generated = p.models["p.d.d_gen_assertions_uniqueKey_0"]
        .standalone_assertion
        .as_ref()
        .unwrap();
    assert_eq!(generated.parent.as_ref().unwrap().name, "gen");
    assert!(generated.is_generated() && !generated.references_exact);
    let by_hand = &p.models["p.d.hand_written"];
    assert!(by_hand.disabled);
    let by_hand = by_hand.standalone_assertion.as_ref().unwrap();
    assert!(by_hand.parent.is_none());
    assert_eq!(by_hand.disabled, DisabledState::Disabled);
    assert_eq!(by_hand.references.len(), 1);
}

#[test]
fn models_serialized_before_the_scope_existed_still_load() {
    let p = load(&[("definitions/orders.sqlx", ORDERS)]);
    let model = &p.models["p.d.orders"];
    let mut value = serde_json::to_value(model).unwrap();
    assert!(value.get("assertion_scope").is_some());
    let back: Model = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(&back, model);
    // what an older version wrote: neither field
    let object = value.as_object_mut().unwrap();
    object.remove("assertion_scope");
    object.remove("standalone_assertion");
    let old: Model = serde_json::from_value(value).unwrap();
    assert!(old.assertion_scope.is_empty());
    assert!(old.standalone_assertion.is_none());
    assert_eq!(old.non_null, model.non_null);
    // and a model built by hand starts without claims
    let plain = Model::new(Target::new("p", "d", "t"), ModelKind::Table, "SELECT 1");
    assert!(plain.assertion_scope.is_empty() && plain.standalone_assertion.is_none());
    let json = serde_json::to_string(&plain).unwrap();
    assert!(!json.contains("assertion_scope") && !json.contains("standalone_assertion"));
}
