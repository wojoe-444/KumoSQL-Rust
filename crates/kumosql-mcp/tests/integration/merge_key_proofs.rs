//! A model's `unique_keys` mixes the merge `uniqueKey` of an incremental table (nothing checks it)
//! with the keys of its `assertions` (Dataform runs them). The pipeline prover must rest a proof
//! on the second kind only: not on a merge key, not on the assertions of a model Dataform does
//! not run or may not run, and under a strict or snapshot contracts policy not on a Dataform
//! assertion at all.
//!
//! Both consumers are held to it: the pipeline prover (`prove_models`) and `compare_queries`.
//!
//! Every case asks the same question: is `SELECT DISTINCT id FROM m` the same query as
//! `SELECT id FROM m`? It is exactly when `id` is unique in `m`.

use super::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use kumosql_contracts::{Contract, ContractSet, ProverBridge};
use kumosql_facts::{
    AdmissionContext, Evidence, EvidenceTable, Fact, FactGraph, SelectionPolicy, Timestamp,
};
use kumosql_mcp::{Inputs, Project, Settings};
use kumosql_pipeline::{load_compiled_graph_value, load_from_files, Pipeline, SourceSchema};
use kumosql_refactor::pipeline_equivalence::{
    prove_models, prover_schema, prover_schema_with_contracts, ProveModelsOptions,
};
use serde_json::{json, Value};

const SETTINGS: &str = "defaultProject: p\ndefaultDataset: d\n";

fn files(pairs: &[(&str, String)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn schema() -> SourceSchema {
    let mut columns = indexmap::IndexMap::new();
    for c in ["id", "v"] {
        columns.insert(c.to_string(), "INT64".to_string());
    }
    let mut s = SourceSchema::new();
    s.insert("p.raw.events".into(), columns);
    s
}

/// `(model name, its config)`: each keyed model reads the events and has a `distinct_<name>` and a
/// `plain_<name>` view over it.
const KEYED: &[(&str, &str)] = &[
    // the merge key alone: what Dataform matches rows by when it merges
    ("merge_only", r#"type: "incremental", uniqueKey: ["id"]"#),
    // a real assertion on an incremental table
    (
        "asserted_incremental",
        r#"type: "incremental", uniqueKey: ["id"], assertions: { uniqueKey: ["id"] }"#,
    ),
    // a real assertion on a table, and nothing else
    (
        "asserted_table",
        r#"type: "table", assertions: { uniqueKey: ["id"] }"#,
    ),
    // the assertion of a model Dataform does not run
    (
        "disabled",
        r#"type: "table", disabled: true, assertions: { uniqueKey: ["id"] }"#,
    ),
    // `disabled` is computed: whether Dataform runs it is not known
    (
        "computed_disabled",
        r#"type: "table", disabled: dataform.projectConfig.vars.skip, assertions: { uniqueKey: ["id"] }"#,
    ),
    // the merge key is a different key than the one asserted
    (
        "other_asserted",
        r#"type: "incremental", uniqueKey: ["id"], assertions: { uniqueKey: ["v"] }"#,
    ),
];

fn project() -> Pipeline {
    let mut pairs: Vec<(String, String)> = vec![
        ("workflow_settings.yaml".into(), SETTINGS.into()),
        (
            "definitions/events.sqlx".into(),
            r#"config { type: "declaration", schema: "raw", name: "events" }"#.into(),
        ),
    ];
    for (name, config) in KEYED {
        pairs.push((
            format!("definitions/{name}.sqlx"),
            format!("config {{ {config} }}\nSELECT id, v FROM ${{ref(\"events\")}}\n"),
        ));
        pairs.push((
            format!("definitions/distinct_{name}.sqlx"),
            format!("config {{ type: \"view\" }}\nSELECT DISTINCT id FROM ${{ref(\"{name}\")}}\n"),
        ));
        pairs.push((
            format!("definitions/plain_{name}.sqlx"),
            format!("config {{ type: \"view\" }}\nSELECT id FROM ${{ref(\"{name}\")}}\n"),
        ));
    }
    let borrowed: Vec<(&str, String)> =
        pairs.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    load_from_files(&files(&borrowed), Some(schema())).unwrap()
}

fn bridge(policy: SelectionPolicy) -> Arc<ProverBridge> {
    let set = ContractSet::named("contracts.json");
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    Arc::new(ProverBridge::build(
        set.graph(),
        set.evidence(),
        policy,
        &ctx,
    ))
}

struct Verdict {
    proven: bool,
    assumptions: Vec<String>,
    excluded: Vec<String>,
}

/// Whether a proof discloses that the untyped key `id` of `m` compares by exact value. The models'
/// column types are not carried into the prover schema, so dropping `DISTINCT` over their key
/// rests on that premise (F-01: `DISTINCT` merges 'A' and 'a' under a case-insensitive collation).
fn assumes_exact_id(assumptions: &[String], name: &str) -> bool {
    assumptions.contains(&format!(
        "p.d.{name}.id {}",
        kumosql_prover::EXACT_VALUE_PREMISE
    ))
}

/// `compare_queries` reads the models' column types, so its proof rests on the declared type of
/// `id` instead, and says so.
fn discloses_exact_id(body: &Value, name: &str) -> bool {
    body["assumptions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a == &format!("p.d.{name}.id holds INT64 values (declared type)"))
}

fn ask(p: &Pipeline, name: &str, contracts: Option<Arc<ProverBridge>>) -> Verdict {
    let options = ProveModelsOptions {
        contracts,
        ..ProveModelsOptions::default()
    };
    let r = prove_models(
        p,
        &format!("distinct_{name}"),
        &format!("plain_{name}"),
        &options,
    )
    .unwrap();
    Verdict {
        proven: r.proven(),
        assumptions: r.assumptions,
        excluded: r.excluded_contracts,
    }
}

#[test]
fn the_loader_really_mixes_the_merge_key_into_unique_keys() {
    // the premise of every test below: this is what the consumers are given
    let p = project();
    let merge = &p.models["p.d.merge_only"];
    assert_eq!(merge.unique_keys, vec![vec!["id".to_string()]]);
    assert!(merge.assertion_unique_keys.is_empty());
    let computed = &p.models["p.d.computed_disabled"];
    assert!(!computed.disabled, "a computed `disabled` reads as false");
}

#[test]
fn a_merge_key_alone_proves_nothing_and_says_why() {
    let p = project();
    let v = ask(&p, "merge_only", None);
    assert!(!v.proven, "{:?}", v.assumptions);
    // the unique key is not in the schema, so the query pair is not proven; the schema keeps the
    // merge key out of the premises
    let schema = prover_schema(&p);
    assert!(schema
        .table("p.d.merge_only")
        .unwrap()
        .unique_keys
        .is_empty());
}

#[test]
fn a_real_assertion_proves_the_pair_and_the_proof_names_its_assumption() {
    let p = project();
    for name in ["asserted_table", "asserted_incremental"] {
        let v = ask(&p, name, None);
        assert!(v.proven, "{name}");
        assert!(
            v.assumptions
                .iter()
                .any(|a| a.contains("declared") || a.contains("assum")),
            "{name}: {:?}",
            v.assumptions
        );
        assert!(
            assumes_exact_id(&v.assumptions, name),
            "{name}: {:?}",
            v.assumptions
        );
        let schema = prover_schema(&p);
        assert_eq!(
            schema.table(&format!("p.d.{name}")).unwrap().unique_keys,
            vec![vec!["id".to_string()]]
        );
    }
}

#[test]
fn a_key_other_than_the_asserted_one_is_not_rescued_by_an_assertion_on_the_model() {
    // `v` is asserted; `id` is only the merge key
    let p = project();
    assert!(!ask(&p, "other_asserted", None).proven);
    let schema = prover_schema(&p);
    assert_eq!(
        schema.table("p.d.other_asserted").unwrap().unique_keys,
        vec![vec!["v".to_string()]]
    );
}

#[test]
fn a_disabled_model_and_a_model_with_computed_disabled_prove_nothing() {
    let p = project();
    for name in ["disabled", "computed_disabled"] {
        let v = ask(&p, name, None);
        assert!(!v.proven, "{name}");
        let schema = prover_schema(&p);
        assert!(
            schema
                .table(&format!("p.d.{name}"))
                .unwrap()
                .unique_keys
                .is_empty(),
            "{name}"
        );
    }
}

#[test]
fn what_was_left_out_is_reported_with_the_reason() {
    let p = project();
    let strict_free = bridge(SelectionPolicy::contractual());
    let merge = ask(&p, "merge_only", Some(strict_free.clone()));
    assert!(!merge.proven);
    assert!(
        merge
            .excluded
            .iter()
            .any(|e| e.contains("merge key") && e.contains("never checks")),
        "{:?}",
        merge.excluded
    );
    let off = ask(&p, "disabled", Some(strict_free.clone()));
    assert!(
        off.excluded.iter().any(|e| e.contains("is disabled")),
        "{:?}",
        off.excluded
    );
    let computed = ask(&p, "computed_disabled", Some(strict_free));
    assert!(
        computed.excluded.iter().any(|e| e.contains("is computed")),
        "{:?}",
        computed.excluded
    );
}

#[test]
fn the_strict_and_snapshot_policies_are_not_bypassed_by_a_models_assertion() {
    let p = project();
    for policy in [SelectionPolicy::strict(), SelectionPolicy::snapshot()] {
        let v = ask(&p, "asserted_table", Some(bridge(policy)));
        assert!(!v.proven, "{policy:?}");
        assert!(
            v.excluded
                .iter()
                .any(|e| e.contains("only enforced or verified facts")),
            "{:?}",
            v.excluded
        );
        let (schema, _) = prover_schema_with_contracts(&p, &bridge(policy));
        assert!(
            schema
                .table("p.d.asserted_table")
                .unwrap()
                .unique_keys
                .is_empty(),
            "{policy:?}"
        );
    }
}

#[test]
fn the_contractual_policy_admits_a_real_assertion_and_the_exploratory_one_authorizes_nothing() {
    let p = project();
    let contractual = ask(
        &p,
        "asserted_table",
        Some(bridge(SelectionPolicy::contractual())),
    );
    assert!(contractual.proven);
    assert!(
        assumes_exact_id(&contractual.assumptions, "asserted_table"),
        "{:?}",
        contractual.assumptions
    );
    // other models' merge keys are reported, but nothing is said against the asserted model
    assert!(
        !contractual
            .excluded
            .iter()
            .any(|e| e.contains("asserted_table")),
        "{:?}",
        contractual.excluded
    );
    // the exploratory policy writes nothing into a schema (kumosql-contracts), so a Dataform
    // assertion must not be what turns a suggestion into a proof
    let exploratory = ask(
        &p,
        "asserted_table",
        Some(bridge(SelectionPolicy::exploratory())),
    );
    assert!(!exploratory.proven);
    assert!(
        exploratory
            .excluded
            .iter()
            .any(|e| e.contains("asserted_table") && e.contains("never authorizes a proof")),
        "{:?}",
        exploratory.excluded
    );
    let (schema, _) = prover_schema_with_contracts(&p, &bridge(SelectionPolicy::exploratory()));
    let table = schema.table("p.d.asserted_table").unwrap();
    assert!(table.unique_keys.is_empty() && table.not_null.is_empty());
}

#[test]
fn a_caller_supplied_schema_is_used_as_given() {
    // the pipeline's own facts are not added to a schema the caller chose
    let p = project();
    let options = ProveModelsOptions {
        schema: Some(prover_schema(&p)),
        ..ProveModelsOptions::default()
    };
    let r = prove_models(
        &p,
        "distinct_asserted_table",
        "plain_asserted_table",
        &options,
    )
    .unwrap();
    assert!(r.proven());
    assert!(
        assumes_exact_id(&r.assumptions, "asserted_table"),
        "{:?}",
        r.assumptions
    );
    let bare = ProveModelsOptions {
        schema: Some(kumosql_prover::ProverSchema::new()),
        ..ProveModelsOptions::default()
    };
    let r = prove_models(&p, "distinct_asserted_table", "plain_asserted_table", &bare).unwrap();
    assert!(!r.proven());
}

fn compiled(table_type: &str, merge_key: Option<&str>, generated: bool) -> Pipeline {
    let mut orders = json!({
        "target": {"database": "p", "schema": "d", "name": "orders"},
        "type": table_type,
        "query": "SELECT 1 AS id, 2 AS v",
    });
    if let Some(key) = merge_key {
        orders["uniqueKey"] = json!([key]);
    }
    let assertions = if generated {
        json!([{
            "target": {"database": "p", "schema": "d", "name": "d_orders_assertions_uniqueKey_0"},
            "parentAction": {"database": "p", "schema": "d", "name": "orders"},
            "query": "SELECT * FROM (SELECT id, COUNT(1) AS index_row_count FROM `p.d.orders` GROUP BY id) AS data WHERE index_row_count > 1",
        }])
    } else {
        json!([])
    };
    let graph = json!({
        "projectConfig": {"defaultDatabase": "p", "defaultSchema": "d"},
        "tables": [
            orders,
            {
                "target": {"database": "p", "schema": "d", "name": "distinct_orders"},
                "type": "view",
                "query": "SELECT DISTINCT id FROM `p.d.orders`",
            },
            {
                "target": {"database": "p", "schema": "d", "name": "plain_orders"},
                "type": "view",
                "query": "SELECT id FROM `p.d.orders`",
            },
        ],
        "assertions": assertions,
    });
    load_compiled_graph_value(&graph, None).unwrap()
}

#[test]
fn generated_keys_require_a_live_action_and_parent_even_without_sqlx_text() {
    use kumosql_pipeline::DisabledState;
    for state in [DisabledState::Disabled, DisabledState::Unknown] {
        for parent in [true, false] {
            let mut p = compiled("table", None, true);
            if parent {
                p.models
                    .get_mut("p.d.orders")
                    .unwrap()
                    .assertion_scope
                    .model_disabled = state;
            } else {
                p.models
                    .get_mut("p.d.d_orders_assertions_uniqueKey_0")
                    .unwrap()
                    .standalone_assertion
                    .as_mut()
                    .unwrap()
                    .disabled = state;
            }
            p.invalidate();
            assert!(!ask(&p, "orders", None).proven);
            assert!(!equivalent(&compare(&p, "orders", None)));
        }
    }
}

#[test]
fn a_compiled_graph_keeps_the_generated_assertion_and_drops_a_merge_key() {
    // a generated assertion on a table is a real one (the compiled table keeps no assertions block)
    let generated = compiled("table", None, true);
    assert!(ask(&generated, "orders", None).proven);
    // a merge key on an incremental table: nothing checks it
    let merge = compiled("incremental", Some("id"), false);
    assert!(!ask(&merge, "orders", None).proven);
    // on an incremental table a generated assertion cannot be told from the merge key, so neither is
    // used and the reason says so
    let both = compiled("incremental", Some("id"), true);
    let v = ask(
        &both,
        "orders",
        Some(bridge(SelectionPolicy::contractual())),
    );
    assert!(!v.proven);
    assert!(
        v.excluded.iter().any(|e| e.contains("does not say which")),
        "{:?}",
        v.excluded
    );
}

// ---------------------------------------------------------------- compare_queries

fn project_of(p: &Pipeline, contracts: Option<Arc<ProverBridge>>) -> Project {
    let inputs = Inputs {
        contracts,
        ..Inputs::default()
    };
    Project::new(p.clone(), Arc::new(Settings::default())).with_inputs(Arc::new(inputs))
}

fn compare(p: &Pipeline, name: &str, contracts: Option<Arc<ProverBridge>>) -> Value {
    let project = project_of(p, contracts);
    common::ask(
        &project,
        "compare_queries",
        json!({
            "left": format!("SELECT DISTINCT id FROM p.d.{name}"),
            "right": format!("SELECT id FROM p.d.{name}"),
        }),
    )
}

fn equivalent(body: &Value) -> bool {
    body["verdict"] == "equivalent"
}

fn listed(body: &Value, field: &str) -> String {
    body[field].to_string()
}

fn policies() -> Vec<(&'static str, Option<Arc<ProverBridge>>)> {
    vec![
        ("no bridge", None),
        ("contractual", Some(bridge(SelectionPolicy::contractual()))),
        ("exploratory", Some(bridge(SelectionPolicy::exploratory()))),
        ("strict", Some(bridge(SelectionPolicy::strict()))),
        ("snapshot", Some(bridge(SelectionPolicy::snapshot()))),
    ]
}

#[test]
fn both_entry_points_agree_on_every_model_and_policy_and_use_the_same_premises() {
    let p = project();
    for (policy, contracts) in policies() {
        for (name, _) in KEYED {
            let verdict = ask(&p, name, contracts.clone());
            let pipeline_says = verdict.proven;
            let body = compare(&p, name, contracts.clone());
            assert_eq!(
                pipeline_says,
                equivalent(&body),
                "{name} under {policy}: {body}"
            );
            // both disclose what the key's comparison rests on
            if pipeline_says {
                assert!(
                    assumes_exact_id(&verdict.assumptions, name),
                    "{name} under {policy}: {:?}",
                    verdict.assumptions
                );
                assert!(
                    discloses_exact_id(&body, name),
                    "{name} under {policy}: {body}"
                );
            }
            let expected = matches!(*name, "asserted_table" | "asserted_incremental")
                && matches!(policy, "no bridge" | "contractual");
            assert_eq!(pipeline_says, expected, "{name} under {policy}");
        }
        // the premises written into the schema are the same
        let mcp = kumosql_mcp::tools::compare::prover_schema(&project_of(&p, contracts.clone()));
        let refactor = match &contracts {
            Some(b) => prover_schema_with_contracts(&p, b).0,
            None => prover_schema(&p),
        };
        for (name, _) in KEYED {
            let key = format!("p.d.{name}");
            let a = mcp.table(&key).unwrap();
            let b = refactor.table(&key).unwrap();
            assert_eq!(a.unique_keys, b.unique_keys, "{name} under {policy}");
            assert_eq!(a.not_null, b.not_null, "{name} under {policy}");
        }
    }
}

#[test]
fn compare_queries_does_not_label_a_merge_key_as_a_checked_assertion() {
    let p = project();
    let body = compare(&p, "merge_only", None);
    assert!(!equivalent(&body), "{body}");
    let text = body.to_string();
    assert!(
        !text.contains("uniqueKey assertion of model merge_only"),
        "{text}"
    );
    let not_used = listed(&body, "model_facts_not_used");
    assert!(
        not_used.contains("merge key") && not_used.contains("merge_only"),
        "{not_used}"
    );
    // nothing else (the grain of the model, a derived grain) carries the merge key in
    assert!(
        !text.contains("declared uniqueKey on model merge_only"),
        "{text}"
    );
}

#[test]
fn compare_queries_names_a_real_assertion_as_checked_with_a_query() {
    let p = project();
    for name in ["asserted_table", "asserted_incremental"] {
        let body = compare(&p, name, None);
        assert!(equivalent(&body), "{name}: {body}");
        assert!(discloses_exact_id(&body, name), "{name}: {body}");
        let rests = listed(&body, "rests_on");
        assert!(
            rests.contains(&format!("uniqueKey assertion of model {name}"))
                && rests.contains("checked with a query"),
            "{rests}"
        );
    }
}

#[test]
fn compare_queries_gives_a_disabled_or_maybe_disabled_model_no_assertion() {
    let p = project();
    for (name, why) in [
        ("disabled", "is disabled"),
        ("computed_disabled", "is computed"),
    ] {
        let body = compare(&p, name, None);
        assert!(!equivalent(&body), "{name}: {body}");
        let not_used = listed(&body, "model_facts_not_used");
        assert!(not_used.contains(why), "{name}: {not_used}");
    }
}

#[test]
fn compare_queries_follows_the_policy_for_a_models_assertion() {
    let p = project();
    for (policy, said) in [
        (SelectionPolicy::strict(), "only enforced or verified facts"),
        (
            SelectionPolicy::snapshot(),
            "only enforced or verified facts",
        ),
        (SelectionPolicy::exploratory(), "never authorizes a proof"),
    ] {
        let body = compare(&p, "asserted_table", Some(bridge(policy)));
        assert!(!equivalent(&body), "{policy:?}: {body}");
        assert!(
            listed(&body, "model_facts_not_used").contains(said),
            "{body}"
        );
    }
    let body = compare(
        &p,
        "asserted_table",
        Some(bridge(SelectionPolicy::contractual())),
    );
    assert!(equivalent(&body), "{body}");
}

#[test]
fn a_merge_key_does_not_reach_a_proof_through_a_model_that_reads_the_keyed_model() {
    // the analysis derives a grain through a query from the keyed model's declared grain; the
    // merge key must not travel that way either
    let mut p = project();
    let mut model = p.models["p.d.merge_only"].clone();
    model.sql = "SELECT id, v FROM p.d.merge_only".to_string();
    model.kind = kumosql_pipeline::ModelKind::View;
    model.unique_keys = Vec::new();
    model.assertion_unique_keys = Vec::new();
    model.raw_text = String::new();
    p.models.insert("p.d.reads_merge_only".into(), {
        let mut m = model;
        m.target = kumosql_pipeline::Target::new("p", "d", "reads_merge_only");
        m
    });
    p.invalidate();
    let project = project_of(&p, None);
    let body = common::ask(
        &project,
        "compare_queries",
        json!({
            "left": "SELECT DISTINCT id FROM p.d.reads_merge_only",
            "right": "SELECT id FROM p.d.reads_merge_only",
        }),
    );
    assert!(!equivalent(&body), "{body}");
}

// ------------------------------------------------- the contracts' own assumptions

const LEFT: &str =
    "SELECT o.id, c.name FROM p.d.orders o LEFT JOIN p.d.customers c ON o.customer_id = c.id";
const INNER: &str =
    "SELECT o.id, c.name FROM p.d.orders o JOIN p.d.customers c ON o.customer_id = c.id";

fn orders_pipeline() -> Pipeline {
    let mut s = SourceSchema::new();
    for (table, columns) in [
        ("p.d.orders", ["id", "customer_id"].as_slice()),
        ("p.d.customers", ["id", "name"].as_slice()),
    ] {
        let mut m = indexmap::IndexMap::new();
        for c in columns {
            m.insert((*c).to_string(), "INT64".to_string());
        }
        s.insert(table.to_string(), m);
    }
    Pipeline::from_queries([("p.d.a", LEFT), ("p.d.b", INNER)], Some(s))
}

fn inclusion() -> Fact {
    Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .build()
        .unwrap()
}

fn not_null() -> Fact {
    Fact::not_null("orders", "customer_id").build().unwrap()
}

fn declared(facts: impl IntoIterator<Item = Fact>, policy: SelectionPolicy) -> Arc<ProverBridge> {
    let mut set = ContractSet::named("contracts.json");
    for f in facts {
        set.add(Contract::declared(f)).unwrap();
    }
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    Arc::new(ProverBridge::build(
        set.graph(),
        set.evidence(),
        policy,
        &ctx,
    ))
}

fn through_both(b: &Arc<ProverBridge>) -> (Vec<String>, Value) {
    let p = orders_pipeline();
    let options = ProveModelsOptions {
        contracts: Some(b.clone()),
        ..ProveModelsOptions::default()
    };
    let r = prove_models(&p, "p.d.a", "p.d.b", &options).unwrap();
    assert!(r.proven(), "{r:?}");
    let project = project_of(&p, Some(b.clone()));
    let body = common::ask(
        &project,
        "compare_queries",
        json!({"left": LEFT, "right": INNER}),
    );
    assert_eq!(body["verdict"], "equivalent", "{body}");
    (r.assumptions, body)
}

#[test]
fn compare_queries_gives_the_bridges_exact_assumptions_for_two_premises() {
    let b = declared([inclusion(), not_null()], SelectionPolicy::contractual());
    let (applied, ..) = {
        let (_, report) = prover_schema_with_contracts(&orders_pipeline(), &b);
        (report,)
    };
    let exact = b.notes(&applied).assumptions;
    assert_eq!(exact.len(), 2, "one line per premise: {exact:?}");
    let (pipeline_assumptions, body) = through_both(&b);
    let shown: Vec<String> = body["contract_assumptions"]
        .as_array()
        .unwrap_or_else(|| panic!("{body}"))
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    for line in &exact {
        assert!(shown.contains(line), "{line} not in {shown:?}");
        assert!(pipeline_assumptions.contains(line), "{line}");
    }
    assert_eq!(shown.len(), 2, "{shown:?}");
}

#[test]
fn an_unconditional_enforced_contract_adds_no_assumption() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    for f in [inclusion(), not_null()] {
        let id = g.assume(f).unwrap();
        e.attach(id, Evidence::warehouse_enforced("warehouse"))
            .unwrap();
    }
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    let b = Arc::new(ProverBridge::build(&g, &e, SelectionPolicy::strict(), &ctx));
    let (assumptions, body) = through_both(&b);
    assert!(body.get("contract_assumptions").is_none(), "{body}");
    assert!(
        !assumptions.iter().any(|a| a.contains("contract fact")),
        "{assumptions:?}"
    );
}

#[test]
fn an_unrelated_enforced_premise_cannot_authorize_a_join_rewrite() {
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let premise = g
        .assume(Fact::not_null("orders", "id").build().unwrap())
        .unwrap();
    let fk = g.assume(inclusion()).unwrap();
    for id in [premise.clone(), fk] {
        e.attach(id, Evidence::warehouse_enforced("warehouse"))
            .unwrap();
    }
    let goal = g
        .derive(not_null(), "an_arbitrary_rule", [premise])
        .unwrap();
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    let b = Arc::new(ProverBridge::build(&g, &e, SelectionPolicy::strict(), &ctx));
    assert!(!b.admission().admitted().contains(&goal));
    let p = orders_pipeline();
    let options = ProveModelsOptions {
        contracts: Some(b.clone()),
        ..Default::default()
    };
    let result = prove_models(&p, "p.d.a", "p.d.b", &options).unwrap();
    assert!(!result.proven(), "{result:?}");
    let body = common::ask(
        &project_of(&p, Some(b)),
        "compare_queries",
        json!({"left": LEFT, "right": INNER}),
    );
    assert!(!equivalent(&body), "{body}");
}

#[test]
fn a_derived_contract_fact_is_never_presented_as_established() {
    use kumosql_facts::{col, Predicate};
    // Admission checks conjunction elimination. The consumers must still name the derivation.
    let mut g = FactGraph::new();
    let mut e = EvidenceTable::new();
    let premise = g
        .assume(
            Fact::row_predicate(
                "orders",
                Predicate::is_not_null(col("id")).and(Predicate::is_not_null(col("customer_id"))),
            )
            .build()
            .unwrap(),
        )
        .unwrap();
    let fk = g.assume(inclusion()).unwrap();
    for id in [premise.clone(), fk] {
        e.attach(id, Evidence::warehouse_enforced("warehouse"))
            .unwrap();
    }
    let goal = g.derive(not_null(), "extract", [premise]).unwrap();
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    let b = Arc::new(ProverBridge::build(&g, &e, SelectionPolicy::strict(), &ctx));
    assert!(b.admission().admitted().contains(&goal));
    let (assumptions, body) = through_both(&b);
    assert!(
        assumptions
            .iter()
            .any(|a| a.contains("derived from other facts by a rule this check does not validate")),
        "{assumptions:?}"
    );
    let shown = listed(&body, "contract_assumptions");
    assert!(shown.contains("does not validate"), "{shown}");
    let rests = listed(&body, "rests_on");
    assert!(
        rests.contains("derived by a rule this server does not validate"),
        "{rests}"
    );
}

// ---------------------------------- grains and snapshot columns follow the policy too

/// `p.d.agg` groups the events by `id`, so its query derives `id` as its grain; `p.raw.events`
/// has the grain `id` only when the caller assumes it (`--assume-grain`).
fn grain_pipeline() -> Pipeline {
    Pipeline::from_queries(
        [(
            "p.d.agg",
            "SELECT id, COUNT(*) AS n FROM p.raw.events GROUP BY id",
        )],
        Some(schema()),
    )
}

fn grain_project(contracts: Option<Arc<ProverBridge>>) -> Project {
    let settings = Settings {
        assume_grain: vec![("p.raw.events".into(), vec!["id".into()])],
        ..Settings::default()
    };
    let inputs = Inputs {
        contracts,
        ..Inputs::default()
    };
    Project::new(grain_pipeline(), Arc::new(settings)).with_inputs(Arc::new(inputs))
}

fn distinct_id(project: &Project, table: &str) -> Value {
    common::ask(
        project,
        "compare_queries",
        json!({
            "left": format!("SELECT DISTINCT id FROM {table}"),
            "right": format!("SELECT id FROM {table}"),
            "max_bytes": 20000,
        }),
    )
}

#[test]
fn an_assumed_and_a_derived_grain_prove_without_a_bridge_and_under_the_contractual_policy() {
    for contracts in [None, Some(bridge(SelectionPolicy::contractual()))] {
        let project = grain_project(contracts);
        for table in ["p.raw.events", "p.d.agg"] {
            let body = distinct_id(&project, table);
            assert!(equivalent(&body), "{table}: {body}");
        }
    }
}

#[test]
fn a_legacy_grain_never_authorizes_a_proof_under_the_strict_snapshot_or_exploratory_policy() {
    for (name, policy) in [
        ("strict", SelectionPolicy::strict()),
        ("snapshot", SelectionPolicy::snapshot()),
        ("exploratory", SelectionPolicy::exploratory()),
    ] {
        let project = grain_project(Some(bridge(policy)));
        // `--assume-grain` and a grain the query derives (the key of an aggregation, which a
        // declared key upstream could also feed)
        for table in ["p.raw.events", "p.d.agg"] {
            let body = distinct_id(&project, table);
            assert!(!equivalent(&body), "{name} {table}: {body}");
        }
        // the schema holds no unique key for either table
        let schema = kumosql_mcp::tools::compare::prover_schema(&project);
        for table in ["p.raw.events", "p.d.agg"] {
            let unique = schema.table(table).map(|t| t.unique_keys.clone());
            assert!(
                unique.as_ref().is_none_or(|u| u.is_empty()),
                "{name} {table}: {unique:?}"
            );
        }
        // and the answer says what it left out, with the origin of each
        let body = distinct_id(&project, "p.raw.events");
        let left_out = listed(&body, "model_facts_not_used");
        assert!(
            left_out.contains("--assume-grain") && left_out.contains("was not used"),
            "{name}: {body}"
        );
    }
}

#[test]
fn a_contract_the_caller_enforces_still_proves_what_a_legacy_grain_cannot_under_a_strict_policy() {
    // positive control: the same pair is proven by a key the bridge admitted
    let key = Fact::unique("events").columns(["id"]).build().unwrap();
    let mut set = ContractSet::named("contracts.json");
    set.add(Contract::warehouse_enforced(key).label("events_pk"))
        .unwrap();
    set.authorize(
        kumosql_contracts::Authorization::none()
            .trust_enforcement(kumosql_contracts::Target::label("events_pk")),
    )
    .unwrap();
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    let b = Arc::new(ProverBridge::from_contracts(
        &set,
        SelectionPolicy::strict(),
        &ctx,
    ));
    let project = grain_project(Some(b));
    let body = distinct_id(&project, "p.raw.events");
    assert!(equivalent(&body), "{body}");
    // ... and it is labelled for what it is: the caller's word, not BigQuery's
    let rests = listed(&body, "rests_on");
    assert!(
        rests.contains("enforcement authorized by the caller, not checked here"),
        "{rests}"
    );
    assert!(!rests.contains("enforced by BigQuery"), "{rests}");
    let assumed = listed(&body, "contract_assumptions");
    // the assumption names the claim relied on (the caller's statement that the warehouse
    // enforces the key), attributes it to the caller's authorization, and says KumoSQL did not
    // check it
    assert!(
        assumed.contains("the caller's statement that the warehouse enforces it")
            && assumed.contains("authorized by the caller")
            && assumed.contains("not checked by KumoSQL"),
        "{assumed}"
    );
    assert!(!assumed.to_lowercase().contains("bigquery"), "{assumed}");
}

#[test]
fn an_authorized_check_result_is_not_called_a_check_made_here() {
    let key = Fact::unique("events").columns(["id"]).build().unwrap();
    let observed = Timestamp::from_unix_seconds(1_699_999_000);
    let mut set = ContractSet::named("contracts.json");
    set.add(
        Contract::declared(key.clone()).label("events_pk").observed(
            kumosql_facts::Observation::passed(key.id(), observed)
                .with_population(kumosql_facts::Population::NonEmpty),
        ),
    )
    .unwrap();
    set.authorize(kumosql_contracts::Authorization::none().trust_observations(
        kumosql_contracts::Target::label("events_pk"),
        Timestamp::from_unix_seconds(1_700_000_000),
    ))
    .unwrap();
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    let b = Arc::new(ProverBridge::from_contracts(
        &set,
        SelectionPolicy::strict(),
        &ctx,
    ));
    let body = distinct_id(&grain_project(Some(b)), "p.raw.events");
    assert!(equivalent(&body), "{body}");
    let rests = listed(&body, "rests_on");
    assert!(
        rests.contains("check result authorized by the caller, not run here"),
        "{rests}"
    );
    assert!(
        !rests.contains("checked by the user") && !rests.contains("enforced by BigQuery"),
        "{rests}"
    );
}

// ------------------------------------------- the default answer size loses no premise silently

/// A proof resting on `premises` declared columns, each with an assumption line of its own.
fn many_premises(premises: usize) -> (Project, String) {
    let mut s = SourceSchema::new();
    let mut m = indexmap::IndexMap::new();
    for i in 0..premises {
        m.insert(
            format!("column_with_a_long_descriptive_name_{i}"),
            "INT64".to_string(),
        );
    }
    m.insert("id".to_string(), "INT64".to_string());
    s.insert("p.d.wide".to_string(), m);
    let pipeline = Pipeline::from_queries([("p.d.unused", "SELECT id FROM p.d.wide")], Some(s));
    let mut set = ContractSet::named("contracts.json");
    for i in 0..premises {
        let f = Fact::not_null("wide", format!("column_with_a_long_descriptive_name_{i}"))
            .build()
            .unwrap();
        set.add(Contract::declared(f)).unwrap();
    }
    let ctx = AdmissionContext::new().at(Timestamp::from_unix_seconds(1_700_000_000));
    let b = Arc::new(ProverBridge::from_contracts(
        &set,
        SelectionPolicy::contractual(),
        &ctx,
    ));
    // `a IS NOT NULL` filters nothing only if every column is NOT NULL
    let conditions: Vec<String> = (0..premises)
        .map(|i| format!("column_with_a_long_descriptive_name_{i} IS NOT NULL"))
        .collect();
    let right = format!("SELECT id FROM p.d.wide WHERE {}", conditions.join(" AND "));
    (project_of(&pipeline, Some(b)), right)
}

fn lines_of(body: &Value, field: &str) -> Vec<String> {
    body[field]
        .as_array()
        .map(|a| a.iter().map(|v| v.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

#[test]
fn the_default_answer_size_never_drops_a_premise_without_saying_so() {
    let mut cut = 0;
    for premises in [1, 3, 8, 24] {
        let (project, right) = many_premises(premises);
        let ask = |max_bytes: Option<i64>| {
            let mut args = json!({"left": "SELECT id FROM p.d.wide", "right": right});
            if let Some(n) = max_bytes {
                args["max_bytes"] = json!(n);
            }
            common::ask(&project, "compare_queries", args)
        };
        // the whole answer, for reference
        let full = ask(Some(20000));
        assert!(equivalent(&full), "{premises}: {full}");
        let all = lines_of(&full, "contract_assumptions");
        assert_eq!(all.len(), premises, "{full}");
        assert!(full.get("incomplete").is_none(), "{full}");

        // the default size (about 2 KB): every premise, or an explicit incomplete status
        let body = ask(None);
        assert!(
            common::size(&body) <= 2300,
            "{premises}: {} bytes",
            common::size(&body)
        );
        let shown = lines_of(&body, "contract_assumptions");
        if shown == all {
            assert!(body.get("incomplete").is_none(), "{body}");
        } else {
            let incomplete = body["incomplete"].as_str().unwrap_or_else(|| {
                panic!(
                    "{premises} premises, {} shown, nothing said: {body}",
                    shown.len()
                )
            });
            assert!(incomplete.contains("contract_assumptions"), "{incomplete}");
            // the lines that are shown are whole, and the way to the rest is named
            assert!(shown.iter().all(|l| all.contains(l)), "{shown:?}");
            assert!(
                body["more"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("max_bytes="),
                "{body}"
            );
            // asking for what `more` names gives every premise
            let n: i64 = body["more"]
                .as_str()
                .unwrap()
                .split("max_bytes=")
                .nth(1)
                .unwrap()
                .split(|c: char| !c.is_ascii_digit())
                .next()
                .unwrap()
                .parse()
                .unwrap();
            let again = ask(Some(n));
            assert_eq!(lines_of(&again, "contract_assumptions"), all, "{again}");
            assert!(again.get("incomplete").is_none(), "{again}");
            cut += 1;
        }
    }
    // the test is not vacuous: at the default size some of these answers really were cut
    assert!(cut > 0, "no answer needed more than the default size");
}

#[test]
fn the_smallest_answer_size_still_says_the_premises_are_not_all_there() {
    let (project, right) = many_premises(24);
    let body = common::ask(
        &project,
        "compare_queries",
        json!({"left": "SELECT id FROM p.d.wide", "right": right, "max_bytes": 1000}),
    );
    assert!(
        body["incomplete"]
            .as_str()
            .is_some_and(|s| s.contains("contract_assumptions")),
        "{body}"
    );
}
