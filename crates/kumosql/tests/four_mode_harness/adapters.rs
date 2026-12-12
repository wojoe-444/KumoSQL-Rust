//! Focused tests of the fixture adapters: the canonical `contracts` / `project_models` /
//! `mode_verdicts` / `below_mode_witness` spelling of the shared analyst corpus (#93) next to the
//! harness's own `x_contracts` / `x_project_models`.
//!
//! They prove, without any corpus file, that facts decode exactly, reach only the modes that are
//! entitled to them, never leak between cases, and that anything the adapters cannot read with
//! certainty fails the load or is recorded as unsupported. The fixtures below are small
//! originals in the shared shape; none is copied from the corpus.

use kumosql::prover::eval::Table;
use kumosql::prover::{Database, EquivalenceStatus, Value};
use serde_json::{json, Value as Json};

use crate::facts::{check_models, contract_check, ContractCheck, ModelCheck};
use crate::format::{self, Case, Expected, Mode};
use crate::modes::{self, run, Facts, Prover, PublicProver};
use crate::score::{classify, Outcome};
use crate::witness::{self, Check};

const ORDERS_SUM: &str = "SELECT SUM(amount) AS revenue FROM shop.orders";

fn schema() -> Json {
    json!({
        "shop.orders": {"order_id": "INT64", "customer_id": "INT64", "amount": "INT64"},
        "shop.customers": {"customer_id": "INT64", "region": "STRING"},
        "analytics.dim_customer": {"customer_id": "INT64", "region": "STRING"}
    })
}

fn verdicts(sql: &str, schema_mode: &str, project: &str, contracts: &str) -> Json {
    json!({"sql": sql, "schema": schema_mode, "project": project, "contracts": contracts})
}

/// A pair that is equivalent only because `shop.customers.customer_id` is a declared key.
fn key_case() -> Json {
    json!({
        "format_version": 1,
        "id": "adapter-key",
        "family": "fanout",
        "split": "development",
        "expected": "equivalent",
        "weakest_mode": "contracts",
        "mode_verdicts": verdicts("unknown", "unknown", "unknown", "equivalent"),
        "left_sql": "SELECT SUM(o.amount) AS revenue FROM shop.orders AS o LEFT JOIN shop.customers AS c ON o.customer_id = c.customer_id",
        "right_sql": ORDERS_SUM,
        "schema": schema(),
        "contracts": [{"kind": "unique_key", "table": "shop.customers", "columns": ["customer_id"]}],
        "below_mode_witness": {
            "tables": {
                "shop.orders": [{"order_id": 1, "customer_id": 10, "amount": 100}],
                "shop.customers": [
                    {"customer_id": 10, "region": "EU"},
                    {"customer_id": 10, "region": "US"}
                ]
            },
            "left_bag": [[200]],
            "right_bag": [[100]]
        },
        "notes": "A LEFT JOIN on a declared key keeps every order once."
    })
}

/// A pair that is equivalent because an upstream model is grouped by its key.
fn model_case() -> Json {
    json!({
        "format_version": 1,
        "id": "adapter-model",
        "family": "fanout",
        "split": "development",
        "expected": "equivalent",
        "weakest_mode": "project",
        "mode_verdicts": verdicts("unknown", "unknown", "equivalent", "equivalent"),
        "left_sql": "SELECT SUM(o.amount) AS revenue FROM shop.orders AS o LEFT JOIN analytics.dim_customer AS d ON o.customer_id = d.customer_id",
        "right_sql": ORDERS_SUM,
        "schema": schema(),
        "project_models": {
            "analytics.dim_customer": "SELECT customer_id, MIN(region) AS region FROM shop.customers GROUP BY customer_id"
        },
        "below_mode_witness": {
            "tables": {
                "shop.orders": [{"order_id": 1, "customer_id": 10, "amount": 100}],
                "shop.customers": [{"customer_id": 10, "region": "EU"}],
                "analytics.dim_customer": [
                    {"customer_id": 10, "region": "EU"},
                    {"customer_id": 10, "region": "US"}
                ]
            },
            "left_bag": [[200]],
            "right_bag": [[100]]
        },
        "notes": "The model groups customers by key, so the join cannot fan out."
    })
}

/// The same tables and queries as `key_case`, stating no fact at all.
fn bare_case() -> Json {
    let mut v = key_case();
    let o = v.as_object_mut().unwrap();
    o.insert("id".into(), json!("adapter-bare"));
    o.insert("expected".into(), json!("different"));
    o.insert("weakest_mode".into(), json!("sql"));
    o.insert(
        "mode_verdicts".into(),
        json!(verdicts("different", "different", "different", "different")),
    );
    o.remove("contracts");
    o.remove("below_mode_witness");
    v
}

/// A pair needing both an upstream model and a not-NULL fact.
fn model_and_contract_case() -> Json {
    let mut v = model_case();
    let o = v.as_object_mut().unwrap();
    o.insert("id".into(), json!("adapter-model-contract"));
    o.insert(
        "contracts".into(),
        json!([{"kind": "not_null", "table": "shop.orders", "columns": ["order_id"]}]),
    );
    o.remove("below_mode_witness");
    o.insert("weakest_mode".into(), json!("project"));
    v
}

fn load(v: &Json) -> Case {
    format::parse_checked(&v.to_string(), "smoke").unwrap_or_else(|e| panic!("{e}"))
}

fn load_err(v: &Json) -> String {
    format::parse_checked(&v.to_string(), "smoke").expect_err("the case must not load")
}

fn with(mut v: Json, field: &str, value: Json) -> Json {
    v.as_object_mut().unwrap().insert(field.into(), value);
    v
}

fn without(mut v: Json, field: &str) -> Json {
    v.as_object_mut().unwrap().remove(field);
    v
}

fn input(case: &Case, mode: Mode) -> modes::ModeInput {
    modes::input(case, mode).unwrap_or_else(|e| panic!("{} {}: {e}", case.id, mode.name()))
}

fn facts(case: &Case, mode: Mode) -> Facts {
    input(case, mode).facts()
}

fn fact_counts(f: &Facts) -> (usize, usize, usize) {
    (f.not_null, f.unique_keys, f.foreign_keys)
}

#[test]
fn canonical_and_smoke_spellings_decode_to_the_same_facts() {
    let canonical = load(&json!({
        "id": "spelled-canonical", "family": "f", "split": "development",
        "expected": "equivalent", "weakest_mode": "contracts", "notes": "n",
        "left_sql": "SELECT customer_id FROM shop.customers",
        "right_sql": "SELECT DISTINCT customer_id FROM shop.customers",
        "schema": schema(),
        "contracts": [
            {"kind": "unique_key", "table": "`shop.customers`", "columns": ["Customer_ID"]},
            {"kind": "not_null", "table": "shop.orders", "columns": ["order_id", "customer_id"]}
        ]
    }));
    let smoke = load(&json!({
        "id": "spelled-smoke", "family": "f", "split": "development",
        "expected": "equivalent", "weakest_mode": "contracts", "notes": "n",
        "left_sql": "SELECT customer_id FROM shop.customers",
        "right_sql": "SELECT DISTINCT customer_id FROM shop.customers",
        "schema": schema(),
        "x_contracts": {
            "unique_keys": {"shop.customers": [["customer_id"]]},
            "not_null": {"shop.orders": ["order_id", "customer_id"]}
        }
    }));
    assert_eq!(canonical.contracts.unique_keys, smoke.contracts.unique_keys);
    assert_eq!(canonical.contracts.not_null, smoke.contracts.not_null);
    assert_eq!(
        fact_counts(&facts(&canonical, Mode::Contracts)),
        fact_counts(&facts(&smoke, Mode::Contracts))
    );
    assert_eq!(fact_counts(&facts(&canonical, Mode::Contracts)), (2, 1, 0));
}

#[test]
fn contracts_reach_only_the_contracts_mode() {
    let case = load(&key_case());
    assert!(input(&case, Mode::Sql).schema.is_none());
    for mode in [Mode::Schema, Mode::Project] {
        let f = facts(&case, mode);
        assert!(f.has_schema);
        assert_eq!(
            fact_counts(&f),
            (0, 0, 0),
            "{} mode leaks a contract",
            mode.name()
        );
    }
    assert_eq!(fact_counts(&facts(&case, Mode::Contracts)), (0, 1, 0));
    // the facts of one mode are not the other modes' inputs
    for mode in Mode::ALL {
        assert_eq!(
            input(&case, mode).left_sql,
            case.left_sql,
            "no model to inline"
        );
        assert!(input(&case, mode).inlined_models.is_empty());
    }
}

#[test]
fn project_models_reach_only_the_project_and_contracts_modes() {
    let case = load(&model_and_contract_case());
    for mode in [Mode::Sql, Mode::Schema] {
        let i = input(&case, mode);
        assert_eq!(
            i.left_sql,
            case.left_sql,
            "{} mode reads a model",
            mode.name()
        );
        assert!(i.inlined_models.is_empty(), "{} mode", mode.name());
    }
    for mode in [Mode::Project, Mode::Contracts] {
        let i = input(&case, mode);
        assert_eq!(i.inlined_models, vec!["analytics.dim_customer".to_string()]);
        let sql = i.left_sql.to_lowercase();
        // the model really was inlined: its definition now stands where its name stood
        assert!(
            sql.contains("group by"),
            "{} mode: {}",
            mode.name(),
            i.left_sql
        );
        assert!(!sql.contains("analytics.dim_customer"), "{}", i.left_sql);
        // the side that reads no model is left alone, apart from printing
        assert!(i.right_sql.to_lowercase().contains("shop.orders"));
    }
    // a model is not a contract: only the contracts mode holds the stated fact
    assert_eq!(fact_counts(&facts(&case, Mode::Project)), (0, 0, 0));
    assert_eq!(fact_counts(&facts(&case, Mode::Contracts)), (1, 0, 0));
    // a case without contract facts has nothing for the contracts adapter, models or not
    let no_contracts = load(&model_case());
    assert!(modes::input(&no_contracts, Mode::Contracts).is_err());
    assert!(modes::input(&no_contracts, Mode::Project).is_ok());
}

#[test]
fn a_case_never_inherits_facts_from_another() {
    let cases = [
        load(&key_case()),
        load(&model_case()),
        load(&bare_case()),
        load(&model_and_contract_case()),
    ];
    let snapshot = |cases: &[&Case]| -> Vec<(String, &'static str, Facts, Vec<String>, String)> {
        let mut out = Vec::new();
        for case in cases {
            for mode in Mode::ALL {
                if let Ok(i) = modes::input(case, mode) {
                    out.push((
                        case.id.clone(),
                        mode.name(),
                        i.facts(),
                        i.inlined_models.clone(),
                        i.left_sql.clone(),
                    ));
                }
            }
        }
        out.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        out
    };
    let forward: Vec<&Case> = cases.iter().collect();
    let backward: Vec<&Case> = cases.iter().rev().collect();
    assert_eq!(snapshot(&forward), snapshot(&backward));
    // the bare twin of the key case shares every table with it and states nothing
    let bare = load(&bare_case());
    for mode in Mode::ALL {
        if let Ok(i) = modes::input(&bare, mode) {
            assert_eq!(fact_counts(&i.facts()), (0, 0, 0), "{}", mode.name());
        }
    }
    assert!(modes::input(&bare, Mode::Contracts).is_err());
}

#[test]
fn two_spellings_of_one_kind_of_fact_are_an_error_not_a_merge() {
    let both = with(
        key_case(),
        "x_contracts",
        json!({"not_null": {"shop.orders": ["order_id"]}}),
    );
    assert!(load_err(&both).contains("twice"), "{}", load_err(&both));
    let models = with(
        model_case(),
        "x_project_models",
        json!({"analytics.dim_customer": "SELECT customer_id, region FROM shop.customers"}),
    );
    assert!(load_err(&models).contains("twice"), "{}", load_err(&models));
    // an empty canonical array next to a populated smoke one is still two spellings
    let empty = with(
        with(
            key_case(),
            "x_contracts",
            json!({"not_null": {"shop.orders": ["order_id"]}}),
        ),
        "contracts",
        json!([]),
    );
    assert!(load_err(&empty).contains("twice"));
}

#[test]
fn model_and_column_names_fold_but_physical_tables_keep_case() {
    let models = with(
        model_case(),
        "project_models",
        json!({
            "analytics.dim_customer": "SELECT customer_id, region FROM shop.customers",
            "Analytics.Dim_Customer": "SELECT customer_id, region FROM shop.customers"
        }),
    );
    assert!(load_err(&models).contains("twice"), "{}", load_err(&models));
    let mut wrong = key_case();
    wrong["contracts"][0]["table"] = json!("Shop.Customers");
    assert!(load_err(&wrong).contains("not in the schema"));
    let mut tables = key_case();
    tables["schema"]["SHOP.Orders"] = json!({"a": "STRING"});
    let loaded = load(&tables);
    assert_eq!(loaded.schema["SHOP.Orders"]["a"], "STRING");
    assert_eq!(loaded.schema["shop.orders"]["order_id"], "INT64");
    tables["schema"]["`shop.orders`"] = json!({"a": "INT64"});
    assert!(load_err(&tables).contains("twice"));
    let columns = with(
        key_case(),
        "schema",
        json!({"shop.orders": {"order_id": "INT64", "ORDER_ID": "INT64"}}),
    );
    assert!(load_err(&columns).contains("twice"));
    let reserved = with(
        model_case(),
        "project_models",
        json!({(format::LEFT_MODEL.to_uppercase()): "SELECT 1 AS x"}),
    );
    assert!(load_err(&reserved).contains("reserved"));
}

#[test]
fn malformed_facts_fail_the_load() {
    let bad: Vec<(&str, Json)> = vec![
        ("not an array", json!({"kind": "unique_key"})),
        ("entry not an object", json!(["unique_key"])),
        (
            "no kind",
            json!([{"table": "shop.customers", "columns": ["customer_id"]}]),
        ),
        (
            "no table",
            json!([{"kind": "unique_key", "columns": ["customer_id"]}]),
        ),
        (
            "no columns",
            json!([{"kind": "unique_key", "table": "shop.customers"}]),
        ),
        (
            "empty columns",
            json!([{"kind": "unique_key", "table": "shop.customers", "columns": []}]),
        ),
        (
            "column not a string",
            json!([{"kind": "unique_key", "table": "shop.customers", "columns": [1]}]),
        ),
        (
            "repeated column",
            json!([{"kind": "unique_key", "table": "shop.customers", "columns": ["customer_id", "customer_id"]}]),
        ),
        (
            "table outside the schema",
            json!([{"kind": "unique_key", "table": "shop.nope", "columns": ["customer_id"]}]),
        ),
        (
            "suffix only is not a table",
            json!([{"kind": "unique_key", "table": "customers", "columns": ["customer_id"]}]),
        ),
        (
            "column outside the schema",
            json!([{"kind": "unique_key", "table": "shop.customers", "columns": ["nope"]}]),
        ),
        (
            "unknown field",
            json!([{"kind": "unique_key", "table": "shop.customers", "columns": ["customer_id"], "scope": "daily"}]),
        ),
        (
            "bad null_semantics",
            json!([{"kind": "unique_key", "table": "shop.customers", "columns": ["customer_id"], "null_semantics": "maybe"}]),
        ),
        (
            "null_semantics on not_null",
            json!([{"kind": "not_null", "table": "shop.orders", "columns": ["order_id"], "null_semantics": "equal"}]),
        ),
    ];
    for (what, contracts) in bad {
        let err = load_err(&with(key_case(), "contracts", contracts));
        assert!(!err.is_empty(), "{what}");
    }
    // x_contracts is held to the same standard
    for x in [
        json!({"unique_key": {"shop.customers": [["customer_id"]]}}),
        json!({"unique_keys": {"shop.nope": [["customer_id"]]}}),
        json!({"unique_keys": {"shop.customers": [["nope"]]}}),
        json!({"unique_keys": {"shop.customers": [[]]}}),
        json!({"foreign_keys": {"shop.orders": [{"columns": ["customer_id"], "parent": "shop.customers", "parent_columns": ["customer_id", "region"]}]}}),
        json!({"foreign_keys": {"shop.orders": [{"columns": ["customer_id"], "parent": "shop.nope", "parent_columns": ["customer_id"]}]}}),
    ] {
        let case = without(with(key_case(), "x_contracts", x.clone()), "contracts");
        let err = format::parse_checked(&case.to_string(), "smoke").expect_err(&x.to_string());
        assert!(
            !err.contains("states no contract"),
            "{x}: rejected for the wrong reason: {err}"
        );
    }
    assert!(load_err(&with(key_case(), "format_version", json!(2))).contains("format_version"));
    assert!(!load_err(&with(
        model_case(),
        "project_models",
        json!({"analytics.dim_customer": "  "})
    ))
    .is_empty());
    assert!(format::parse_checked(
        &with(
            model_case(),
            "project_models",
            json!({"analytics.dim_customer": 7})
        )
        .to_string(),
        "smoke"
    )
    .is_err());
}

#[test]
fn a_contract_kind_without_an_adapter_is_unsupported_and_leaks_nowhere() {
    let case = load(&with(
        key_case(),
        "contracts",
        json!([
            {"kind": "unique_key", "table": "shop.customers", "columns": ["customer_id"]},
            {"kind": "accepted_values", "table": "shop.customers", "columns": ["region"]}
        ]),
    ));
    let why = modes::input(&case, Mode::Contracts)
        .err()
        .expect("unsupported");
    assert!(why.contains("accepted_values"), "{why}");
    // the facts that could be read do not run alone in another mode
    for mode in [Mode::Schema, Mode::Project] {
        assert_eq!(fact_counts(&facts(&case, mode)), (0, 0, 0));
    }
    let record = classify(
        &case,
        Mode::Contracts,
        &run(&PublicProver, &case, Mode::Contracts),
    );
    assert!(matches!(record.outcome, Outcome::Unsupported(_)));
    assert_eq!(record.status, "unsupported");
}

#[test]
fn incompatible_null_semantics_are_unsupported_unless_the_columns_cannot_be_null() {
    let key = |nulls: &str| json!({"kind": "unique_key", "table": "shop.customers", "columns": ["customer_id"], "null_semantics": nulls});
    // the prover and the shared corpus read a key with NULLs equal: the same thing
    let equal = load(&with(key_case(), "contracts", json!([key("equal")])));
    assert_eq!(fact_counts(&facts(&equal, Mode::Contracts)), (0, 1, 0));
    // a key whose NULLs are distinct says less, so it cannot become a plain key
    let distinct = load(&with(key_case(), "contracts", json!([key("distinct")])));
    let why = modes::input(&distinct, Mode::Contracts)
        .err()
        .expect("unsupported");
    assert!(why.contains("NULL semantics"), "{why}");
    assert_eq!(fact_counts(&facts(&distinct, Mode::Project)), (0, 0, 0));
    // with the column declared NOT NULL the two readings agree
    let settled = load(&with(
        key_case(),
        "contracts",
        json!([key("distinct"), {"kind": "not_null", "table": "shop.customers", "columns": ["customer_id"]}]),
    ));
    assert_eq!(fact_counts(&facts(&settled, Mode::Contracts)), (1, 1, 0));
}

#[test]
fn the_facts_checker_reads_keys_with_nulls_equal() {
    let case = load(&key_case());
    let database = |rows: Vec<Vec<Value>>| {
        let mut db = Database::new();
        db.insert(
            "shop.customers",
            Table {
                columns: vec!["customer_id".into(), "region".into()],
                rows,
            },
        );
        db
    };
    let row = |k: Value| vec![k, Value::Str("EU".into())];
    assert_eq!(
        contract_check(
            &case,
            &database(vec![row(Value::Int(1)), row(Value::Int(2))])
        ),
        ContractCheck::Holds
    );
    assert!(contract_check(
        &case,
        &database(vec![row(Value::Int(1)), row(Value::Int(1))])
    )
    .is_broken());
    // two NULL keys are the same key
    assert!(contract_check(&case, &database(vec![row(Value::Null), row(Value::Null)])).is_broken());
    assert_eq!(
        contract_check(&case, &database(vec![row(Value::Null), row(Value::Int(1))])),
        ContractCheck::Holds
    );
}

#[test]
fn mode_verdicts_must_agree_with_expected_and_weakest_mode() {
    let _ = load(&key_case());
    // missing mode, unknown mode, a verdict above or below its place
    for bad in [
        json!({"sql": "unknown", "schema": "unknown", "project": "unknown"}),
        json!({"sql": "unknown", "schema": "unknown", "project": "unknown", "contracts": "equivalent", "ideal": "equivalent"}),
        verdicts("unknown", "unknown", "equivalent", "equivalent"),
        verdicts("unknown", "unknown", "unknown", "unknown"),
        verdicts("equivalent", "equivalent", "equivalent", "equivalent"),
        verdicts("unknown", "unknown", "unknown", "different"),
    ] {
        assert!(
            format::parse_checked(
                &with(key_case(), "mode_verdicts", bad.clone()).to_string(),
                "smoke"
            )
            .is_err(),
            "{bad}"
        );
    }
    // without stated verdicts an equivalence is unknown below its weakest mode and a pair that
    // is different, invalid or unknown is judged the same in every mode
    let derived = load(&without(key_case(), "mode_verdicts"));
    let stated = load(&key_case());
    assert_eq!(derived.mode_expected, stated.mode_expected);
    assert_eq!(derived.expected_in(Mode::Project), Expected::Unknown);
    assert_eq!(derived.expected_in(Mode::Contracts), Expected::Equivalent);
    let different = load(&without(
        with(
            with(bare_case(), "id", json!("adapter-different")),
            "weakest_mode",
            json!("project"),
        ),
        "mode_verdicts",
    ));
    assert!(Mode::ALL
        .iter()
        .all(|m| different.expected_in(*m) == Expected::Different));
}

/// A prover that claims a status with no counterexample.
struct Claim(EquivalenceStatus);

impl Prover for Claim {
    fn prove(&self, _: &modes::ModeInput) -> kumosql::prover::EquivalenceResult {
        let mut r = kumosql::prover::EquivalenceResult::unknown("claimed");
        r.status = self.0;
        r
    }
}

fn outcomes(prover: &dyn Prover, case: &Case) -> Vec<(Mode, &'static str)> {
    Mode::ALL
        .into_iter()
        .map(|m| (m, classify(case, m, &run(prover, case, m)).outcome.class()))
        .collect()
}

#[test]
fn a_verdict_is_judged_against_its_own_mode_not_only_the_global_weakest() {
    // equivalent from the contracts mode on: a proof is right there and wrong below
    let key = load(&key_case());
    assert_eq!(
        outcomes(&Claim(EquivalenceStatus::Proven), &key),
        vec![
            (Mode::Sql, "wrong"),
            (Mode::Schema, "wrong"),
            (Mode::Project, "wrong"),
            (Mode::Contracts, "proved"),
        ]
    );
    // a refutation with no database to re-evaluate is never enough below the weakest mode
    assert!(outcomes(&Claim(EquivalenceStatus::NotEquivalent), &key)
        .iter()
        .all(|(_, c)| *c == "wrong"));
    // different, but only once the schema is known: the sql mode cannot decide it
    let staged = load(&with(
        with(
            with(bare_case(), "id", json!("adapter-staged")),
            "weakest_mode",
            json!("schema"),
        ),
        "mode_verdicts",
        verdicts("unknown", "different", "different", "different"),
    ));
    assert_eq!(staged.expected_in(Mode::Sql), Expected::Unknown);
    let refuted = outcomes(&Claim(EquivalenceStatus::NotEquivalent), &staged);
    assert_eq!(refuted[0], (Mode::Sql, "wrong"), "{refuted:?}");
    assert_eq!(refuted[1], (Mode::Schema, "refuted"));
    // and a proof of a different pair is wrong everywhere
    assert!(outcomes(&Claim(EquivalenceStatus::Proven), &staged)
        .iter()
        .all(|(m, c)| *m == Mode::Contracts || *c == "wrong"));
    // the same pair without stated verdicts is judged the same in every mode
    let plain = load(&without(staged_json(), "mode_verdicts"));
    let refuted = outcomes(&Claim(EquivalenceStatus::NotEquivalent), &plain);
    assert_eq!(refuted[0], (Mode::Sql, "refuted"));
}

fn staged_json() -> Json {
    with(
        with(bare_case(), "id", json!("adapter-plain")),
        "weakest_mode",
        json!("schema"),
    )
}

#[test]
fn the_real_prover_proves_a_declared_key_only_in_the_contracts_mode() {
    let case = load(&key_case());
    let classes = outcomes(&PublicProver, &case);
    for (mode, class) in &classes {
        match mode {
            Mode::Contracts => assert_eq!(*class, "proved"),
            // a refutation below the weakest mode is right only with a witness we re-evaluated
            _ => assert!(
                matches!(*class, "refuted_below_weakest" | "unknown" | "conditional"),
                "{} mode: {class}",
                mode.name()
            ),
        }
    }
    let record = classify(
        &case,
        Mode::Contracts,
        &run(&PublicProver, &case, Mode::Contracts),
    );
    assert!(record.assumption_sources.contains("declared_facts"));
    assert_eq!(record.analyst_outcome, "conditional");
}

#[test]
fn an_inlined_project_model_is_never_a_wrong_verdict_in_a_lower_mode() {
    let case = load(&model_case());
    for (mode, class) in outcomes(&PublicProver, &case) {
        assert_ne!(class, "wrong", "{} mode", mode.name());
        if mode < Mode::Project {
            assert_ne!(
                class,
                "proved",
                "{} mode proves from a model it cannot see",
                mode.name()
            );
        }
        if mode == Mode::Contracts {
            assert_eq!(class, "unsupported", "the case states no contract");
        }
    }
}

#[test]
fn a_below_mode_witness_must_break_the_facts_of_the_weakest_mode_and_keep_those_below() {
    let contracts = load(&key_case());
    assert!(matches!(
        witness::check_below(&contracts),
        Check::Confirmed | Check::Unevaluable(_)
    ));
    let models = load(&model_case());
    assert!(matches!(
        witness::check_below(&models),
        Check::Confirmed | Check::Unevaluable(_)
    ));
    // a witness that keeps the key it is meant to break shows nothing about the weaker modes
    let keeps = {
        let mut v = key_case();
        v["below_mode_witness"]["tables"]["shop.customers"] =
            json!([{"customer_id": 10, "region": "EU"}]);
        v["below_mode_witness"]["left_bag"] = json!([[100]]);
        v["below_mode_witness"]["right_bag"] = json!([[200]]);
        load(&v)
    };
    assert!(matches!(witness::check_below(&keeps), Check::Mismatch(_)));
    // one that keeps every model definition does not break the project facts either
    let keeps_model = {
        let mut v = model_case();
        v["below_mode_witness"]["tables"]["analytics.dim_customer"] =
            json!([{"customer_id": 10, "region": "EU"}]);
        v["below_mode_witness"]["left_bag"] = json!([[100]]);
        v["below_mode_witness"]["right_bag"] = json!([[200]]);
        load(&v)
    };
    assert!(matches!(
        witness::check_below(&keeps_model),
        Check::Mismatch(_)
    ));
    // recorded bags the queries do not return are a fixture defect, not a verdict
    let lies = {
        let mut v = key_case();
        v["below_mode_witness"]["left_bag"] = json!([[999]]);
        load(&v)
    };
    assert!(matches!(
        witness::check_below(&lies),
        Check::Mismatch(_) | Check::Unevaluable(_)
    ));
    // a witness belongs to an equivalence that needs project or contracts facts
    assert!(!load_err(&with(
        bare_case(),
        "below_mode_witness",
        key_case()["below_mode_witness"].clone()
    ))
    .is_empty());
    let equal_bags = {
        let mut v = key_case();
        v["below_mode_witness"]["left_bag"] = json!([[100]]);
        v
    };
    assert!(load_err(&equal_bags).contains("no difference"));
}

#[test]
fn model_checks_read_the_stored_table_against_the_definition() {
    let case = load(&model_case());
    let customers = Table {
        columns: vec!["customer_id".into(), "region".into()],
        rows: vec![vec![Value::Int(10), Value::Str("EU".into())]],
    };
    let mut db = Database::new();
    db.insert("shop.customers", customers.clone());
    db.insert("analytics.dim_customer", customers.clone());
    assert_eq!(check_models(&case, &db), ModelCheck::Holds);
    let mut stale = db.clone();
    stale.insert(
        "analytics.dim_customer",
        Table {
            columns: customers.columns.clone(),
            rows: vec![],
        },
    );
    assert!(matches!(check_models(&case, &stale), ModelCheck::Broken(_)));
}

#[test]
fn a_model_the_adapter_cannot_use_makes_the_mode_unsupported_not_a_plain_table() {
    // never read: a misspelled name would leave the declared table in place and prove nothing
    let unread = load(&with(
        model_case(),
        "left_sql",
        json!("SELECT SUM(o.amount) AS revenue FROM shop.orders AS o LEFT JOIN shop.customers AS d ON o.customer_id = d.customer_id"),
    ));
    let why = modes::input(&unread, Mode::Project)
        .err()
        .expect("unsupported");
    assert!(why.contains("read by neither"), "{why}");
    assert!(modes::input(&unread, Mode::Schema).is_ok());
    // the schema declares other columns for the model than its definition returns
    let drift = load(&with(
        model_case(),
        "project_models",
        json!({"analytics.dim_customer": "SELECT customer_id, MIN(region) AS area FROM shop.customers GROUP BY customer_id"}),
    ));
    let why = modes::input(&drift, Mode::Project)
        .err()
        .expect("unsupported");
    assert!(why.contains("declares"), "{why}");
    // a definition that is no single query
    let opaque = load(&with(
        model_case(),
        "project_models",
        json!({"analytics.dim_customer": "CREATE TABLE x AS SELECT 1 AS customer_id, 'a' AS region"}),
    ));
    assert!(modes::input(&opaque, Mode::Project).is_err());
    let record = classify(
        &opaque,
        Mode::Project,
        &run(&PublicProver, &opaque, Mode::Project),
    );
    assert!(matches!(record.outcome, Outcome::Unsupported(_)));
}

#[test]
fn a_missing_corpus_directory_is_a_problem_not_an_empty_corpus() {
    let dir =
        std::env::temp_dir().join(format!("kumosql_four_mode_missing_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(format::load_dir(&dir, "corpus").is_err());
}

#[test]
fn set_quantifiers_are_checked_before_normalization() {
    for op in [
        "UNION",
        "INTERSECT",
        "EXCEPT",
        "EXCEPT ALL",
        "INTERSECT ALL",
    ] {
        let mut case = load(&bare_case());
        case.left_sql = "SELECT 1 AS n".into();
        case.right_sql = format!("SELECT * FROM (SELECT 1 AS n {op} SELECT 1 AS n)");
        for mode in [Mode::Sql, Mode::Schema, Mode::Project] {
            let result = PublicProver.prove(&input(&case, mode));
            assert_eq!(result.status, EquivalenceStatus::Unknown, "{op}");
            assert!(result
                .reason
                .contains("right query has a GoogleSQL parse error"));
        }
    }
    for op in [
        "UNION ALL",
        "UNION DISTINCT",
        "EXCEPT DISTINCT",
        "INTERSECT DISTINCT",
    ] {
        let mut case = load(&bare_case());
        case.left_sql = format!("SELECT 1 AS n {op} SELECT 1 AS n");
        case.right_sql = case.left_sql.clone();
        assert!(
            PublicProver.prove(&input(&case, Mode::Sql)).proven(),
            "{op}"
        );
    }
}

#[test]
fn differing_implicit_labels_need_column_resolution() {
    let mut case = load(&key_case());
    case.left_sql = "SELECT x.region FROM shop.orders x".into();
    case.right_sql = "SELECT x.amount FROM shop.orders x".into();
    for mode in Mode::ALL {
        let result = PublicProver.prove(&input(&case, mode));
        assert_eq!(result.status, EquivalenceStatus::Unknown);
        if mode == Mode::Sql {
            assert!(result.reason.contains("cannot validate"));
        } else {
            assert!(result.reason.contains("absent from its declared table"));
        }
    }
    case.left_sql = "SELECT x.customer_id FROM shop.orders x".into();
    assert_eq!(
        PublicProver.prove(&input(&case, Mode::Schema)).status,
        EquivalenceStatus::NotEquivalent
    );
}

#[test]
fn ordered_reductions_require_a_stable_type() {
    let mut exact = load(&key_case());
    exact.left_sql = ORDERS_SUM.into();
    exact.right_sql =
        "SELECT SUM(amount) AS revenue FROM (SELECT amount FROM shop.orders ORDER BY amount)"
            .into();
    assert!(PublicProver.prove(&input(&exact, Mode::Schema)).proven());

    let mut v = key_case();
    v["schema"]["shop.orders"]["amount"] = json!("DOUBLE");
    let mut case = load(&v);
    for aggregate in ["SUM", "AVG"] {
        case.left_sql = format!("SELECT {aggregate}(amount) AS v FROM shop.orders");
        case.right_sql = format!(
            "SELECT {aggregate}(amount) AS v FROM (SELECT amount FROM shop.orders ORDER BY amount)"
        );
        for mode in Mode::ALL {
            let result = PublicProver.prove(&input(&case, mode));
            assert_eq!(result.status, EquivalenceStatus::Unknown);
            assert!(result.reason.contains("aggregation order"));
        }
    }
}
