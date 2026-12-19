//! Admission policy, conversion exactness and prover use of the bridge.

use kumosql_contracts::{
    Authorization, CarryReason, Contract, ContractSet, ProverBridge, ProverFact, Support, Target,
};
use kumosql_facts::{
    col, lit, AdmissionContext, Fact, Matching, Observation, Population, Predicate,
    SelectionPolicy, Status, Timestamp,
};
use kumosql_prover::{prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema};

const NOW: i64 = 1_700_000_600;

fn ctx() -> AdmissionContext {
    AdmissionContext::new().at(Timestamp::from_unix_seconds(NOW))
}

fn bridge(set: &ContractSet, policy: SelectionPolicy) -> ProverBridge {
    ProverBridge::build(set.graph(), set.evidence(), policy, &ctx())
}

fn not_null(rel: &str, column: &str) -> Fact {
    Fact::not_null(rel, column).build().unwrap()
}

fn unique(rel: &str, columns: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(columns.iter().copied())
        .build()
        .unwrap()
}

fn inclusion() -> Fact {
    Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .build()
        .unwrap()
}

fn proven(left: &str, right: &str, schema: &ProverSchema) -> bool {
    let options = ProveOptions {
        schema: Some(schema.clone()),
        counterexamples: false,
        ..ProveOptions::default()
    };
    prove_equivalent(left, right, &options).status == EquivalenceStatus::Proven
}

const LEFT_JOIN: &str =
    "SELECT o.id, c.name FROM orders o LEFT JOIN customers c ON o.customer_id = c.id";
const INNER_JOIN: &str =
    "SELECT o.id, c.name FROM orders o JOIN customers c ON o.customer_id = c.id";
const DROPPED_JOIN: &str = "SELECT o.id FROM orders o JOIN customers c ON o.customer_id = c.id";
const NO_JOIN: &str = "SELECT id FROM orders";

/// The caller vouches for every passing check recorded in the set, as of now.
fn trusting_observations() -> Authorization {
    Authorization::none().trust_observations(Target::all(), Timestamp::from_unix_seconds(NOW))
}

fn declared(facts: impl IntoIterator<Item = Fact>) -> ContractSet {
    let mut set = ContractSet::named("test");
    for f in facts {
        set.add(Contract::declared(f)).unwrap();
    }
    set
}

#[test]
fn supported_facts_become_exactly_their_schema_counterparts() {
    // table names are case sensitive and must be spelled one way; column names are lowered
    let set = declared([
        not_null("sales.orders", "Customer_ID"),
        unique("sales.orders", &["Order_ID", "tenant"]),
        Fact::inclusion("sales.orders", ["tenant", "Customer_ID"])
            .references("sales.customers", ["tenant", "id"])
            .build()
            .unwrap(),
    ]);
    let b = bridge(&set, SelectionPolicy::contractual());
    assert_eq!(b.converted().len(), 3);
    assert!(b.carried().is_empty() && b.excluded().is_empty());
    let (schema, report) = b.to_schema();
    assert!(report.unresolved.is_empty());
    let orders = schema.table("sales.orders").unwrap();
    assert_eq!(orders.not_null, vec!["customer_id"]);
    assert_eq!(orders.unique_keys, vec![vec!["order_id", "tenant"]]);
    let fk = &orders.foreign_keys[0];
    assert_eq!(fk.columns, vec!["customer_id", "tenant"]);
    assert_eq!(fk.parent_columns, vec!["id", "tenant"]);
    assert_eq!(fk.parent, "sales.customers");
    // the parent got no key and no NOT NULL from the inclusion
    let customers = schema.table("sales.customers").unwrap();
    assert!(customers.unique_keys.is_empty() && customers.not_null.is_empty());
}

#[test]
fn only_what_the_policy_admits_reaches_the_prover() {
    let pk = unique("orders", &["id"]);
    let mut set = ContractSet::named("t");
    // declared: only a contractual policy believes it
    set.add(Contract::declared(not_null("orders", "customer_id")).label("declared"))
        .unwrap();
    // verified by a passing check of exactly this fact
    set.add(
        Contract::declared(pk.clone()).label("verified").observed(
            Observation::passed(pk.id(), Timestamp::from_unix_seconds(NOW - 60))
                .with_population(Population::NonEmpty),
        ),
    )
    .unwrap();
    // a suggestion
    set.add(Contract::hypothesis(not_null("orders", "amount")).label("suggested"))
        .unwrap();
    // refuted by a failing check
    let failing = not_null("orders", "status");
    set.add(
        Contract::declared(failing.clone())
            .label("failing")
            .observed(Observation::failed(
                failing.id(),
                Timestamp::from_unix_seconds(NOW - 60),
            )),
    )
    .unwrap();
    // switched off, and expired
    set.add(
        Contract::declared(not_null("orders", "region"))
            .label("off")
            .disabled(),
    )
    .unwrap();
    set.add(
        Contract::declared(not_null("orders", "country"))
            .label("old")
            .expiring_at(Timestamp::from_unix_seconds(NOW - 1)),
    )
    .unwrap();

    // a manifest's own "passed" is a claim; the caller vouches for the check of `verified`
    set.authorize(
        Authorization::none()
            .trust_observations(Target::label("verified"), Timestamp::from_unix_seconds(NOW)),
    )
    .unwrap();
    let strict = bridge(&set, SelectionPolicy::strict());
    let only: Vec<_> = strict
        .converted()
        .iter()
        .map(|c| c.target.clone())
        .collect();
    assert_eq!(
        only,
        vec![ProverFact::UniqueKey {
            table: "orders".into(),
            columns: vec!["id".into()]
        }],
        "strict: only the verified fact"
    );
    assert_eq!(strict.converted()[0].support, Support::Verified);
    assert!(strict.converted()[0].unconditional());
    assert_eq!(strict.excluded().len(), 5);

    let contractual = bridge(&set, SelectionPolicy::contractual());
    let targets: Vec<String> = contractual
        .converted()
        .iter()
        .map(|c| format!("{:?}", c.target))
        .collect();
    assert_eq!(
        targets.len(),
        2,
        "declared + verified, nothing else: {targets:?}"
    );
    let excluded: Vec<&str> = contractual
        .excluded()
        .iter()
        .flat_map(|e| e.reasons.iter().map(|r| r.code.as_str()))
        .collect();
    for code in ["hypothesis", "failed_check", "disabled", "expired"] {
        assert!(excluded.contains(&code), "{code} in {excluded:?}");
    }
    // the declared fact is admitted conditionally, and the note says so
    let (mut schema, _) = (ProverSchema::new(), ());
    let applied = contractual.apply(&mut schema);
    let notes = contractual.notes(&applied);
    assert_eq!(notes.assumptions.len(), 1, "{notes:?}");
    assert!(
        notes.assumptions[0].contains("is assumed, not established (unverified)"),
        "{notes:?}"
    );
    assert!(
        notes.exclusions.iter().any(|l| l.contains("hypothesis")),
        "{notes:?}"
    );
    assert!(!schema
        .table("orders")
        .unwrap()
        .not_null
        .contains(&"amount".to_string()));

    // exploratory is the only policy that lets a suggestion in, and it never authorizes
    let exploratory = bridge(&set, SelectionPolicy::exploratory());
    assert!(exploratory
        .converted()
        .iter()
        .any(|c| matches!(&c.target, ProverFact::NotNull { column, .. } if column == "amount")));
    assert!(!exploratory
        .converted()
        .iter()
        .any(|c| matches!(&c.target, ProverFact::NotNull { column, .. } if column == "status")));
    // ... for inspection only: nothing is written, and each fact is reported as not applied
    let mut schema = ProverSchema::new();
    let applied = exploratory.apply(&mut schema);
    assert!(schema.is_empty(), "{schema:?}");
    assert!(applied.applied.is_empty());
    assert_eq!(applied.unresolved.len(), exploratory.converted().len());
    let notes = exploratory.notes(&applied);
    assert!(notes.assumptions.is_empty(), "{notes:?}");
    assert!(notes
        .exclusions
        .iter()
        .any(|l| l.contains("exploratory policy never authorizes")));
    assert!(exploratory
        .converted()
        .iter()
        .all(|c| !exploratory.admission().authorizes(&c.fact)));
}

#[test]
fn a_check_of_another_scope_or_snapshot_does_not_verify() {
    let whole = unique("orders", &["id"]);
    let scoped = Fact::unique("orders")
        .columns(["id"])
        .filter(Predicate::eq(col("status"), lit("open")))
        .build()
        .unwrap();
    let mut set = ContractSet::named("t");
    // the passing check covered only the open orders; the claim is about all of them
    set.add(
        Contract::declared(whole.clone()).observed(
            Observation::passed(scoped.id(), Timestamp::from_unix_seconds(NOW - 5))
                .with_population(Population::NonEmpty),
        ),
    )
    .unwrap();
    set.authorize(trusting_observations()).unwrap();
    let strict = bridge(&set, SelectionPolicy::strict());
    assert!(strict.converted().is_empty());
    let why = strict.excluded()[0].summary();
    assert!(why.contains("mismatched_check"), "{why}");
    // a check on a different snapshot does not speak for the context's snapshot
    let mut other = ContractSet::named("t");
    other
        .add(
            Contract::declared(whole.clone()).observed(
                Observation::passed(whole.id(), Timestamp::from_unix_seconds(NOW - 5))
                    .on_snapshot("snap-old")
                    .with_population(Population::NonEmpty),
            ),
        )
        .unwrap();
    other.authorize(trusting_observations()).unwrap();
    let b = ProverBridge::build(
        other.graph(),
        other.evidence(),
        SelectionPolicy::snapshot(),
        &ctx().on_snapshot("snap-new"),
    );
    assert!(b.converted().is_empty(), "{:?}", b.excluded());
    let same = ProverBridge::build(
        other.graph(),
        other.evidence(),
        SelectionPolicy::snapshot(),
        &ctx().on_snapshot("snap-old"),
    );
    assert_eq!(same.converted().len(), 1);
    // an empty population is no verification
    let mut vacuous = ContractSet::named("t");
    vacuous
        .add(
            Contract::declared(whole.clone()).observed(
                Observation::passed(whole.id(), Timestamp::from_unix_seconds(NOW - 5))
                    .with_population(Population::Empty),
            ),
        )
        .unwrap();
    vacuous.authorize(trusting_observations()).unwrap();
    assert!(bridge(&vacuous, SelectionPolicy::strict())
        .converted()
        .is_empty());
}

#[test]
fn scoped_facts_are_carried_never_widened() {
    let open = Predicate::eq(col("status"), lit("open"));
    let set = declared([
        // unique among open orders only: a scoped key, never a key of the table
        Fact::unique("orders")
            .columns(["id"])
            .filter(open.clone())
            .build()
            .unwrap(),
        Fact::not_null("orders", "customer_id")
            .filter(open.clone())
            .build()
            .unwrap(),
        // the child side is filtered: only open orders have a customer
        Fact::inclusion("orders", ["customer_id"])
            .references("customers", ["id"])
            .child_filter(open.clone())
            .build()
            .unwrap(),
        // the parent side is filtered: only active customers
        Fact::inclusion("orders", ["customer_id"])
            .references("customers", ["id"])
            .parent_filter(Predicate::eq(col("active"), lit(true)))
            .build()
            .unwrap(),
        // SQL-matching uniqueness lets NULL keys repeat
        Fact::unique("orders")
            .columns(["order_ref"])
            .matching(Matching::Sql)
            .build()
            .unwrap(),
        // a scope with no exact SQL text (a control character in a literal) stays a carried fact
        Fact::functional_dependency("customers", ["id"], ["name"])
            .filter(Predicate::eq(col("region"), lit("a\u{1}b")))
            .build()
            .unwrap(),
        // a column name the prover does not read (a backtick) cannot become a row condition
        Fact::row_predicate("orders", Predicate::ge(col("am`ount"), lit(0)))
            .build()
            .unwrap(),
        Fact::custom("acme/x").build().unwrap(),
    ]);
    let b = bridge(&set, SelectionPolicy::contractual());
    assert_eq!(b.converted().len(), 1, "{:?}", b.converted());
    assert_eq!(
        b.converted()[0].target,
        ProverFact::ScopedUniqueKey {
            table: "orders".into(),
            columns: vec!["id".into()],
            scope: vec!["`status` = 'open'".into()],
            null_safe: true,
        }
    );
    assert_eq!(b.carried().len(), 7);
    let reasons: Vec<CarryReason> = b.carried().iter().map(|c| c.reason).collect();
    assert_eq!(
        reasons
            .iter()
            .filter(|r| **r == CarryReason::Scoped)
            .count(),
        3
    );
    for r in [
        CarryReason::SqlMatchingUnique,
        CarryReason::FunctionalDependency,
        CarryReason::RowPredicate,
        CarryReason::Custom,
    ] {
        assert!(reasons.contains(&r), "{r:?}");
    }
    // carried facts stay admitted facts, with their conditions, for later rules
    assert!(b.carried().iter().all(|c| !c.conditions.is_empty()));
    let (schema, _) = b.to_schema();
    assert_eq!(
        schema.tables.len(),
        1,
        "only the scoped key was written: {schema:?}"
    );
    let orders = schema.table("orders").unwrap();
    assert!(orders.unique_keys.is_empty() && orders.not_null.is_empty());
    assert_eq!(orders.scoped_unique_keys.len(), 1);
    let notes = b.notes(&b.apply(&mut ProverSchema::new()));
    assert_eq!(notes.exclusions.len(), 7);
    assert!(notes
        .exclusions
        .iter()
        .any(|l| l.contains("limited to some rows")));
}

fn join_types(mut schema: ProverSchema) -> ProverSchema {
    schema.add_table(
        "orders",
        kumosql_prover::TableSchema::new(["id", "customer_id"])
            .with_types([("customer_id", "INT64")]),
    );
    schema.add_table(
        "customers",
        kumosql_prover::TableSchema::new(["id", "name"]).with_types([("id", "INT64")]),
    );
    schema
}

#[test]
fn contracts_alone_do_not_establish_the_join_comparison_domain() {
    let set = declared([
        inclusion(),
        not_null("orders", "customer_id"),
        unique("customers", &["id"]),
    ]);
    let (mut schema, _) = bridge(&set, SelectionPolicy::contractual()).to_schema();
    schema.add_table(
        "orders",
        kumosql_prover::TableSchema::new(["id", "customer_id"]),
    );
    schema.add_table(
        "customers",
        kumosql_prover::TableSchema::new(["id", "name"]),
    );
    assert!(!proven(LEFT_JOIN, INNER_JOIN, &schema));
    assert!(!proven(DROPPED_JOIN, NO_JOIN, &schema));
}

#[test]
fn a_foreign_key_alone_does_not_change_a_left_join() {
    // FK without the NOT NULL it needs: the LEFT JOIN stays
    let set = declared([inclusion()]);
    let (schema, _) = bridge(&set, SelectionPolicy::contractual()).to_schema();
    let schema = join_types(schema);
    assert!(!proven(LEFT_JOIN, INNER_JOIN, &schema));
    // with NOT NULL on the referencing column every order has a customer row
    let set = declared([inclusion(), not_null("orders", "customer_id")]);
    let (schema, _) = bridge(&set, SelectionPolicy::contractual()).to_schema();
    let schema = join_types(schema);
    assert!(proven(LEFT_JOIN, INNER_JOIN, &schema));
    // and the same proof is lost under a policy that does not admit a bare declaration
    let (schema, _) = bridge(&set, SelectionPolicy::strict()).to_schema();
    let schema = join_types(schema);
    assert!(!proven(LEFT_JOIN, INNER_JOIN, &schema));
}

#[test]
fn a_nonunique_parent_is_not_promoted_to_a_key() {
    // inclusion into a parent that is not unique: LEFT -> INNER holds (a match exists), but the
    // join cannot be dropped, because that needs the parent to be unique, which nothing says
    let set = declared([inclusion(), not_null("orders", "customer_id")]);
    let (schema, _) = bridge(&set, SelectionPolicy::contractual()).to_schema();
    let schema = join_types(schema);
    assert!(proven(LEFT_JOIN, INNER_JOIN, &schema));
    assert!(!proven(DROPPED_JOIN, NO_JOIN, &schema));
    assert!(schema.table("customers").unwrap().unique_keys.is_empty());
    // add the separate, admitted uniqueness of the parent and the join goes
    let set = declared([
        inclusion(),
        not_null("orders", "customer_id"),
        unique("customers", &["id"]),
    ]);
    let (schema, _) = bridge(&set, SelectionPolicy::contractual()).to_schema();
    let schema = join_types(schema);
    assert!(proven(DROPPED_JOIN, NO_JOIN, &schema));
}

#[test]
fn a_filtered_inclusion_is_not_promoted_to_a_foreign_key() {
    let active = Predicate::eq(col("active"), lit(true));
    let filtered_parent = Fact::inclusion("orders", ["customer_id"])
        .references("customers", ["id"])
        .parent_filter(active)
        .build()
        .unwrap();
    let set = declared([
        filtered_parent,
        not_null("orders", "customer_id"),
        unique("customers", &["id"]),
    ]);
    let b = bridge(&set, SelectionPolicy::contractual());
    let (schema, _) = b.to_schema();
    let schema = join_types(schema);
    assert!(schema.table("orders").unwrap().foreign_keys.is_empty());
    assert!(!proven(LEFT_JOIN, INNER_JOIN, &schema));
    assert!(!proven(DROPPED_JOIN, NO_JOIN, &schema));
    assert_eq!(b.carried().len(), 1);
    assert_eq!(b.carried()[0].reason, CarryReason::Scoped);
}

#[test]
fn standalone_prover_use_is_unchanged_without_contracts() {
    let schema = ProverSchema::new();
    assert!(!proven(LEFT_JOIN, INNER_JOIN, &schema));
    let empty = ContractSet::new();
    let b = bridge(&empty, SelectionPolicy::strict());
    let (schema, report) = b.to_schema();
    assert!(schema.is_empty() && report.applied.is_empty());
    assert!(b.notes(&report).assumptions.is_empty());
}

#[test]
fn table_names_resolve_the_way_the_prover_resolves_them() {
    let set = declared([not_null("sales.orders", "customer_id")]);
    let b = bridge(&set, SelectionPolicy::contractual());
    // one table has the contract's name as a suffix: it is that table
    let mut schema = ProverSchema::new();
    schema.add_table(
        "proj.sales.orders",
        kumosql_prover::TableSchema::new(["customer_id"]),
    );
    let report = b.apply(&mut schema);
    assert_eq!(report.applied.len(), 1);
    assert_eq!(schema.tables.len(), 1);
    assert!(schema
        .table("proj.sales.orders")
        .unwrap()
        .is_not_null("customer_id"));
    // applying twice changes nothing
    let before = schema.clone();
    b.apply(&mut schema);
    assert_eq!(schema, before);
    // two tables fit: not guessed
    let mut schema = ProverSchema::new();
    schema.add_table(
        "a.sales.orders",
        kumosql_prover::TableSchema::new(["customer_id"]),
    );
    schema.add_table(
        "b.sales.orders",
        kumosql_prover::TableSchema::new(["customer_id"]),
    );
    let report = b.apply(&mut schema);
    assert!(report.applied.is_empty());
    assert_eq!(report.unresolved.len(), 1);
    assert!(report.unresolved[0].reason.contains("fits 2 tables"));
    assert!(schema.tables.values().all(|t| t.not_null.is_empty()));
    let notes = b.notes(&report);
    assert!(notes
        .exclusions
        .iter()
        .any(|l| l.contains("was not applied")));
}

#[test]
fn contradictory_contracts_are_withheld_not_proved_from() {
    let set = declared([
        Fact::row_predicate("orders", Predicate::gt(col("amount"), lit(5)))
            .build()
            .unwrap(),
        Fact::row_predicate("orders", Predicate::lt(col("amount"), lit(3)))
            .build()
            .unwrap(),
        not_null("orders", "id"),
    ]);
    let nonempty = AdmissionContext::new()
        .at(Timestamp::from_unix_seconds(NOW))
        .with_nonempty(kumosql_facts::Scope::all("orders"));
    let b = ProverBridge::build(
        set.graph(),
        set.evidence(),
        SelectionPolicy::contractual(),
        &nonempty,
    );
    let withheld = b
        .excluded()
        .iter()
        .filter(|e| e.status == Status::Withheld)
        .count();
    assert_eq!(withheld, 2, "{:?}", b.excluded());
    // the unrelated fact is still usable
    assert_eq!(b.converted().len(), 1);
}

#[test]
fn explanations_come_from_the_admission_report() {
    let set = declared([unique("orders", &["id"])]);
    let b = bridge(&set, SelectionPolicy::contractual());
    let id = set.contracts()[0].fact.id();
    let text = b.admission().explain(set.graph(), &id).unwrap().render();
    assert!(text.contains("test#0"), "{text}");
}

fn dependency_set(fact: Fact) -> ContractSet {
    declared([fact])
}

#[test]
fn a_functional_dependency_converts_with_its_scope_and_matching() {
    let set = dependency_set(
        Fact::functional_dependency("Sales.Orders", ["Order_ID"], ["Customer_ID"])
            .filter(
                Predicate::eq(col("status"), lit("it's \"x\""))
                    .and(Predicate::is_null(col("deleted_at")))
                    .and(Predicate::in_list(col("kind"), [1, 2])),
            )
            .determinant_matching(Matching::Sql)
            .build()
            .unwrap(),
    );
    let b = bridge(&set, SelectionPolicy::contractual());
    assert!(b.carried().is_empty(), "{:?}", b.carried());
    let ProverFact::FunctionalDependency {
        table,
        determinant,
        dependent,
        scope,
        null_safe,
    } = &b.converted()[0].target
    else {
        panic!("{:?}", b.converted());
    };
    // the table keeps its letter case (dataset and table names are case sensitive)
    assert_eq!(table, "Sales.Orders");
    assert_eq!(determinant, &["order_id"]);
    assert_eq!(dependent, &["customer_id"]);
    assert!(!null_safe);
    // the facts crate keeps conjuncts in its own canonical order
    let mut scope = scope.clone();
    scope.sort();
    assert_eq!(
        scope,
        &[
            "`deleted_at` IS NULL".to_string(),
            "`kind` IN (1, 2)".to_string(),
            "`status` = 'it\\'s \"x\"'".to_string(),
        ]
    );
    let (schema, report) = b.to_schema();
    assert!(report.unresolved.is_empty());
    assert!(schema.table("sales.orders").is_none());
    let fd = &schema.tables["Sales.Orders"].functional_dependencies[0];
    assert_eq!(fd.scope.len(), 3);
    assert_eq!(
        fd.determinant_matching,
        kumosql_prover::DeterminantMatching::Sql
    );
    // writing it twice changes nothing
    let mut again = schema.clone();
    b.apply(&mut again);
    assert_eq!(again, schema);
}

#[test]
fn an_admitted_dependency_drives_the_group_by_proof_and_is_listed() {
    let fd = Fact::functional_dependency("t", ["a"], ["b"])
        .build()
        .unwrap();
    let b = bridge(&dependency_set(fd), SelectionPolicy::contractual());
    let (mut schema, _) = b.to_schema();
    schema.add_table("t", kumosql_prover::TableSchema::new(["a", "b"]));
    let left = "SELECT a, b FROM t GROUP BY a, b";
    let right = "SELECT a, MAX(b) AS b FROM t GROUP BY a";
    let options = ProveOptions {
        schema: Some(schema),
        counterexamples: false,
        ..ProveOptions::default()
    };
    let proof = prove_equivalent(left, right, &options);
    assert_eq!(proof.status, EquivalenceStatus::Proven, "{}", proof.reason);
    assert!(
        proof
            .assumptions
            .iter()
            .any(|a| a.contains("(a) -> (b) in t")),
        "{:?}",
        proof.assumptions
    );
    // a hypothesis is not admitted, so nothing licenses the rewrite
    let mut set = ContractSet::named("test");
    set.add(Contract::hypothesis(
        Fact::functional_dependency("t", ["a"], ["b"])
            .build()
            .unwrap(),
    ))
    .unwrap();
    let (mut schema, _) = bridge(&set, SelectionPolicy::contractual()).to_schema();
    schema.add_table("t", kumosql_prover::TableSchema::new(["a", "b"]));
    assert!(!proven(left, right, &schema));
}

#[test]
fn a_scoped_dependency_licenses_only_queries_with_the_same_filter() {
    let fd = Fact::functional_dependency("t", ["a"], ["b"])
        .filter(Predicate::eq(col("c"), lit(1)))
        .build()
        .unwrap();
    let (mut schema, _) = bridge(&dependency_set(fd), SelectionPolicy::contractual()).to_schema();
    schema.add_table("t", kumosql_prover::TableSchema::new(["a", "b", "c"]));
    assert!(proven(
        "SELECT a, b FROM t WHERE c = 1 GROUP BY a, b",
        "SELECT a, MAX(b) AS b FROM t WHERE c = 1 GROUP BY a",
        &schema
    ));
    assert!(!proven(
        "SELECT a, b FROM t GROUP BY a, b",
        "SELECT a, MAX(b) AS b FROM t GROUP BY a",
        &schema
    ));
}

// ------------------------------------------------------------------ row conditions (#64)

mod row_conditions {
    use super::*;
    use kumosql_prover::{prove_equivalent_smt, SmtOptions, SmtStatus};

    fn proves(schema: &ProverSchema, a: &str, b: &str) -> kumosql_prover::SmtEquivalenceResult {
        let opts = SmtOptions {
            schema: Some(schema),
            counterexamples: false,
            conditional: false,
            ..SmtOptions::default()
        };
        prove_equivalent_smt(a, b, &opts)
    }

    fn paid_has_paid_at() -> Fact {
        Fact::row_predicate("orders", Predicate::is_not_null(col("paid_at")))
            .filter(Predicate::eq(col("status"), lit("paid")))
            .build()
            .unwrap()
    }

    const ABSORBED: &str = "SELECT id FROM orders WHERE status = 'paid' AND paid_at IS NOT NULL";
    const PLAIN: &str = "SELECT id FROM orders WHERE status = 'paid'";

    #[test]
    fn an_admitted_row_predicate_reaches_the_prover_with_its_scope_and_reading() {
        let set = declared([paid_has_paid_at()]);
        let b = bridge(&set, SelectionPolicy::contractual());
        assert!(b.carried().is_empty(), "{:?}", b.carried());
        assert_eq!(b.converted().len(), 1);
        let (schema, report) = b.to_schema();
        assert_eq!(report.applied.len(), 1);
        let c = &schema.tables["orders"].row_conditions[0];
        assert_eq!(c.scope.as_deref(), Some("(`status` = 'paid')"));
        assert!(c.predicate.contains("paid_at"), "{}", c.predicate);
        assert!(!c.unknown_permitted);
        // the proof lists the condition (and the contract's own assumption is in the notes)
        let r = proves(&schema, ABSORBED, PLAIN);
        assert_eq!(r.status, SmtStatus::Proven, "{:?}", r.diagnostics);
        assert!(r.assumptions.iter().any(|a| a.contains("row condition")));
        assert!(!b.notes(&report).assumptions.is_empty());
    }

    #[test]
    fn without_the_contract_nothing_is_proven() {
        let mut empty = ProverSchema::new();
        empty.add_table(
            "orders",
            kumosql_prover::TableSchema::new(["id", "status", "paid_at"]),
        );
        assert_ne!(proves(&empty, ABSORBED, PLAIN).status, SmtStatus::Proven);
    }

    #[test]
    fn a_disabled_or_hypothetical_contract_gives_the_prover_nothing() {
        let mut set = ContractSet::named("t");
        set.add(Contract::declared(paid_has_paid_at()).disabled())
            .unwrap();
        let b = bridge(&set, SelectionPolicy::contractual());
        assert!(b.converted().is_empty());
        assert_ne!(
            proves(&b.to_schema().0, ABSORBED, PLAIN).status,
            SmtStatus::Proven
        );
        let mut set = ContractSet::named("t");
        set.add(Contract::hypothesis(paid_has_paid_at())).unwrap();
        let b = bridge(&set, SelectionPolicy::contractual());
        assert!(b.converted().is_empty());
        assert_ne!(
            proves(&b.to_schema().0, ABSORBED, PLAIN).status,
            SmtStatus::Proven
        );
    }

    #[test]
    fn a_check_that_permits_unknown_stays_a_check_that_permits_unknown() {
        let fact = Fact::row_predicate("orders", Predicate::ge(col("amount"), lit(0)))
            .unknown_permitted()
            .build()
            .unwrap();
        let b = bridge(&declared([fact]), SelectionPolicy::contractual());
        let (schema, _) = b.to_schema();
        assert!(schema.tables["orders"].row_conditions[0].unknown_permitted);
        // NULL amounts still pass the check: the filter is not removed
        assert_ne!(
            proves(
                &schema,
                "SELECT id FROM orders WHERE amount >= 0",
                "SELECT id FROM orders"
            )
            .status,
            SmtStatus::Proven
        );
        assert_eq!(
            proves(
                &schema,
                "SELECT id FROM orders WHERE amount < 0",
                "SELECT id FROM orders WHERE FALSE"
            )
            .status,
            SmtStatus::Proven
        );
    }

    #[test]
    fn string_literals_survive_the_conversion() {
        let fact = Fact::row_predicate("orders", Predicate::eq(col("note"), lit("it's a \\ path")))
            .build()
            .unwrap();
        let b = bridge(&declared([fact]), SelectionPolicy::contractual());
        assert_eq!(b.converted().len(), 1, "{:?}", b.carried());
        let c = &b.to_schema().0.tables["orders"].row_conditions[0];
        // quote and backslash are escaped in the SQL text, and the prover accepts it
        assert!(
            c.predicate.contains("it\\'s a \\\\ path"),
            "{}",
            c.predicate
        );
        assert!(kumosql_prover::RowCondition::new("c", None, &c.predicate).is_ok());
    }
}
