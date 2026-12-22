//! The contracts of `--contracts` that a run left out, and the moment it judges them at.
//!
//! A manifest is judged before a proof uses it. A contract with an `expires_at` counts only when
//! the run says what time it is ([`crate::RunOptions::contracts_now`]), because KumoSQL does not
//! read the clock. The commands whose report has no list of its own print what was left out as
//! `unused_contracts`.

use kumosql_contracts::{ContractSet, ExcludedFact, ProverBridge};
use kumosql_facts::{
    AdmissionContext, Column, Fact, FactGraph, FactId, ReasonCode, Scope, SelectionPolicy,
};
use serde::Serialize;

/// A contract that was not used, and why.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct UnusedContract {
    /// Its fact id.
    pub fact: String,
    /// The labels (`id`) it has in the file.
    pub labels: Vec<String>,
    /// What it states: the kind, the table and the columns.
    pub contract: String,
    pub reasons: Vec<String>,
}

impl UnusedContract {
    pub(crate) fn new(set: &ContractSet, excluded: &ExcludedFact) -> UnusedContract {
        let mut reasons: Vec<String> = Vec::new();
        for reason in &excluded.reasons {
            let mut reason = reason.clone();
            if reason.code == ReasonCode::FreshnessUnknown {
                reason.detail += "; give the moment to judge it at (--now)";
            }
            let reason = reason.to_string();
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        if reasons.is_empty() {
            reasons.push(excluded.summary());
        }
        UnusedContract {
            fact: excluded.fact.to_string(),
            labels: labels(set, &excluded.fact),
            contract: stated(set.graph(), &excluded.fact),
            reasons,
        }
    }
}

/// What the fact `id` of `graph` states: the kind, the tables and the columns. The values that a
/// condition compares with are left out, unlike in the `Display` of [`Fact`].
pub(crate) fn stated(graph: &FactGraph, id: &FactId) -> String {
    graph.fact(id).map_or_else(|| id.to_string(), statement)
}

fn statement(fact: &Fact) -> String {
    match fact {
        Fact::Unique(x) => format!("unique {} {}", rows(&x.scope), list(&x.columns)),
        Fact::NotNull(x) => format!("not null {} {}", rows(&x.scope), list([&x.column])),
        Fact::RowPredicate(x) => format!(
            "every row of {} meets a condition on {}",
            rows(&x.scope),
            list(&x.predicate.columns())
        ),
        Fact::Inclusion(x) => format!(
            "{} {} found in {} {}",
            rows(&x.child),
            list(&x.child_columns),
            rows(&x.parent),
            list(&x.parent_columns)
        ),
        Fact::FunctionalDependency(x) => format!(
            "{} {} determines {}",
            rows(&x.scope),
            list(&x.determinant),
            list(&x.dependent)
        ),
        Fact::DisjointKeys(x) => format!(
            "{} {} and {} {} share no key",
            rows(&x.left),
            list(&x.left_columns),
            rows(&x.right),
            list(&x.right_columns)
        ),
        Fact::ColumnAgreement(x) => format!(
            "{} {} equals {} {}",
            rows(&x.source),
            list(&x.source_columns),
            rows(&x.reference),
            list(&x.reference_columns)
        ),
        Fact::Custom(x) => {
            let scopes: Vec<String> = x.scopes.iter().map(rows).collect();
            format!("{} over {}", x.kind, scopes.join(", "))
        }
        _ => {
            let tables = fact.relations();
            let tables: Vec<&str> = tables.iter().map(|t| t.as_str()).collect();
            format!("a fact about {}", tables.join(", "))
        }
    }
}

fn rows(scope: &Scope) -> String {
    let table = scope.relation.as_str();
    if scope.filter.is_always() {
        return table.to_string();
    }
    let on = list(&scope.filter.columns());
    format!("{table} (rows chosen by a condition on {on})")
}

fn list<'a>(columns: impl IntoIterator<Item = &'a Column>) -> String {
    let names: Vec<&str> = columns.into_iter().map(Column::as_str).collect();
    format!("({})", names.join(", "))
}

/// The labels of the contracts that state `fact`.
pub(crate) fn labels(set: &ContractSet, fact: &FactId) -> Vec<String> {
    let stating = set.contracts().iter().filter(|c| c.fact.id() == *fact);
    let mut labels: Vec<String> = stating.filter_map(|c| c.label.clone()).collect();
    labels.sort();
    labels.dedup();
    labels
}

/// The contracts of `set` admitted under `policy` at the moment of the run. What was left out is
/// kept for the report, except the contracts that the file itself disables.
pub(crate) fn admit(set: &ContractSet, policy: SelectionPolicy) -> ProverBridge {
    let bridge = ProverBridge::from_contracts(set, policy, &context());
    let disabled = |f: &ExcludedFact| {
        let codes = f.reasons.iter().map(|r| r.code);
        !f.reasons.is_empty() && codes.eq(vec![ReasonCode::Disabled; f.reasons.len()])
    };
    let unused = bridge.excluded().iter().filter(|f| !disabled(f));
    crate::project_scan::note_unused(unused.map(|f| UnusedContract::new(set, f)).collect());
    bridge
}

/// The moment contracts are judged at.
pub(crate) fn context() -> AdmissionContext {
    crate::parity_core::admission_ctx(crate::project_scan::contracts_now())
}
