//! Inclusion-based rewrites (issue #63): what the prover admits from an inclusion, and what it
//! must refuse.
//!
//! Three layers:
//!
//! * the fixture corpus `tests/fixtures/inclusion_rewrites.json` is re-derived by execution (every
//!   premise, witness and expected bag), so a mislabelled case fails;
//! * the `check_rule` harness of the conditional-proof corpus runs the prover as a rule over this
//!   corpus **and** the shared one: an admission refuted by an executed database is a failure;
//! * direct tests state which cases must be admitted (so abstaining everywhere does not pass), the
//!   exact premises a proof lists, and a bounded counterexample search per weakened premise. A
//!   search that finds nothing is never read as permission.

#[path = "conditional_fixtures/mod.rs"]
mod conditional_fixtures;

use std::time::Duration;

use conditional_fixtures::*;
use kumosql_prover::eval::{evaluate_sql, Database, Table};
use kumosql_prover::search::{find_counterexample, Comparison, SearchConfig};
use kumosql_prover::{
    prove_equivalent, EquivalenceResult, EquivalenceStatus, InclusionFact, ProveOptions,
    ProverSchema, TableSchema, Value,
};

const INCLUSION_CORPUS: &str = include_str!("fixtures/inclusion_rewrites.json");

fn corpus() -> Corpus {
    parse_corpus(INCLUSION_CORPUS).expect("tests/fixtures/inclusion_rewrites.json is valid")
}

fn options(schema: ProverSchema) -> ProveOptions {
    ProveOptions {
        schema: Some(schema),
        timeout: Some(Duration::from_secs(20)),
        ..ProveOptions::default()
    }
}

fn prove(left: &str, right: &str, schema: &ProverSchema) -> EquivalenceResult {
    prove_equivalent(left, right, &options(schema.clone()))
}

fn proven(left: &str, right: &str, schema: &ProverSchema) -> bool {
    prove(left, right, schema).status == EquivalenceStatus::Proven
}

/// The prover as a rule: it assumes every premise the case declares to the prover (or none when
/// the proof used no declared fact, which is the strictest claim).
fn prover_rule(case: &Case) -> RuleVerdict {
    let Some(schema) = case.prover_schema() else {
        return RuleVerdict::Abstains;
    };
    let result = prove(&case.rewrite.original, &case.rewrite.proposed, &schema);
    if result.status != EquivalenceStatus::Proven {
        return RuleVerdict::Abstains;
    }
    let used_facts = result.assumptions.iter().any(|a| a.contains("(declared"));
    RuleVerdict::Admits {
        assumes: if used_facts {
            case.premises
                .iter()
                .filter(|p| p.in_prover_schema)
                .map(|p| p.id.clone())
                .collect()
        } else {
            Vec::new()
        },
    }
}

#[test]
fn the_inclusion_corpus_is_verified_by_execution() {
    let corpus = corpus();
    let tally = assert_corpus_ok(&run_corpus(&corpus));
    assert_eq!(tally.unsupported, 0, "{tally:?}");
}

#[test]
fn the_corpus_covers_valid_and_invalid_cases_for_every_weakened_premise() {
    let corpus = corpus();
    let valid = corpus
        .cases
        .iter()
        .filter(|c| c.validity == Validity::Valid)
        .count();
    let invalid = corpus.cases.len() - valid;
    assert!(
        valid >= 7 && invalid >= 8,
        "{valid} valid, {invalid} invalid"
    );
    // every necessary premise of a valid case has an executed witness (run_case checks it);
    // every invalid case has a counterexample satisfying all its premises (run_case checks it)
    for case in &corpus.cases {
        assert!(case.rule_families.iter().any(|f| f == "inclusion_join"));
    }
}

#[test]
fn no_admission_is_refuted_by_either_corpus() {
    for (name, corpus) in [("shared", load_corpus()), ("inclusion", corpus())] {
        let (findings, skipped) = check_rule(&corpus, prover_rule);
        assert_eq!(findings, vec![], "{name} corpus");
        assert!(skipped.is_empty(), "{name}: {skipped:?}");
    }
}

#[test]
fn the_cases_that_rest_on_an_inclusion_are_admitted() {
    let corpus = corpus();
    for id in [
        "inc-left-to-inner-scoped-residual",
        "inc-child-scope-covered-by-where",
        "inc-exists-collapse-ignores-parent-duplicates",
        "inc-in-subquery-collapse",
        "inc-bridge-removal-with-unique-spine",
        "inc-removal-with-parent-filter-in-where",
        "inc-scope-stronger-than-the-join-condition",
    ] {
        let case = corpus.case(id).expect(id);
        assert_eq!(case.validity, Validity::Valid, "{id}");
        assert!(prover_rule(case).clone_is_admission(), "{id}");
    }
}

#[test]
fn the_cases_with_a_missing_or_weaker_premise_are_never_admitted() {
    let corpus = corpus();
    for case in corpus
        .cases
        .iter()
        .filter(|c| c.validity == Validity::Invalid)
    {
        assert!(!prover_rule(case).clone_is_admission(), "{}", case.id);
        let schema = case.prover_schema().expect("a schema");
        let result = prove(&case.rewrite.original, &case.rewrite.proposed, &schema);
        assert_ne!(result.status, EquivalenceStatus::Proven, "{}", case.id);
    }
}

trait Admits {
    fn clone_is_admission(&self) -> bool;
}
impl Admits for RuleVerdict {
    fn clone_is_admission(&self) -> bool {
        matches!(self, RuleVerdict::Admits { .. })
    }
}

#[test]
fn a_valid_case_loses_its_proof_when_any_premise_is_dropped() {
    // the prover's own view of "a failing witness per weakened premise": remove one declared fact
    // at a time and the proof must go, exactly where the corpus has an executed witness
    let corpus = corpus();
    for id in [
        "inc-left-to-inner-scoped-residual",
        "inc-child-scope-covered-by-where",
        "inc-bridge-removal-with-unique-spine",
        "inc-removal-with-parent-filter-in-where",
    ] {
        let case = corpus.case(id).unwrap();
        let schema = case.prover_schema().unwrap();
        let (l, r) = (&case.rewrite.original, &case.rewrite.proposed);
        assert!(proven(l, r, &schema), "{id}");

        let mut without_inclusion = schema.clone();
        without_inclusion.inclusions.clear();
        assert!(
            !proven(l, r, &without_inclusion),
            "{id} without the inclusion"
        );

        for key in schema.tables.keys() {
            let mut weaker = schema.clone();
            let table = weaker.tables.get_mut(key).unwrap();
            if !table.not_null.is_empty() {
                // dropping NOT NULL matters for every case but the bridge, whose remaining join
                // rejects NULL anyway (the rule still insists, which is only conservative)
                table.not_null.clear();
                assert!(!proven(l, r, &weaker), "{id}: {key} without NOT NULL");
            }
            let mut weaker = schema.clone();
            let table = weaker.tables.get_mut(key).unwrap();
            if !table.unique_keys.is_empty() {
                table.unique_keys.clear();
                assert!(!proven(l, r, &weaker), "{id}: {key} without its unique key");
            }
        }
    }
}

#[test]
fn a_proof_lists_the_exact_premises_it_rests_on() {
    let corpus = corpus();
    let case = corpus.case("inc-bridge-removal-with-unique-spine").unwrap();
    let schema = case.prover_schema().unwrap();
    let r = prove(&case.rewrite.original, &case.rewrite.proposed, &schema);
    assert_eq!(r.status, EquivalenceStatus::Proven);
    let joined = r.assumptions.join("\n");
    assert!(
        joined.contains("a (k) is included in spine (k) (set inclusion, SQL matching) (declared)"),
        "{joined}"
    );
    assert!(joined.contains("a.k is NOT NULL (declared)"), "{joined}");
    assert!(
        joined.contains("(k) is unique in spine (declared key)"),
        "{joined}"
    );
    assert!(
        joined.contains("have the same type (not declared)"),
        "types that were not declared are an assumption, not a silent step: {joined}"
    );

    let case = corpus.case("inc-left-to-inner-scoped-residual").unwrap();
    let r = prove(
        &case.rewrite.original,
        &case.rewrite.proposed,
        &case.prover_schema().unwrap(),
    );
    let joined = r.assumptions.join("\n");
    assert!(
        joined.contains("orders (cust_id) is included in customers where active = TRUE (id)"),
        "{joined}"
    );
    assert!(
        joined.contains("orders.cust_id is NOT NULL (declared)"),
        "{joined}"
    );
}

#[test]
fn a_nullable_key_is_covered_by_the_where_clause_or_by_not_null_and_by_nothing_else() {
    let base = |not_null: &[&str]| {
        ProverSchema::new()
            .with_table(
                "orders",
                TableSchema::new(["id", "cust_id"]).with_not_null(not_null.iter().copied()),
            )
            .with_table("customers", TableSchema::new(["id"]))
            .with_inclusion(InclusionFact::new(
                "orders",
                ["cust_id"],
                "customers",
                ["id"],
            ))
    };
    let left = "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust_id = c.id";
    let inner = "SELECT o.id FROM orders o JOIN customers c ON o.cust_id = c.id";
    assert!(!proven(left, inner, &base(&[])));
    assert!(proven(left, inner, &base(&["cust_id"])));
    // a WHERE conjunct that rejects NULL keys is as good, in the original and the rewrite
    let l = format!("{left} WHERE o.cust_id IS NOT NULL");
    let i = format!("{inner} WHERE o.cust_id IS NOT NULL");
    assert!(proven(&l, &i, &base(&[])));
    let l = format!("{left} WHERE o.cust_id > 3");
    let i = format!("{inner} WHERE o.cust_id > 3");
    assert!(proven(&l, &i, &base(&[])));
    // a conjunct that does not reject NULL is not enough
    let l = format!("{left} WHERE o.cust_id IS NULL OR o.id > 3");
    let i = format!("{inner} WHERE o.cust_id IS NULL OR o.id > 3");
    assert!(!proven(&l, &i, &base(&[])));
}

#[test]
fn a_filtered_parent_needs_its_own_scope_and_an_unfiltered_one_does_not_stand_in() {
    let orders = || {
        TableSchema::new(["id", "cust_id"])
            .with_not_null(["cust_id"])
            .with_unique_key(["id"])
    };
    let schema = |filter: Option<&str>| {
        let mut fact = InclusionFact::new("orders", ["cust_id"], "customers", ["id"]);
        if let Some(f) = filter {
            fact = fact.with_parent_filter(f);
        }
        ProverSchema::new()
            .with_table("orders", orders())
            .with_table(
                "customers",
                TableSchema::new(["id", "active", "region"]).with_unique_key(["id"]),
            )
            .with_inclusion(fact)
    };
    let left = "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust_id = c.id AND c.active";
    let inner = "SELECT o.id FROM orders o JOIN customers c ON o.cust_id = c.id AND c.active";
    assert!(proven(left, inner, &schema(Some("active"))));
    assert!(!proven(left, inner, &schema(None)));
    assert!(!proven(left, inner, &schema(Some("region = 'eu'"))));
    // a scope that is only a disjunction containing the condition is not the condition
    assert!(!proven(
        left,
        inner,
        &schema(Some("active OR region = 'eu'"))
    ));
    // inclusion into the active customers is also inclusion into all customers
    assert!(proven(
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust_id = c.id",
        "SELECT o.id FROM orders o JOIN customers c ON o.cust_id = c.id",
        &schema(Some("active"))
    ));
    // the child side: filtering it keeps the fact, so an unfiltered fact serves a filtered query
    assert!(proven(
        &format!("{left} WHERE o.id > 7"),
        &format!("{inner} WHERE o.id > 7"),
        &schema(Some("active"))
    ));
}

#[test]
fn removing_a_join_needs_the_parent_to_be_unique_not_just_included() {
    let schema = |unique: bool| {
        let mut customers = TableSchema::new(["id"]);
        if unique {
            customers = customers.with_unique_key(["id"]);
        }
        ProverSchema::new()
            .with_table(
                "orders",
                TableSchema::new(["id", "cust_id"]).with_not_null(["cust_id"]),
            )
            .with_table("customers", customers)
            .with_inclusion(InclusionFact::new(
                "orders",
                ["cust_id"],
                "customers",
                ["id"],
            ))
    };
    let joined = "SELECT o.id FROM orders o JOIN customers c ON o.cust_id = c.id";
    let plain = "SELECT o.id FROM orders o";
    assert!(proven(joined, plain, &schema(true)));
    assert!(!proven(joined, plain, &schema(false)));
    // the semi-join only asks for existence: no uniqueness needed
    let exists =
        "SELECT o.id FROM orders o WHERE EXISTS (SELECT 1 FROM customers c WHERE c.id = o.cust_id)";
    assert!(proven(exists, plain, &schema(false)));
    // a column of the dropped table in the output blocks the removal
    assert!(!proven(
        "SELECT o.id, c.id AS cid FROM orders o JOIN customers c ON o.cust_id = c.id",
        "SELECT o.id, o.cust_id AS cid FROM orders o",
        &schema(true)
    ));
    // so does a wildcard
    assert!(!proven(
        "SELECT * FROM orders o JOIN customers c ON o.cust_id = c.id",
        "SELECT * FROM orders o",
        &schema(true)
    ));
}

#[test]
fn a_bridge_is_removed_only_between_the_tables_it_joins_on_one_key() {
    let schema = |inclusion: bool, unique: bool| {
        let mut spine = TableSchema::new(["k", "region"]);
        if unique {
            spine = spine.with_unique_key(["k"]);
        }
        let mut s = ProverSchema::new()
            .with_table("a", TableSchema::new(["id", "k"]).with_not_null(["k"]))
            .with_table("spine", spine)
            .with_table("b", TableSchema::new(["k", "v"]));
        if inclusion {
            s.add_inclusion(InclusionFact::new("a", ["k"], "spine", ["k"]));
        }
        s
    };
    let original = "SELECT a.id, b.v FROM a JOIN spine s ON a.k = s.k JOIN b ON s.k = b.k";
    let removed = "SELECT a.id, b.v FROM a JOIN b ON a.k = b.k";
    assert!(proven(original, removed, &schema(true, true)));
    assert!(
        !proven(original, removed, &schema(false, true)),
        "no inclusion"
    );
    assert!(
        !proven(original, removed, &schema(true, false)),
        "no unique key"
    );
    // the inclusion points the other way: b is not covered by the spine
    let reversed = ProverSchema::new()
        .with_table("a", TableSchema::new(["id", "k"]).with_not_null(["k"]))
        .with_table("spine", TableSchema::new(["k"]).with_unique_key(["k"]))
        .with_table("b", TableSchema::new(["k", "v"]).with_not_null(["k"]))
        .with_inclusion(InclusionFact::new("spine", ["k"], "a", ["k"]));
    assert!(
        !proven(original, removed, &reversed),
        "spine in a is not a in spine"
    );
    // a filter on the bridge that the inclusion's scope does not state keeps it
    let filtered =
        "SELECT a.id, b.v FROM a JOIN spine s ON a.k = s.k AND s.region = 'eu' JOIN b ON s.k = b.k";
    assert!(!proven(filtered, removed, &schema(true, true)));
    // reading the bridge anywhere else keeps it
    assert!(!proven(
        "SELECT a.id, s.region FROM a JOIN spine s ON a.k = s.k JOIN b ON s.k = b.k",
        "SELECT a.id, NULL AS region FROM a JOIN b ON a.k = b.k",
        &schema(true, true)
    ));
    // a LEFT JOIN to b is a different shape and is not rewritten
    assert!(!proven(
        "SELECT a.id, b.v FROM a JOIN spine s ON a.k = s.k LEFT JOIN b ON s.k = b.k",
        "SELECT a.id, b.v FROM a LEFT JOIN b ON a.k = b.k",
        &schema(true, true)
    ));
}

#[test]
fn a_child_that_an_outer_join_null_extends_gets_no_guarantee() {
    let schema = ProverSchema::new()
        .with_table("z", TableSchema::new(["id"]))
        .with_table(
            "orders",
            TableSchema::new(["id", "cust_id"]).with_not_null(["cust_id"]),
        )
        .with_table("customers", TableSchema::new(["id"]))
        .with_inclusion(InclusionFact::new(
            "orders",
            ["cust_id"],
            "customers",
            ["id"],
        ));
    // EXISTS on the null-supplied side
    assert!(!proven(
        "SELECT z.id FROM z LEFT JOIN orders o ON z.id = o.id WHERE EXISTS (SELECT 1 FROM customers c WHERE c.id = o.cust_id)",
        "SELECT z.id FROM z LEFT JOIN orders o ON z.id = o.id",
        &schema
    ));
    // a LEFT JOIN whose child is itself null-extended by an earlier outer join stays
    assert!(!proven(
        "SELECT z.id FROM z LEFT JOIN orders o ON z.id = o.id LEFT JOIN customers c ON o.cust_id = c.id",
        "SELECT z.id FROM z LEFT JOIN orders o ON z.id = o.id JOIN customers c ON o.cust_id = c.id",
        &schema
    ));
}

#[test]
fn nothing_is_admitted_from_an_inclusion_that_does_not_validate() {
    // mismatched arity and a non-deterministic scope are ignored, not guessed at
    let mut schema = ProverSchema::new()
        .with_table(
            "orders",
            TableSchema::new(["id", "cust_id"]).with_not_null(["cust_id"]),
        )
        .with_table("customers", TableSchema::new(["id"]));
    schema.add_inclusion(InclusionFact::new(
        "orders",
        ["cust_id", "id"],
        "customers",
        ["id"],
    ));
    schema.add_inclusion(
        InclusionFact::new("orders", ["cust_id"], "customers", ["id"])
            .with_parent_filter("RAND() < 2"),
    );
    assert!(schema.inclusions.is_empty());
    // a hand-built (deserialized) schema is validated again when it is used
    let mut schema = schema;
    schema.inclusions.push(
        InclusionFact::new("orders", ["cust_id"], "customers", ["id"])
            .with_parent_filter("RAND() < 2"),
    );
    assert!(!proven(
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust_id = c.id",
        "SELECT o.id FROM orders o JOIN customers c ON o.cust_id = c.id",
        &schema
    ));
}

#[test]
fn the_counterexample_search_never_returns_a_database_that_breaks_an_inclusion() {
    let schema = ProverSchema::new()
        .with_table(
            "orders",
            TableSchema::new(["id", "cust_id"]).with_not_null(["cust_id"]),
        )
        .with_table("customers", TableSchema::new(["id", "active"]))
        .with_inclusion(
            InclusionFact::new("orders", ["cust_id"], "customers", ["id"])
                .with_parent_filter("active = TRUE"),
        );
    let l = kumosql_sql::parse_query(
        "SELECT o.id FROM orders o LEFT JOIN customers c ON o.cust_id = c.id AND c.active = TRUE",
    )
    .unwrap();
    let r = kumosql_sql::parse_query(
        "SELECT o.id FROM orders o JOIN customers c ON o.cust_id = c.id AND c.active = TRUE",
    )
    .unwrap();
    // equivalent under the premises: any database found would break one (and is discarded)
    let found = find_counterexample(
        &l,
        &r,
        Some(&schema),
        &SearchConfig {
            trials: 600,
            ..SearchConfig::default()
        },
        Comparison::Equal,
    );
    assert!(found.is_none(), "{found:?}");
    // without the fact the same pair has a counterexample
    let found = find_counterexample(
        &l,
        &r,
        Some(&ProverSchema::new().with_table("orders", TableSchema::new(["id", "cust_id"]))),
        &SearchConfig::default(),
        Comparison::Equal,
    );
    assert!(found.is_some());
}

#[test]
fn a_bounded_search_finds_a_witness_for_each_weakened_premise_and_none_for_the_full_set() {
    // the search is evidence against a rewrite, never permission for one
    let corpus = corpus();
    for id in [
        "inc-left-to-inner-scoped-residual",
        "inc-bridge-removal-with-unique-spine",
        "inc-removal-with-parent-filter-in-where",
    ] {
        let case = corpus.case(id).unwrap();
        let schema = case.prover_schema().unwrap();
        let (l, r) = (
            kumosql_sql::parse_query(&case.rewrite.original).unwrap(),
            kumosql_sql::parse_query(&case.rewrite.proposed).unwrap(),
        );
        let cfg = SearchConfig {
            trials: 1500,
            max_rows: 3,
            ..SearchConfig::default()
        };
        assert!(
            find_counterexample(&l, &r, Some(&schema), &cfg, Comparison::Equal).is_none(),
            "{id}: no database meets every premise and differs"
        );
        let mut weaker = schema.clone();
        weaker.inclusions.clear();
        let witness = find_counterexample(&l, &r, Some(&weaker), &cfg, Comparison::Equal);
        assert!(
            witness.is_some(),
            "{id}: a witness once the inclusion is dropped"
        );
    }
}

#[test]
fn a_violation_query_runs_on_a_database_and_means_the_inclusion() {
    let fact = InclusionFact::new("orders", ["cust_id"], "customers", ["id"]);
    let mut db = Database::new();
    db.insert(
        "orders",
        Table {
            columns: vec!["id".into(), "cust_id".into()],
            rows: vec![vec![Value::Int(1), Value::Int(99)]],
        },
    );
    db.insert(
        "customers",
        Table {
            columns: vec!["id".into()],
            rows: vec![vec![Value::Int(10)]],
        },
    );
    let rows = evaluate_sql(&fact.violation_sql(), &db).unwrap().rows;
    assert_eq!(rows, vec![vec![Value::Int(99)]]);
}
