//! #411: which verdicts change when one contract is withdrawn, with #401's active-customer key
//! as the example. Both runs share the policy, context, options and admission policy.

use std::time::Duration;

use kumosql_contracts::{
    compare_withdrawal, Authorization, ClaimRole, Contract, ContractSet, QueryComparison, RuleUse,
    Target, WithdrawalEffect, WithdrawalError, WithdrawalQuestion, WithdrawalReport,
};
use kumosql_facts::{col, lit, AdmissionContext, Fact, Predicate, SelectionPolicy};
use kumosql_prover::{
    AdmissionCode, AdmissionPolicy, EquivalenceStatus, ProveOptions, ProverSchema, TableSchema,
};

const LABEL: &str = "active_customers_key";
const BASE: &str = "SELECT o.order_id, o.amount FROM shop.orders o";
const ACTIVE: &str = "SELECT o.order_id, o.amount FROM shop.orders o \
                      LEFT JOIN shop.customers c ON o.customer_id = c.customer_id AND c.status = 'active'";
const UNFILTERED: &str = "SELECT o.order_id, o.amount FROM shop.orders o \
                          LEFT JOIN shop.customers c ON o.customer_id = c.customer_id";
const TRIAL: &str = "SELECT o.order_id, o.amount FROM shop.orders o \
                     LEFT JOIN shop.customers c ON o.customer_id = c.customer_id AND c.status = 'trial'";

fn active_key(table: &str, status: &str) -> Fact {
    Fact::unique(table)
        .columns(["customer_id"])
        .filter(Predicate::eq(col("status"), lit(status)))
        .build()
        .unwrap()
}

fn set_of(contracts: impl IntoIterator<Item = Contract>) -> ContractSet {
    let mut set = ContractSet::named("shop contracts");
    for c in contracts {
        set.add(c).unwrap();
    }
    set
}

fn active_set() -> ContractSet {
    set_of([Contract::declared(active_key("shop.customers", "active")).label(LABEL)])
}

/// Types and columns: inputs a contract does not carry, shared by both runs.
fn base_schema() -> ProverSchema {
    let mut schema = ProverSchema::new();
    schema.add_table(
        "shop.orders",
        TableSchema::new(["order_id", "customer_id", "amount"]).with_types([
            ("order_id", "INT64"),
            ("customer_id", "INT64"),
            ("amount", "INT64"),
        ]),
    );
    schema.add_table(
        "shop.customers",
        TableSchema::new(["customer_id", "status"])
            .with_types([("customer_id", "INT64"), ("status", "STRING")]),
    );
    schema
}

fn options() -> ProveOptions {
    ProveOptions::default().with_schema(base_schema())
}

fn authorized() -> AdmissionPolicy {
    AdmissionPolicy {
        authorized_facts: true,
        accept_error_scope: false,
        authorized_column_types: false,
    }
}

fn pairs() -> Vec<QueryComparison> {
    vec![
        QueryComparison::new("filtered_join", ACTIVE, BASE),
        QueryComparison::new("unfiltered_join", UNFILTERED, BASE),
        QueryComparison::new("trial_join", TRIAL, BASE),
        QueryComparison::new("same_query", BASE, BASE),
        QueryComparison::new("unreadable", "SELECT FROM WHERE", BASE),
    ]
}

fn compare(
    set: &ContractSet,
    label: &str,
    policy: SelectionPolicy,
    pairs: &[QueryComparison],
) -> Result<WithdrawalReport, WithdrawalError> {
    let ctx = AdmissionContext::new();
    let question = WithdrawalQuestion::new(set, label, policy, &ctx)
        .with_options(options())
        .with_admission(authorized());
    compare_withdrawal(&question, pairs)
}

fn outcome<'r>(
    report: &'r WithdrawalReport,
    name: &str,
) -> &'r kumosql_contracts::ComparisonOutcome {
    report.comparisons.iter().find(|c| c.name == name).unwrap()
}

/// No SQL, literal, table, column or premise in anything meant for display.
fn assert_no_sql(text: &str) {
    for needle in [
        "SELECT",
        "select",
        "'active'",
        "active'",
        "'trial'",
        "status",
        "customer_id",
        "shop.",
        "orders",
        "LEFT JOIN",
        "unique in",
    ] {
        assert!(!text.contains(needle), "{needle:?} in {text:?}");
    }
}

#[test]
fn withdrawing_the_active_key_changes_only_the_filtered_join() {
    let set = active_set();
    let report = compare(&set, LABEL, SelectionPolicy::contractual(), &pairs()).unwrap();
    assert_eq!(report.rule_use, RuleUse::Applied);
    assert_eq!(report.fact, set.fact_id(LABEL).unwrap());
    assert_eq!(report.policy, SelectionPolicy::contractual());
    assert!(!report.still_supplied);
    assert!(!report.other_facts_changed);
    // a declaration: no claim was authorized, so none is relied on
    assert!(report.claim_roles.is_empty());

    // the filtered join is proven only with the rule, and the proof cites it
    let filtered = outcome(&report, "filtered_join");
    assert_eq!(filtered.effect, WithdrawalEffect::Changed, "{filtered:?}");
    let with = filtered.with_rule.as_ref().unwrap();
    let without = filtered.without_rule.as_ref().unwrap();
    assert_eq!(with.status, EquivalenceStatus::Proven);
    // without it, two active customers may share an id: a checked counterexample
    assert_eq!(without.status, EquivalenceStatus::NotEquivalent);
    assert!(without.counterexample && !with.counterexample);
    assert_eq!(with.cites_rule, Some(true));
    assert_eq!(without.cites_rule, None, "the rule is not in that schema");
    assert!(with.admission.permitted, "{with:?}");
    assert!(with
        .admission
        .reasons
        .contains(&AdmissionCode::AuthorizedPremise));
    assert!(!without.admission.permitted);
    // the evidence is kept: the full results, with the premise that names the scoped key
    let results = filtered.results.as_ref().unwrap();
    assert!(results
        .with_rule
        .assumptions
        .iter()
        .any(|a| a.contains("among the rows where `status` = 'active'")));
    assert!(!results.without_rule.proven());

    // an unfiltered join may match inactive customers, duplicates included: no difference
    let unfiltered = outcome(&report, "unfiltered_join");
    assert_eq!(
        unfiltered.effect,
        WithdrawalEffect::Unchanged,
        "{unfiltered:?}"
    );
    // with the rule a counterexample still exists: duplicate customers outside the active scope
    let with = unfiltered.with_rule.as_ref().unwrap();
    assert_eq!(with.status, EquivalenceStatus::NotEquivalent, "{with:?}");
    assert!(with.counterexample);
    let other = outcome(&report, "trial_join");
    assert_eq!(other.effect, WithdrawalEffect::Unchanged, "{other:?}");
    assert_eq!(
        other.with_rule.as_ref().unwrap().status,
        EquivalenceStatus::NotEquivalent
    );

    // identical queries are proven either way, and the proof does not cite the rule
    let same = outcome(&report, "same_query");
    assert_eq!(same.effect, WithdrawalEffect::Unchanged);
    assert_eq!(
        same.with_rule.as_ref().unwrap().status,
        EquivalenceStatus::Proven
    );
    assert_eq!(same.with_rule.as_ref().unwrap().cites_rule, Some(false));

    assert_eq!(
        outcome(&report, "unreadable").effect,
        WithdrawalEffect::Unsupported
    );
    assert_eq!(report.count(WithdrawalEffect::Changed), 1);
    assert_eq!(report.count(WithdrawalEffect::Unchanged), 3);
    assert_eq!(report.count(WithdrawalEffect::Unsupported), 1);

    let lines = report.lines();
    assert_eq!(lines.len(), 1 + pairs().len());
    assert!(lines[0].starts_with("contract \"active_customers_key\" (fact \"fact1:"));
    assert!(lines[0].contains("contractual policy"));
    assert!(
        lines[1].starts_with("\"filtered_join\": changed: "),
        "{}",
        lines[1]
    );
    assert!(lines[1].contains("with the rule proven, may be applied"));
    for line in &lines {
        assert_no_sql(line);
    }
}

#[test]
fn without_authorization_the_verdict_still_changes_but_applying_is_refused() {
    let set = active_set();
    let ctx = AdmissionContext::new();
    // the default admission policy: a declared premise authorizes nothing
    let question = WithdrawalQuestion::new(&set, LABEL, SelectionPolicy::contractual(), &ctx)
        .with_options(options());
    let report = compare_withdrawal(&question, &pairs()[..1]).unwrap();
    let filtered = &report.comparisons[0];
    assert_eq!(filtered.effect, WithdrawalEffect::Changed);
    let with = filtered.with_rule.as_ref().unwrap();
    assert!(!with.admission.permitted);
    assert!(with
        .admission
        .reasons
        .contains(&AdmissionCode::ExternalPremise));
    assert!(report.lines()[1].contains("with the rule proven, may not be applied"));
}

#[test]
fn a_rule_that_does_not_reach_the_prover_is_excluded() {
    // the strict policy does not admit a declaration
    let report = compare(&active_set(), LABEL, SelectionPolicy::strict(), &pairs()).unwrap();
    assert_eq!(report.rule_use, RuleUse::NotAdmitted);
    assert_eq!(report.count(WithdrawalEffect::Excluded), pairs().len());
    assert!(report
        .comparisons
        .iter()
        .all(|c| c.with_rule.is_none() && c.without_rule.is_none() && c.results.is_none()));

    // already disabled
    let mut disabled = active_set();
    assert!(disabled.disable(LABEL));
    let report = compare(&disabled, LABEL, SelectionPolicy::contractual(), &pairs()).unwrap();
    assert_eq!(report.rule_use, RuleUse::NotAdmitted);
    assert_eq!(report.count(WithdrawalEffect::Excluded), pairs().len());

    // exploratory: admitted for inspection, never written
    let report = compare(
        &active_set(),
        LABEL,
        SelectionPolicy::exploratory(),
        &pairs(),
    )
    .unwrap();
    assert_eq!(report.rule_use, RuleUse::NotAuthorized);
    assert_eq!(report.count(WithdrawalEffect::Excluded), pairs().len());

    // a scope with no exact SQL text is carried, not converted
    let carried =
        set_of([Contract::declared(active_key("shop.customers", "act\u{7}ive")).label(LABEL)]);
    let report = compare(&carried, LABEL, SelectionPolicy::contractual(), &pairs()).unwrap();
    assert_eq!(report.rule_use, RuleUse::Carried);
    assert_eq!(report.count(WithdrawalEffect::Excluded), pairs().len());

    // an abbreviated table name that fits two schema tables
    let ambiguous = set_of([Contract::declared(active_key("customers", "active")).label(LABEL)]);
    let ctx = AdmissionContext::new();
    let mut schema = base_schema();
    schema.add_table("crm.customers", TableSchema::new(["customer_id", "status"]));
    let question = WithdrawalQuestion::new(&ambiguous, LABEL, SelectionPolicy::contractual(), &ctx)
        .with_options(ProveOptions::default().with_schema(schema));
    let report = compare_withdrawal(&question, &pairs()).unwrap();
    assert_eq!(report.rule_use, RuleUse::Unresolved);
    assert_eq!(report.count(WithdrawalEffect::Excluded), pairs().len());
    for line in report.lines() {
        assert_no_sql(&line);
    }
}

#[test]
fn a_duplicate_contract_keeps_the_fact_so_nothing_changes() {
    let set = set_of([
        Contract::declared(active_key("shop.customers", "active")).label(LABEL),
        Contract::declared(active_key("shop.customers", "active")).label("crm_copy"),
    ]);
    let report = compare(&set, LABEL, SelectionPolicy::contractual(), &pairs()[..1]).unwrap();
    assert_eq!(report.rule_use, RuleUse::Applied);
    assert!(report.still_supplied);
    let filtered = &report.comparisons[0];
    assert_eq!(filtered.effect, WithdrawalEffect::Unchanged, "{filtered:?}");
    assert_eq!(
        filtered.without_rule.as_ref().unwrap().status,
        EquivalenceStatus::Proven
    );
    assert!(report.lines()[1].contains("another contract states the same fact"));
}

#[test]
fn another_scope_is_not_this_rule() {
    // withdrawing a key of trial customers leaves the active-customer proof alone, and does not
    // make the trial join provable either way
    let set = set_of([
        Contract::declared(active_key("shop.customers", "active")).label(LABEL),
        Contract::declared(active_key("shop.customers", "trial")).label("trial_key"),
    ]);
    let report = compare(
        &set,
        "trial_key",
        SelectionPolicy::contractual(),
        &pairs()[..3],
    )
    .unwrap();
    assert_eq!(report.rule_use, RuleUse::Applied);
    assert!(!report.other_facts_changed);
    let filtered = outcome(&report, "filtered_join");
    assert_eq!(filtered.effect, WithdrawalEffect::Unchanged);
    assert_eq!(filtered.with_rule.as_ref().unwrap().cites_rule, Some(false));
    assert_eq!(
        outcome(&report, "trial_join").effect,
        WithdrawalEffect::Changed
    );
    assert_eq!(
        outcome(&report, "unfiltered_join").effect,
        WithdrawalEffect::Unchanged
    );
}

#[test]
fn an_authorized_enforcement_claim_is_attributed() {
    let mut set =
        set_of([Contract::warehouse_enforced(active_key("shop.customers", "active")).label(LABEL)]);
    set.authorize(Authorization::none().trust_enforcement(Target::label(LABEL)))
        .unwrap();
    let report = compare(&set, LABEL, SelectionPolicy::strict(), &pairs()[..1]).unwrap();
    assert_eq!(report.rule_use, RuleUse::Applied);
    assert_eq!(report.claim_roles, vec![ClaimRole::Relied]);
    assert_eq!(report.comparisons[0].effect, WithdrawalEffect::Changed);
}

#[test]
fn a_run_out_of_time_is_inconclusive() {
    let set = active_set();
    let ctx = AdmissionContext::new();
    let question = WithdrawalQuestion::new(&set, LABEL, SelectionPolicy::contractual(), &ctx)
        .with_options(ProveOptions {
            timeout: Some(Duration::ZERO),
            ..options()
        });
    let report = compare_withdrawal(&question, &pairs()[..1]).unwrap();
    let filtered = &report.comparisons[0];
    assert_eq!(
        filtered.effect,
        WithdrawalEffect::Inconclusive,
        "{filtered:?}"
    );
    assert!(
        filtered.with_rule.as_ref().unwrap().timed_out
            || filtered.without_rule.as_ref().unwrap().timed_out
    );
}

#[test]
fn out_of_bounds_requests_are_refused_without_sql() {
    let set = active_set();
    let refuse = |label: &str, pairs: &[QueryComparison]| {
        compare(&set, label, SelectionPolicy::contractual(), pairs).unwrap_err()
    };
    assert_eq!(
        refuse("missing", &pairs()),
        WithdrawalError::UnknownLabel("missing".into())
    );
    assert_eq!(refuse(LABEL, &[]), WithdrawalError::NoComparisons);
    let many: Vec<_> = (0..=kumosql_contracts::withdrawal::MAX_COMPARISONS)
        .map(|n| QueryComparison::new(format!("p{n}"), ACTIVE, BASE))
        .collect();
    assert_eq!(
        refuse(LABEL, &many),
        WithdrawalError::TooManyComparisons(many.len())
    );
    let twice = [
        QueryComparison::new("p", ACTIVE, BASE),
        QueryComparison::new("p", UNFILTERED, BASE),
    ];
    assert_eq!(
        refuse(LABEL, &twice),
        WithdrawalError::DuplicateName("p".into())
    );
    for name in ["", "a\nb", &"n".repeat(65)] {
        let bad = [QueryComparison::new(name, ACTIVE, BASE)];
        assert_eq!(refuse(LABEL, &bad), WithdrawalError::BadName(0));
    }
    let huge = format!(
        "{ACTIVE} WHERE o.amount > 0{}",
        " AND c.status = 'active'".repeat(3_000)
    );
    let large = [QueryComparison::new("large", huge, BASE)];
    let err = refuse(LABEL, &large);
    assert_eq!(err, WithdrawalError::QueryTooLarge("large".into()));

    for err in [
        refuse("missing", &pairs()),
        refuse(LABEL, &twice),
        err,
        refuse(LABEL, &many),
    ] {
        assert_no_sql(&err.to_string());
    }
    // a hostile label is quoted, not echoed raw
    let shown = refuse("x\"\n`<b>", &pairs()).to_string();
    assert!(
        !shown.contains('\n') && !shown.contains('`') && !shown.contains('<'),
        "{shown}"
    );
}
