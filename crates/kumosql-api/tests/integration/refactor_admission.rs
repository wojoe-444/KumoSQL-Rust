//! What a refactor and a contract proof may rest on: by default the enabled, retained
//! assertions of a project are assumed to pass, as conditional premises that are listed and never
//! reported as verified; the strict policy assumes nothing; a disabled assertion, a declaration
//! alone and a fact a contract records a failed check of are never assumed.
//!
//! Synthetic `shop` fixtures in a throwaway folder. Offline.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use kumosql_api::{run, AdmitPolicy, ParityCoreRequest, RefactorAdmission, Request};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "kumosql-refactor-admission-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn document(request: &Request) -> Value {
    let out = run(request, false);
    assert_eq!(out.exit_code, 0, "{}", out.stdout);
    serde_json::from_str(&out.stdout).unwrap()
}

fn error_kind(request: &Request) -> String {
    let out = run(request, false);
    assert_ne!(out.exit_code, 0, "{}", out.stdout);
    let doc: Value = serde_json::from_str(&out.stdout).unwrap();
    doc["error"]["kind"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// A contract manifest with one unique key on `shop.customers(id)`.
fn key_contract(s: &Scratch, name: &str, origin: &str, extra: &str) -> PathBuf {
    s.write(
        name,
        &format!(
            r#"{{"schema":"kumosql/contracts/v1","contracts":[
              {{"id":"customers_key","origin":"{origin}"{extra},
                "fact":{{"kind":"unique","relation":"shop.customers","columns":["id"]}}}}]}}"#
        ),
    )
}

const FAILED: &str = r#","observations":[{"result":"failed","observed_at":1}]"#;
const DISABLED: &str = r#","disabled":true"#;

// ------------------------------------------------------------------------------------- prove

const LEFT: &str =
    "SELECT o.id FROM shop.orders AS o LEFT JOIN shop.customers AS c ON o.customer_id = c.id";
const RIGHT: &str = "SELECT o.id FROM shop.orders AS o";

/// Typed columns of both tables: the outer join is removable only with the customers key.
fn typed(s: &Scratch) -> PathBuf {
    s.write(
        "schema.json",
        r#"{"shop.customers": {"fields": [{"name": "id", "type": "INT64"}, {"name": "name", "type": "STRING"}]},
            "shop.orders": {"fields": [{"name": "id", "type": "INT64"}, {"name": "customer_id", "type": "INT64"}]}}"#,
    )
}

fn prove(s: &Scratch, contracts: PathBuf, assume: bool, data: Option<&str>) -> Value {
    document(&Request::ProveWithContracts {
        left: LEFT.into(),
        right: RIGHT.into(),
        same_tie_breaking: false,
        contracts: Some(contracts),
        schema: Some(typed(s)),
        admission: kumosql_api::admission_policy(None, data).unwrap(),
        record: None,
        as_of: None,
        assume_assertions: assume,
        search: Default::default(),
        terms: Default::default(),
    })
}

fn rules(doc: &Value) -> Vec<String> {
    doc["admission_rules"]
        .as_array()
        .map(|a| a.iter().map(|r| r.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

#[test]
fn prove_assumes_an_enabled_assertion_contract_only_when_asked() {
    let s = Scratch::new();
    let asserted = key_contract(&s, "asserted.json", "asserted", "");

    let strict = prove(&s, asserted.clone(), false, None);
    assert_eq!(strict["status"], "proven", "{strict:#}");
    assert_eq!(strict["admission"]["permitted"], false, "{strict:#}");

    let assumed = prove(&s, asserted, true, None);
    assert_eq!(assumed["status"], "proven", "{assumed:#}");
    assert_eq!(assumed["admission"]["permitted"], true, "{assumed:#}");
    // still conditional: the assertion is assumed to pass, never verified
    assert_eq!(assumed["proof_outcome"], "conditional", "{assumed:#}");
    assert!(
        rules(&assumed).contains(&"data.assume_assertion".to_string()),
        "{assumed:#}"
    );
    assert!(
        assumed["assumptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a.as_str().unwrap().contains("is unique in shop.customers")),
        "{assumed:#}"
    );
}

#[test]
fn prove_never_assumes_a_declaration_a_disabled_or_a_failed_assertion() {
    let s = Scratch::new();
    for (name, origin, extra) in [
        ("declared.json", "declared", ""),
        ("disabled.json", "asserted", DISABLED),
        ("failed.json", "asserted", FAILED),
    ] {
        let doc = prove(&s, key_contract(&s, name, origin, extra), true, None);
        assert_eq!(doc["admission"]["permitted"], false, "{name}: {doc:#}");
        assert!(
            !rules(&doc).contains(&"data.assume_assertion".to_string()),
            "{name}: {doc:#}"
        );
    }
}

#[test]
fn prove_still_requires_check_sql_when_asked() {
    let s = Scratch::new();
    let doc = prove(
        &s,
        key_contract(&s, "asserted.json", "asserted", ""),
        true,
        Some("require_check_sql"),
    );
    assert_eq!(doc["admission"]["permitted"], false, "{doc:#}");
    assert!(
        rules(&doc).contains(&"data.require_check_sql".to_string()),
        "{doc:#}"
    );
    let checks = doc["assumption_sql"].as_array().unwrap();
    assert!(
        checks.iter().any(|c| c["code"] == "contract_declaration"),
        "{doc:#}"
    );
}

// --------------------------------------------------------------------------- contracts-admit

fn admit(contracts: PathBuf, policy: AdmitPolicy, data: Option<&str>) -> Value {
    document(&Request::ParityCore(ParityCoreRequest::ContractsAdmit {
        contracts,
        policy,
        now: None,
        max_age_seconds: None,
        evidence: Default::default(),
        data: data.map(str::to_string),
        nonempty: Vec::new(),
        fail_on_conflicts: false,
        schema: None,
    }))
}

#[test]
fn contracts_admit_converts_an_enabled_assertion_only_under_active_assertions() {
    let s = Scratch::new();
    let asserted = key_contract(&s, "asserted.json", "asserted", "");

    let strict = admit(asserted.clone(), AdmitPolicy::Strict, None);
    assert_eq!(
        strict["converted"].as_array().unwrap().len(),
        0,
        "{strict:#}"
    );
    let excluded = &strict["excluded"][0];
    assert!(
        excluded["reason_codes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "not_verified"),
        "{strict:#}"
    );

    let active = admit(asserted.clone(), AdmitPolicy::ActiveAssertions, None);
    assert_eq!(active["policy"], "active_assertions");
    let converted = &active["converted"][0];
    assert_eq!(converted["support"], "contract", "{active:#}");
    assert_eq!(converted["authorized"], false, "{active:#}");
    assert!(converted.get("check_sql").is_none(), "{active:#}");

    let checked = admit(
        asserted,
        AdmitPolicy::ActiveAssertions,
        Some("require_check_sql"),
    );
    let sql = checked["converted"][0]["check_sql"]["sql"]
        .as_str()
        .unwrap();
    kumosql_sql::validate_readonly_query(sql).unwrap();
    assert!(sql.contains("shop"), "{sql}");
}

#[test]
fn contracts_admit_under_active_assertions_excludes_declarations_disabled_and_failed() {
    let s = Scratch::new();
    for (name, origin, extra) in [
        ("declared.json", "declared", ""),
        ("disabled.json", "asserted", DISABLED),
        ("failed.json", "asserted", FAILED),
    ] {
        let doc = admit(
            key_contract(&s, name, origin, extra),
            AdmitPolicy::ActiveAssertions,
            None,
        );
        assert_eq!(
            doc["converted"].as_array().unwrap().len(),
            0,
            "{name}: {doc:#}"
        );
    }
    let bad = Request::ParityCore(ParityCoreRequest::ContractsAdmit {
        contracts: key_contract(&s, "any.json", "asserted", ""),
        policy: AdmitPolicy::ActiveAssertions,
        now: None,
        max_age_seconds: None,
        evidence: Default::default(),
        data: Some("authorize".into()),
        nonempty: Vec::new(),
        fail_on_conflicts: false,
        schema: None,
    });
    assert_eq!(error_kind(&bad), "bad_arguments");
}

// ------------------------------------------------------------------------------- model-reuse

fn reuse(admission: RefactorAdmission, unique: bool) -> Value {
    let mut unique_keys = BTreeMap::new();
    if unique {
        unique_keys.insert("shop.orders".to_string(), vec![vec!["id".to_string()]]);
    }
    document(&Request::ModelReuse {
        query: "SELECT o.id FROM shop.orders AS o WHERE o.amount > 0".into(),
        model: "SELECT o.id, o.amount FROM shop.orders AS o".into(),
        model_name: "mv0".into(),
        identity: false,
        unique_keys,
        not_null: BTreeMap::new(),
        admission,
        schema: None,
    })
}

#[test]
fn model_reuse_assumes_only_enabled_assertion_contracts() {
    let s = Scratch::new();
    let contracts = s.write(
        "orders.json",
        r#"{"schema":"kumosql/contracts/v1","contracts":[
          {"id":"orders_key","origin":"asserted",
           "fact":{"kind":"unique","relation":"shop.orders","columns":["id"]}}]}"#,
    );
    let assumed = reuse(
        RefactorAdmission {
            contracts: Some(contracts.clone()),
            ..RefactorAdmission::default()
        },
        false,
    );
    let admission = &assumed["fact_admission"];
    assert_eq!(admission["assume_assertions"], true, "{assumed:#}");
    assert_eq!(admission["authorized_facts"], true, "{assumed:#}");
    assert_eq!(
        admission["assumed"],
        serde_json::json!(["shop.orders: key (id)"]),
        "{assumed:#}"
    );

    // strict: nothing is assumed, and the contract adds nothing
    let strict = reuse(
        RefactorAdmission {
            contracts: Some(contracts),
            ..RefactorAdmission::strict()
        },
        false,
    );
    assert_eq!(
        strict["fact_admission"]["authorized_facts"], false,
        "{strict:#}"
    );
    assert_eq!(strict["fact_admission"]["assumed"], serde_json::json!([]));

    // a key given only as a flag is a declaration: never assumed
    let declared = reuse(RefactorAdmission::default(), true);
    assert_eq!(
        declared["fact_admission"]["authorized_facts"], false,
        "{declared:#}"
    );
}

#[test]
fn model_reuse_drops_a_key_a_contract_records_a_failed_check_of() {
    let s = Scratch::new();
    let contracts = s.write(
        "failed.json",
        r#"{"schema":"kumosql/contracts/v1","contracts":[
          {"id":"orders_key","origin":"asserted",
           "observations":[{"result":"failed","observed_at":1}],
           "fact":{"kind":"unique","relation":"shop.orders","columns":["id"]}}]}"#,
    );
    for admission in [RefactorAdmission::default(), RefactorAdmission::strict()] {
        let doc = reuse(
            RefactorAdmission {
                contracts: Some(contracts.clone()),
                ..admission
            },
            true,
        );
        let withheld = doc["fact_admission"]["withheld"].as_array().unwrap();
        assert!(
            withheld.iter().any(
                |w| w["reason"] == "failed_observation" && w["fact"] == "shop.orders: key (id)"
            ),
            "{doc:#}"
        );
    }
}

// ----------------------------------------------------------------------------- consolidate

/// `report` reads `customers_view`, which reads `shop.customers`. Both sources declare the key
/// `id`; the assertion `customers_unique` checks `shop.customers(id)`, so only that key is backed
/// by an enabled assertion.
fn shop(s: &Scratch, disabled: bool) -> PathBuf {
    s.write(
        "definitions/sources.sqlx",
        "config { type: \"declaration\", schema: \"shop\", name: \"customers\", uniqueKey: [\"id\"] }\n",
    );
    s.write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", schema: \"shop\", name: \"orders\", uniqueKey: [\"id\"] }\n",
    );
    s.write(
        "definitions/customers_unique.sqlx",
        &format!(
            "config {{ type: \"assertion\"{} }}\nSELECT id FROM ${{ref(\"customers\")}} GROUP BY id HAVING COUNT(*) > 1\n",
            if disabled { ", disabled: true" } else { "" }
        ),
    );
    s.write(
        "definitions/customers_view.sqlx",
        "config { type: \"view\" }\nSELECT id, name FROM ${ref(\"customers\")}\n",
    );
    s.write(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT o.id, v.name FROM ${ref(\"orders\")} AS o LEFT JOIN ${ref(\"customers_view\")} AS v ON o.customer_id = v.id\n",
    );
    s.0.clone()
}

fn consolidate(project: PathBuf, admission: RefactorAdmission) -> Value {
    document(&Request::Consolidate {
        same_tie_breaking: false,
        project_dir: project.clone(),
        compiled: None,
        tables: vec!["customers_view".into()],
        target: "report".into(),
        stable_selection: false,
        include_generated: false,
        timeout_seconds: None,
        admission,
        migrate_assertions: false,
        usage: Vec::new(),
        allow_delete: Vec::new(),
        schema: None,
    })
}

#[test]
fn consolidate_reports_what_it_assumes_and_strict_assumes_nothing() {
    let s = Scratch::new();
    let project = shop(&s, false);
    let assumed = consolidate(project.clone(), RefactorAdmission::default());
    assert_eq!(assumed["status"], "equivalent", "{assumed:#}");
    let admission = &assumed["fact_admission"];
    assert_eq!(admission["assume_assertions"], true, "{assumed:#}");
    let listed: Vec<&str> = admission["assumed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(
        listed
            .iter()
            .any(|a| a.contains("customers") && a.contains("key (id)")),
        "{assumed:#}"
    );
    // the orders key is only declared: withheld, never assumed
    assert!(
        admission["withheld"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["reason"] == "declaration_only"
                && w["fact"].as_str().unwrap().contains("orders")),
        "{assumed:#}"
    );
    assert!(
        ["unconditional", "conditional", "scoped"]
            .contains(&assumed["proof_outcome"].as_str().unwrap()),
        "{assumed:#}"
    );

    let strict = consolidate(project, RefactorAdmission::strict());
    assert_eq!(strict["status"], "equivalent", "{strict:#}");
    assert_eq!(strict["fact_admission"]["assume_assertions"], false);
    assert_eq!(strict["fact_admission"]["authorized_facts"], false);
    assert_eq!(strict["fact_admission"]["assumed"], serde_json::json!([]));
}

#[test]
fn consolidate_never_assumes_a_disabled_or_failed_assertion() {
    let s = Scratch::new();
    let disabled = consolidate(shop(&s, true), RefactorAdmission::default());
    assert_eq!(
        disabled["fact_admission"]["authorized_facts"], false,
        "{disabled:#}"
    );
    assert_eq!(disabled["fact_admission"]["assumed"], serde_json::json!([]));

    let s = Scratch::new();
    let project = shop(&s, false);
    let failed = consolidate(
        project,
        RefactorAdmission {
            contracts: Some(key_contract(&s, "failed.json", "asserted", FAILED)),
            ..RefactorAdmission::default()
        },
    );
    let admission = &failed["fact_admission"];
    assert!(
        admission["withheld"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["reason"] == "failed_observation"
                && w["fact"].as_str().unwrap().contains("customers")),
        "{failed:#}"
    );
    assert!(
        !admission["assumed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a.as_str().unwrap().contains("customers")),
        "{failed:#}"
    );
}

#[test]
fn contradictory_refactor_flags_are_bad_arguments() {
    let s = Scratch::new();
    let project = shop(&s, false);
    let request = Request::Consolidate {
        same_tie_breaking: false,
        project_dir: project.clone(),
        compiled: None,
        tables: vec!["customers_view".into()],
        target: "report".into(),
        stable_selection: false,
        include_generated: false,
        timeout_seconds: None,
        admission: RefactorAdmission {
            data: Some("authorize".into()),
            ..RefactorAdmission::strict()
        },
        migrate_assertions: false,
        usage: Vec::new(),
        allow_delete: Vec::new(),
        schema: None,
    };
    assert_eq!(error_kind(&request), "bad_arguments");
}

// ------------------------------------------------- consolidate: execution, assertions, usage

/// `stg_orders` states three inline checks and a standalone assertion reads it; `report` reads
/// it and passes its rows through; `dated` stamps them with `CURRENT_DATE()`.
fn orders_project(s: &Scratch) -> PathBuf {
    s.write(
        "workflow_settings.yaml",
        "defaultProject: p\ndefaultDataset: shop\n",
    );
    s.write(
        "definitions/orders.sqlx",
        "config { type: \"declaration\", database: \"p\", schema: \"raw\", name: \"orders\" }\n",
    );
    s.write(
        "definitions/stg_orders.sqlx",
        "config {\n  type: \"view\",\n  assertions: {\n    uniqueKey: [\"order_id\"],\n    nonNull: [\"order_id\"],\n    rowConditions: [\"amount >= 0\"]\n  }\n}\nSELECT order_id, customer_id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    s.write(
        "definitions/report.sqlx",
        "config { type: \"table\" }\nSELECT order_id, customer_id, amount FROM ${ref(\"stg_orders\")}\n",
    );
    s.write(
        "definitions/paid_positive.sqlx",
        "config { type: \"assertion\" }\nSELECT order_id FROM ${ref(\"stg_orders\")} WHERE amount < 0\n",
    );
    s.write(
        "definitions/stg_dates.sqlx",
        "config { type: \"view\" }\nSELECT order_id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
    );
    s.write(
        "definitions/dated.sqlx",
        "config { type: \"table\" }\nSELECT order_id, amount, CURRENT_DATE() AS as_of FROM ${ref(\"stg_dates\")}\n",
    );
    s.0.clone()
}

fn fold_request(
    project: &std::path::Path,
    table: &str,
    target: &str,
    admit: Option<&str>,
    migrate_assertions: bool,
    usage: Vec<PathBuf>,
    allow_delete: Vec<String>,
) -> Request {
    Request::Consolidate {
        same_tie_breaking: false,
        project_dir: project.to_path_buf(),
        compiled: None,
        tables: vec![table.into()],
        target: target.into(),
        stable_selection: false,
        include_generated: false,
        timeout_seconds: None,
        admission: RefactorAdmission {
            admit: admit.map(str::to_string),
            ..RefactorAdmission::default()
        },
        migrate_assertions,
        usage,
        allow_delete,
        schema: None,
    }
}

#[test]
fn consolidate_admits_execution_premises_with_admit_execution() {
    let s = Scratch::new();
    let project = orders_project(&s);
    let plain = |admit| {
        document(&fold_request(
            &project,
            "stg_dates",
            "dated",
            admit,
            false,
            Vec::new(),
            Vec::new(),
        ))
    };
    let refused = plain(Some("universal"));
    assert_eq!(refused["status"], "unknown", "{refused:#}");
    assert!(
        refused["reason"]
            .as_str()
            .unwrap()
            .contains("requires execution admission"),
        "{refused:#}"
    );
    let admitted = plain(Some("universal,execution"));
    assert_eq!(admitted["status"], "equivalent", "{admitted:#}");
    let premise = kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION;
    assert!(
        admitted["assumptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == premise),
        "{admitted:#}"
    );
    assert!(
        admitted["admission"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "authorized_premise" && r["detail"] == premise),
        "{admitted:#}"
    );
    // `user` still never applies to a refactor
    let user = fold_request(
        &project,
        "stg_dates",
        "dated",
        Some("user"),
        false,
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(error_kind(&user), "bad_arguments");
}

#[test]
fn consolidate_lists_and_migrates_the_assertions_on_a_folded_table() {
    let s = Scratch::new();
    let project = orders_project(&s);
    let run_fold = |migrate| {
        document(&fold_request(
            &project,
            "stg_orders",
            "report",
            Some("universal"),
            migrate,
            Vec::new(),
            Vec::new(),
        ))
    };
    // the standalone assertion does not block the fold
    let plain = run_fold(false);
    assert_eq!(plain["folded"], serde_json::json!(["p.shop.stg_orders"]));
    assert_eq!(
        plain["assertion_readers"][0]["status"], "dropped",
        "{plain:#}"
    );
    assert_eq!(plain["dropped_assertions"].as_array().unwrap().len(), 3);
    assert!(plain.get("migrate_assertions").is_none());
    assert!(plain.get("migrated_assertions").is_none());

    let migrated = run_fold(true);
    assert_eq!(migrated["migrate_assertions"], true);
    assert_eq!(
        migrated["assertion_readers"][0]["status"], "migrated",
        "{migrated:#}"
    );
    let entries = migrated["migrated_assertions"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "{migrated:#}");
    assert!(entries
        .iter()
        .all(|e| e["status"] == "migrated" && e["target"]["kind"] == "config"));
    assert!(migrated.get("dropped_assertions").is_none(), "{migrated:#}");
}

#[test]
fn consolidate_refuses_a_table_a_usage_export_names_unless_allowed() {
    let s = Scratch::new();
    let project = orders_project(&s);
    let usage = s.write(
        "usage.csv",
        "consumer,consumer_type,table,columns,last_seen,frequency\nWeekly board,bi_workbook,shop.stg_orders,amount,2026-11-12,42\n",
    );
    let out = run(
        &fold_request(
            &project,
            "stg_orders",
            "report",
            Some("universal"),
            false,
            vec![usage.clone()],
            Vec::new(),
        ),
        false,
    );
    assert_ne!(out.exit_code, 0, "{}", out.stdout);
    let doc: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(doc["error"]["kind"], "bad_input", "{doc:#}");
    let message = doc["error"]["message"].as_str().unwrap();
    assert!(message.contains("externally_consumed"), "{message}");
    assert!(
        message.contains("p.shop.stg_orders is named by usage export usage.csv"),
        "{message}"
    );
    // the export's full path never appears
    assert!(!message.contains(&s.0.display().to_string()), "{message}");

    let allowed = document(&fold_request(
        &project,
        "stg_orders",
        "report",
        Some("universal"),
        false,
        vec![usage],
        vec!["stg_orders".into()],
    ));
    assert_eq!(
        allowed["externally_consumed"],
        serde_json::json!([{"model": "p.shop.stg_orders", "usage_exports": ["usage.csv"]}])
    );
}
