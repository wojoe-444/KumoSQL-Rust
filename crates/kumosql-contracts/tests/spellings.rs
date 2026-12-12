//! Table and column spellings in the bridge: no cross-project or letter-case conflation, and no
//! way around a failed check by respelling the table or column it is about.

use kumosql_contracts::{Contract, ContractSet, ProverBridge};
use kumosql_facts::{AdmissionContext, Fact, Observation, SelectionPolicy, Status, Timestamp};
use kumosql_prover::{ProverSchema, TableSchema};

const NOW: i64 = 1_700_000_600;

fn ctx() -> AdmissionContext {
    AdmissionContext::new().at(Timestamp::from_unix_seconds(NOW))
}

fn contractual(set: &ContractSet) -> ProverBridge {
    ProverBridge::build(
        set.graph(),
        set.evidence(),
        SelectionPolicy::contractual(),
        &ctx(),
    )
}

fn unique(rel: &str, columns: &[&str]) -> Fact {
    Fact::unique(rel)
        .columns(columns.iter().copied())
        .build()
        .unwrap()
}

fn not_null(rel: &str, column: &str) -> Fact {
    Fact::not_null(rel, column).build().unwrap()
}

fn declared(set: &mut ContractSet, fact: Fact) {
    set.add(Contract::declared(fact)).unwrap();
}

fn failed(set: &mut ContractSet, fact: Fact) {
    let id = fact.id();
    set.add(Contract::declared(fact).observed(Observation::failed(
        id,
        Timestamp::from_unix_seconds(NOW - 60),
    )))
    .unwrap();
}

fn no_facts(schema: &ProverSchema) -> bool {
    schema.notes().is_empty()
}

#[test]
fn a_project_qualified_name_is_never_written_to_a_less_qualified_table() {
    let mut set = ContractSet::named("t");
    declared(&mut set, not_null("p1.sales.orders", "id"));
    let b = contractual(&set);
    let mut schema = ProverSchema::new();
    schema.add_table("sales.orders", TableSchema::new(["id"]));
    let before = schema.clone();
    let report = b.apply(&mut schema);
    assert!(report.applied.is_empty(), "{report:?}");
    assert_eq!(report.unresolved.len(), 1);
    assert!(
        report.unresolved[0]
            .reason
            .contains("name the schema's table in full"),
        "{}",
        report.unresolved[0].reason
    );
    assert_eq!(schema, before);
}

#[test]
fn two_projects_stay_two_tables() {
    let mut set = ContractSet::named("t");
    declared(&mut set, unique("p1.sales.orders", &["id"]));
    declared(&mut set, not_null("p2.sales.orders", "id"));
    let b = contractual(&set);
    let (schema, report) = b.to_schema();
    assert_eq!(report.applied.len(), 2, "{report:?}");
    let p1 = schema.tables.get("p1.sales.orders").unwrap();
    let p2 = schema.tables.get("p2.sales.orders").unwrap();
    assert_eq!(p1.unique_keys.len(), 1);
    assert!(p1.not_null.is_empty());
    assert!(p2.unique_keys.is_empty());
    assert_eq!(p2.not_null, vec!["id".to_owned()]);
    // an unqualified name that both projects qualify is not guessed
    let mut both = ContractSet::named("t");
    declared(&mut both, not_null("p1.sales.orders", "id"));
    declared(&mut both, not_null("p2.sales.orders", "id"));
    declared(&mut both, unique("sales.orders", &["id"]));
    let report = contractual(&both).to_schema().1;
    let why: Vec<&str> = report
        .unresolved
        .iter()
        .map(|u| u.reason.as_str())
        .collect();
    assert!(why.iter().any(|r| r.contains("fits 2 tables")), "{why:?}");
}

#[test]
fn a_failed_check_under_a_more_qualified_name_is_not_bypassed() {
    let mut set = ContractSet::named("t");
    failed(&mut set, unique("p.sales.orders", &["id"]));
    declared(&mut set, unique("sales.orders", &["id"]));
    let b = contractual(&set);
    for schema in [
        ProverSchema::new(),
        ProverSchema::new().with_table("p.sales.orders", TableSchema::new(["id"])),
    ] {
        let mut schema = schema;
        let report = b.apply(&mut schema);
        assert!(report.applied.is_empty(), "{report:?}");
        assert!(stopped(
            &b,
            &report,
            "unique sales.orders (id) [null_safe matching]"
        ));
        assert!(no_facts(&schema));
    }
    let mut both = ContractSet::named("t");
    declared(&mut both, not_null("p.sales.orders", "id"));
    declared(&mut both, unique("sales.orders", &["id"]));
    let report = contractual(&both).to_schema().1;
    assert!(report.applied.is_empty(), "{report:?}");
    assert!(report
        .unresolved
        .iter()
        .all(|u| u.reason.contains("2 spellings")));
}

#[test]
fn a_failed_check_under_another_letter_case_is_not_bypassed() {
    let mut set = ContractSet::named("t");
    failed(&mut set, unique("sales.Orders", &["id"]));
    declared(&mut set, unique("sales.orders", &["id"]));
    let b = contractual(&set);
    let (schema, report) = b.to_schema();
    assert!(report.applied.is_empty(), "{report:?}");
    assert!(stopped(
        &b,
        &report,
        "unique sales.orders (id) [null_safe matching]"
    ));
    assert!(no_facts(&schema));
    // the bridge alone: two admitted spellings of one table are not written either
    let mut both = ContractSet::named("t");
    declared(&mut both, not_null("sales.Orders", "id"));
    declared(&mut both, unique("sales.orders", &["id"]));
    let b = contractual(&both);
    assert_eq!(b.converted().len(), 2);
    let (schema, report) = b.to_schema();
    assert!(report.applied.is_empty(), "{report:?}");
    assert!(
        report
            .unresolved
            .iter()
            .all(|u| u.reason.contains("letter case")),
        "{report:?}"
    );
    assert!(no_facts(&schema));
    let notes = b.notes(&report);
    assert!(notes
        .exclusions
        .iter()
        .any(|l| l.contains("was not applied")));
}

/// The respelled fact is stopped by admission or by the bridge; either way it is not written.
fn stopped(b: &ProverBridge, report: &kumosql_contracts::ApplyReport, description: &str) -> bool {
    b.excluded().iter().any(|e| e.description == description)
        || report
            .unresolved
            .iter()
            .any(|u| u.description == description)
}

#[test]
fn a_failed_check_of_a_respelled_column_is_not_bypassed() {
    let mut set = ContractSet::named("t");
    failed(&mut set, unique("sales.orders", &["ID"]));
    declared(&mut set, unique("sales.orders", &["id"]));
    // a fact on another column of the same table is unaffected
    declared(&mut set, not_null("sales.orders", "amount"));
    let b = contractual(&set);
    let (schema, report) = b.to_schema();
    assert!(stopped(
        &b,
        &report,
        "unique sales.orders (id) [null_safe matching]"
    ));
    assert_eq!(report.applied.len(), 1, "{report:?}");
    let orders = schema.tables.get("sales.orders").unwrap();
    assert!(orders.unique_keys.is_empty());
    assert_eq!(orders.not_null, vec!["amount".to_owned()]);
}

#[test]
fn one_column_in_two_spellings_is_not_written() {
    // both admitted: the schema would read them as one column, admission as two, so a check
    // refuting one spelling would never reach the other
    let mut set = ContractSet::named("t");
    declared(&mut set, not_null("sales.orders", "ID"));
    declared(&mut set, unique("sales.orders", &["id"]));
    declared(&mut set, not_null("sales.orders", "amount"));
    let b = contractual(&set);
    assert_eq!(b.converted().len(), 3);
    let (schema, report) = b.to_schema();
    assert_eq!(report.applied.len(), 1, "{report:?}");
    assert_eq!(report.unresolved.len(), 2);
    assert!(report
        .unresolved
        .iter()
        .all(|u| u.reason.contains("`ID`, `id`")));
    let orders = schema.tables.get("sales.orders").unwrap();
    assert!(orders.unique_keys.is_empty());
    assert_eq!(orders.not_null, vec!["amount".to_owned()]);
}

#[test]
fn a_schema_table_that_matches_only_ignoring_case_is_not_taken() {
    let mut set = ContractSet::named("t");
    declared(&mut set, not_null("sales.orders", "id"));
    let b = contractual(&set);
    let mut schema = ProverSchema::new();
    // a case-preserving key, as a schema may hold
    schema
        .tables
        .insert("proj.Sales.Orders".to_owned(), TableSchema::new(["id"]));
    let before = schema.clone();
    let report = b.apply(&mut schema);
    assert!(report.applied.is_empty(), "{report:?}");
    assert!(report.unresolved[0].reason.contains("letter case"));
    assert_eq!(schema, before);
}

#[test]
fn one_spelling_still_resolves_and_is_idempotent() {
    let mut set = ContractSet::named("t");
    declared(&mut set, unique("`sales.orders`", &["id"]));
    declared(&mut set, not_null("sales . orders", "id"));
    let b = contractual(&set);
    let mut schema = ProverSchema::new().with_table("proj.sales.orders", TableSchema::new(["id"]));
    let report = b.apply(&mut schema);
    assert_eq!(report.applied.len(), 2, "{report:?}");
    let before = schema.clone();
    assert_eq!(b.apply(&mut schema).applied.len(), 2);
    assert_eq!(schema, before);
    assert_eq!(schema.tables.len(), 1);
    assert!(b
        .admission()
        .decisions()
        .all(|d| d.status == Status::Admitted));
}
