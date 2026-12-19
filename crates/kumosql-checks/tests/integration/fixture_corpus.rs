//! The conditional-proof fixture corpus (`kumosql-prover/tests/fixtures/conditional_proofs.json`,
//! issue #55) used as an executable oracle for the generated SQL.
//!
//! Every fixture premise that a fact kind can express is written here as a [`Fact`]. For each
//! instance of each case, the generated violation SQL must return rows exactly when the fixture
//! says the instance violates that premise (`violates`, itself re-derived by the fixture runner
//! from the hand-written `violation_sql`), and where the fixture's own query returns key
//! columns, the generated query must return the same violating keys.
//!
//! Premises with no fact kind (disjointness, cardinality) are listed as unsupported and must
//! come back as such; a new fixture premise that is neither mapped nor allowed to be
//! unsupported fails the test.

#[path = "../../../kumosql-prover/tests/conditional_fixtures/mod.rs"]
mod conditional_fixtures;

use std::collections::BTreeSet;

use conditional_fixtures::{load_corpus, Case, PremiseKind};
use kumosql_checks::{violation_sql, CheckError, CheckOptions, Unsupported};
use kumosql_facts::{col, lit, Fact, Matching, Predicate};
use kumosql_prover::eval::evaluate_sql;
use kumosql_prover::Value as Sv;

fn not_null(rel: &str, column: &str) -> Fact {
    Fact::not_null(rel, column).build().unwrap()
}

fn unique(rel: &str, columns: &[&str], matching: Matching) -> Fact {
    Fact::unique(rel)
        .columns(columns.iter().copied())
        .matching(matching)
        .build()
        .unwrap()
}

fn fd(rel: &str, det: &[&str], dep: &[&str]) -> Fact {
    Fact::functional_dependency(rel, det.iter().copied(), dep.iter().copied())
        .build()
        .unwrap()
}

fn includes(child: &str, c: &[&str], parent: &str, p: &[&str]) -> Fact {
    Fact::inclusion(child, c.iter().copied())
        .references(parent, p.iter().copied())
        .build()
        .unwrap()
}

/// The facts whose conjunction is the premise, or `None` when no fact kind expresses it.
fn facts_for(case: &str, premise: &str) -> Option<Vec<Fact>> {
    let one = |f: Fact| Some(vec![f]);
    match (case, premise) {
        (_, "fd_a_b") => one(fd("t", &["a"], &["b"])),
        (_, "fd_order_customer") => one(fd("events", &["order_id"], &["customer_id"])),
        (_, "unique_ab_null_safe") => one(unique("t", &["a", "b"], Matching::NullSafe)),
        (_, "unique_ab_nulls_distinct") => one(unique("t", &["a", "b"], Matching::Sql)),
        (_, "fk_child_ab_parent_ab") => one(includes("child", &["a", "b"], "parent", &["a", "b"])),
        (_, "child_ab_not_null") => Some(vec![not_null("child", "a"), not_null("child", "b")]),
        (_, "orders_cust_in_active_customers") => one(Fact::inclusion("orders", ["cust_id"])
            .references("customers", ["id"])
            .parent_filter(Predicate::eq(col("active"), lit(true)))
            .build()
            .unwrap()),
        (_, "orders_cust_in_all_customers" | "orders_cust_in_customers") => {
            one(includes("orders", &["cust_id"], "customers", &["id"]))
        }
        (_, "orders_cust_not_null") => one(not_null("orders", "cust_id")),
        (_, "customers_id_unique") => one(unique("customers", &["id"], Matching::NullSafe)),
        (_, "a_k_not_null") => one(not_null("a", "k")),
        (_, "a_k_in_b_k") => one(includes("a", &["k"], "b", &["k"])),
        (_, "b_k_in_a_k") => one(includes("b", &["k"], "a", &["k"])),
        (_, "a_k_unique") => one(unique("a", &["k"], Matching::NullSafe)),
        (_, "b_k_unique") => one(unique("b", &["k"], Matching::NullSafe)),
        (_, "a_in_spine") => one(includes("a", &["k"], "spine", &["k"])),
        (_, "b_in_spine") => one(includes("b", &["k"], "spine", &["k"])),
        (_, "customers_name_not_null") => one(not_null("customers", "name")),
        (_, "t_x_not_null") => one(not_null("t", "x")),
        _ => None,
    }
}

fn violated(case: &Case, instance: &str, facts: &[Fact]) -> bool {
    let instance = case.instances.iter().find(|i| i.id == instance).unwrap();
    let db = case.database(instance).unwrap();
    facts.iter().any(|f| {
        let sql = violation_sql(f, &CheckOptions::new()).unwrap().sql;
        !evaluate_sql(&sql, &db)
            .unwrap_or_else(|e| panic!("{e:?}\n{sql}"))
            .rows
            .is_empty()
    })
}

#[test]
fn generated_sql_agrees_with_every_fixture_instance() {
    let corpus = load_corpus();
    let (mut checked, mut unsupported) = (0, 0);
    for case in &corpus.cases {
        for premise in &case.premises {
            let Some(facts) = facts_for(&case.id, &premise.id) else {
                assert!(
                    matches!(
                        premise.kind,
                        PremiseKind::Disjointness | PremiseKind::Cardinality
                    ),
                    "premise {} of {} has no fact mapping and is not a kind facts cannot express",
                    premise.id,
                    case.id
                );
                unsupported += 1;
                continue;
            };
            for instance in &case.instances {
                let expect = instance.violates.contains(&premise.id);
                assert_eq!(
                    violated(case, &instance.id, &facts),
                    expect,
                    "case {} instance {} premise {}: generated SQL disagrees with the fixture",
                    case.id,
                    instance.id,
                    premise.id
                );
                checked += 1;
            }
        }
    }
    eprintln!("checked {checked} (premise, instance) pairs; {unsupported} premises unsupported");
    assert!(checked >= 60, "only {checked} pairs checked");
    assert!(unsupported >= 4);
}

/// Where the fixture's own violation query returns key columns that the generated query also
/// returns, the two must find the same violating keys.
#[test]
fn generated_sql_finds_the_same_violating_keys_as_the_fixture_queries() {
    let corpus = load_corpus();
    let mut compared = 0;
    for case in &corpus.cases {
        for premise in &case.premises {
            let Some(facts) = facts_for(&case.id, &premise.id) else {
                continue;
            };
            let [fact] = facts.as_slice() else { continue };
            let generated = violation_sql(fact, &CheckOptions::new()).unwrap();
            for instance in &case.instances {
                let db = case.database(instance).unwrap();
                let theirs = evaluate_sql(&premise.violation_sql, &db).unwrap();
                let ours = evaluate_sql(&generated.sql, &db).unwrap();
                // compare only on columns both queries return
                let shared: Vec<(usize, usize)> = theirs
                    .columns
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| {
                        generated
                            .columns
                            .iter()
                            .position(|g| g == c)
                            .map(|j| (i, j))
                    })
                    .collect();
                if shared.is_empty() || shared.len() != theirs.columns.len() {
                    continue;
                }
                let keys = |rows: &[Vec<Sv>], side: usize| -> BTreeSet<String> {
                    rows.iter()
                        .map(|r| {
                            let k: Vec<&Sv> = shared
                                .iter()
                                .map(|p| &r[if side == 0 { p.0 } else { p.1 }])
                                .collect();
                            format!("{k:?}")
                        })
                        .collect()
                };
                assert_eq!(
                    keys(&ours.rows, 1),
                    keys(&theirs.rows, 0),
                    "case {} instance {} premise {}",
                    case.id,
                    instance.id,
                    premise.id
                );
                compared += 1;
            }
        }
    }
    assert!(
        compared >= 15,
        "only {compared} key comparisons were possible"
    );
}

#[test]
fn facts_that_cannot_express_a_premise_return_a_reason() {
    // disjointness and cardinality have no fact kind; as a custom fact they are refused with a
    // reason, never approximated
    let fact = Fact::custom("acme/disjoint").build().unwrap();
    match violation_sql(&fact, &CheckOptions::new()) {
        Err(CheckError::Unsupported(Unsupported::CustomFact { kind })) => {
            assert_eq!(kind, "acme/disjoint")
        }
        other => panic!("expected an unsupported reason, got {other:?}"),
    }
}
