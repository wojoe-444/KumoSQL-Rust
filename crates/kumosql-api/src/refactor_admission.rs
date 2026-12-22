//! What a project refactor (`reduce`, `verify`, `apply-plan`, `consolidate`, `model-reuse`) may
//! let its proofs rest on.
//!
//! By default a refactor assumes that the enabled, retained Dataform assertions of the project
//! pass: a declared unique key or NOT NULL column that such an assertion states is admitted, the
//! proof is reported as `conditional`, and every fact relied on is listed with the assertion that
//! states it. Nothing is ever reported as verified this way: KumoSQL does not run the assertion.
//!
//! A fact is never assumed when its assertion is disabled (or its `disabled` is computed), when the
//! assertion goes away with the change, or when a contract (`contracts`) records a failed check of
//! it. A failed fact is removed from every proof, whatever the policy.
//!
//! [`RefactorAdmission::strict`] (`--strict-admission`, `--no-assume-assertions`) assumes nothing:
//! only unconditional proofs are accepted, as before this policy existed.

use std::path::PathBuf;

use kumosql_contracts::manifest::ContractSet;
use kumosql_facts::{Fact, ObservationResult};
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_prover::{CategorySet, DataRule};
use kumosql_refactor::assumed_facts::WithheldFact;

use crate::{CliError, ErrorKind};

/// How a project refactor admits declared facts. The default assumes enabled assertions pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefactorAdmission {
    /// Assume that each enabled, retained assertion passes, and admit exactly the declared facts
    /// such assertions state (the default). `false` is the strict policy.
    pub assume_assertions: bool,
    /// Assumption categories admitted wholesale (`--admit`): `universal` accepts a proof scoped to
    /// inputs on which both sides succeed, `data` authorizes every declared fact, and for
    /// `consolidate` `execution` admits stable-per-query calls and float aggregation order.
    /// `reduce`, `verify` and `apply-plan` take theirs from [`crate::ReduceKeepArgs::admit`]
    /// instead, which also admits `execution`; `model-reuse` refuses `execution`, and `user` never
    /// applies to a refactor.
    pub admit: Option<String>,
    /// What to do with declared facts (`--data`): `refuse` (assume nothing), `authorize` (every
    /// declared fact), or `require_check_sql` (assume nothing, and give the read-only check of
    /// each fact a proof would need).
    pub data: Option<String>,
    /// A contract manifest (`kumosql/contracts/v1`) or saved facts report. A fact it records a
    /// failed check of is never used. For `model-reuse`, which reads no project, its enabled
    /// assertion contracts are also the assertions assumed to pass.
    pub contracts: Option<PathBuf>,
    /// `--same-tie-breaking` (also implied by `--admit execution`): a proof may assume that rows
    /// tying on an ordering are broken the same way before and after. It covers only an edit that
    /// leaves every tie-dependent window and `LIMIT` as it was, and is listed in `assumptions`.
    /// Not for `model-reuse`.
    pub same_tie_breaking: bool,
    /// `--congruence`: when the whole-pair proof fails, prove the changed subtrees plus an
    /// identical context. Not for `model-reuse`.
    pub congruence: bool,
}

impl Default for RefactorAdmission {
    fn default() -> Self {
        Self {
            assume_assertions: true,
            admit: None,
            data: None,
            contracts: None,
            same_tie_breaking: false,
            congruence: false,
        }
    }
}

impl RefactorAdmission {
    /// Assume nothing: only an unconditional proof is accepted.
    pub fn strict() -> Self {
        Self {
            assume_assertions: false,
            ..Self::default()
        }
    }

    /// The policy of a command that assumes no assertion (`plan-refactor`), given whether its
    /// `--admit` authorizes declared facts: strict, unless `data` already authorizes every one.
    pub fn without_assumed_assertions(admits_data: bool) -> Self {
        if admits_data {
            Self::default()
        } else {
            Self::strict()
        }
    }

    /// The policy from a `refactor_admission` configuration value: `active_assertions` (the
    /// default) or `strict`.
    pub fn from_config(value: Option<&str>) -> Result<Self, CliError> {
        match value.map(str::trim) {
            None | Some("") | Some("active_assertions") => Ok(Self::default()),
            Some("strict") => Ok(Self::strict()),
            Some(_) => Err(bad_args(
                "refactor_admission must be 'active_assertions' or 'strict'",
            )),
        }
    }

    /// The policy of `model-reuse`: `--admit` takes `universal` and `data`.
    pub(crate) fn resolve(&self) -> Result<ResolvedAdmission, CliError> {
        if self.same_tie_breaking || self.congruence {
            return Err(bad_args(
                "model-reuse takes neither --same-tie-breaking nor --congruence",
            ));
        }
        self.resolve_inner(None, false)
    }

    /// The policy of `consolidate`: `--admit` takes `universal`, `data` and `execution`.
    pub(crate) fn resolve_admitting_execution(&self) -> Result<ResolvedAdmission, CliError> {
        self.resolve_inner(None, true)
    }

    /// [`Self::resolve`] for `reduce`, `verify` and `apply-plan`, whose own `--admit` categories
    /// (`edit`, see [`crate::project_edit_admission`]) are merged with [`Self::admit`]. These
    /// commands and `consolidate` admit `execution`.
    pub(crate) fn resolve_with(
        &self,
        edit: Option<CategorySet>,
    ) -> Result<ResolvedAdmission, CliError> {
        self.resolve_inner(edit, false)
    }

    fn resolve_inner(
        &self,
        edit: Option<CategorySet>,
        execution: bool,
    ) -> Result<ResolvedAdmission, CliError> {
        let mut policy = crate::admission_policy(self.admit.as_deref(), self.data.as_deref())?;
        if policy.admit.user || (policy.admit.execution && edit.is_none() && !execution) {
            return Err(bad_args(if execution {
                "--admit for consolidate takes `universal`, `data` and `execution`, not `user`"
            } else {
                "--admit for model-reuse takes only `universal` and `data`"
            }));
        }
        if let Some(edit) = edit {
            policy.admit.universal |= edit.universal;
            policy.admit.data |= edit.data;
            policy.admit.execution |= edit.execution;
            if edit.user {
                return Err(bad_args(
                    "--admit for reduce, verify and apply-plan accepts universal, execution and data, not user",
                ));
            }
        }
        let authorize = policy.admit.data || policy.data == DataRule::Authorize;
        if authorize && !self.assume_assertions {
            return Err(bad_args(
                "--strict-admission cannot be combined with --admit data or --data authorize",
            ));
        }
        let check_sql = !authorize && policy.data == DataRule::RequireCheckSql;
        // an explicit --data rule replaces the assumption: refuse and require_check_sql assume
        // nothing, authorize admits every declared fact
        let assume = self.assume_assertions && self.data.is_none() && !authorize;
        let contracts = self
            .contracts
            .as_deref()
            .map(crate::proofs::load_contracts)
            .transpose()?;
        let withheld = contracts.as_ref().map(failed_facts).unwrap_or_default();
        Ok(ResolvedAdmission {
            assume,
            policy: AdmissionPolicy {
                authorized_facts: authorize,
                accept_error_scope: policy.admit.universal,
            },
            execution: policy.admit.execution,
            same_tie_breaking: self.same_tie_breaking,
            congruence: self.congruence,
            check_sql,
            withheld,
            contracts,
        })
    }
}

/// A [`RefactorAdmission`] checked and loaded.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedAdmission {
    /// Assume enabled assertions pass.
    pub assume: bool,
    /// The admission policy before any assertion is assumed.
    pub policy: AdmissionPolicy,
    /// Admit execution assumptions (`--admit execution` of reduce, verify, apply-plan and
    /// consolidate).
    pub execution: bool,
    /// Assume tied rows are broken alike (`--same-tie-breaking`).
    pub same_tie_breaking: bool,
    /// Prove by congruence when needed (`--congruence`).
    pub congruence: bool,
    /// Give the check SQL of the declared facts a proof would need.
    pub check_sql: bool,
    /// Facts a contract records a failed check of.
    pub withheld: Vec<WithheldFact>,
    /// The contracts, when given.
    pub contracts: Option<ContractSet>,
}

/// The unique keys and NOT NULL columns of `set` with a failed check recorded, in any scope:
/// none of them may back a proof.
pub(crate) fn failed_facts(set: &ContractSet) -> Vec<WithheldFact> {
    let mut out = Vec::new();
    for contract in set.contracts() {
        if !contract
            .observations
            .iter()
            .any(|o| o.result == ObservationResult::Failed)
        {
            continue;
        }
        match &contract.fact {
            Fact::Unique(f) => out.push(WithheldFact::Key {
                table: f.scope.relation.as_str().to_string(),
                columns: f.columns.iter().map(|c| c.as_str().to_string()).collect(),
            }),
            Fact::NotNull(f) => out.push(WithheldFact::NotNull {
                table: f.scope.relation.as_str().to_string(),
                column: f.column.as_str().to_string(),
            }),
            _ => {}
        }
    }
    out.sort();
    out.dedup();
    out
}

fn bad_args(message: impl Into<String>) -> CliError {
    CliError::new(ErrorKind::BadArguments, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_assumes_assertions_and_strict_assumes_nothing() {
        let r = RefactorAdmission::default().resolve().unwrap();
        assert!(r.assume && !r.policy.authorized_facts && !r.check_sql);
        let r = RefactorAdmission::strict().resolve().unwrap();
        assert!(!r.assume && !r.policy.authorized_facts);
    }

    #[test]
    fn data_rules_replace_the_assumption() {
        let with = |data: &str| RefactorAdmission {
            data: Some(data.into()),
            ..RefactorAdmission::default()
        };
        let r = with("authorize").resolve().unwrap();
        assert!(!r.assume && r.policy.authorized_facts);
        let r = with("refuse").resolve().unwrap();
        assert!(!r.assume && !r.policy.authorized_facts);
        let r = with("require_check_sql").resolve().unwrap();
        assert!(!r.assume && !r.policy.authorized_facts && r.check_sql);
        let r = RefactorAdmission {
            admit: Some("universal".into()),
            ..RefactorAdmission::default()
        }
        .resolve()
        .unwrap();
        assert!(r.assume && r.policy.accept_error_scope);
    }

    #[test]
    fn contradictory_or_inapplicable_flags_are_refused() {
        for admit in ["execution", "user"] {
            let e = RefactorAdmission {
                admit: Some(admit.into()),
                ..RefactorAdmission::default()
            }
            .resolve()
            .unwrap_err();
            assert_eq!(e.kind, ErrorKind::BadArguments);
        }
        let e = RefactorAdmission {
            admit: Some("data".into()),
            ..RefactorAdmission::strict()
        }
        .resolve()
        .unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadArguments);
        let e = RefactorAdmission::strict()
            .resolve_with(Some(CategorySet {
                data: true,
                ..CategorySet::default()
            }))
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadArguments);
        let r = RefactorAdmission::default()
            .resolve_with(Some(CategorySet {
                execution: true,
                universal: true,
                ..CategorySet::default()
            }))
            .unwrap();
        assert!(r.assume && r.execution && r.policy.accept_error_scope);
        // consolidate admits execution, never user
        let execution = RefactorAdmission {
            admit: Some("execution,universal".into()),
            ..RefactorAdmission::default()
        };
        let r = execution.resolve_admitting_execution().unwrap();
        assert!(r.execution && r.policy.accept_error_scope && r.assume);
        assert!(
            !RefactorAdmission::default()
                .resolve_admitting_execution()
                .unwrap()
                .execution
        );
        let e = RefactorAdmission {
            admit: Some("user".into()),
            ..RefactorAdmission::default()
        }
        .resolve_admitting_execution()
        .unwrap_err();
        assert_eq!(e.kind, ErrorKind::BadArguments);
        assert!(RefactorAdmission::from_config(Some("loose")).is_err());
        assert_eq!(
            RefactorAdmission::from_config(Some("strict")).unwrap(),
            RefactorAdmission::strict()
        );
    }
}
