//! From admitted facts to the prover.
//!
//! [`ProverBridge::build`] runs [`kumosql_facts::admit`] under a caller-chosen
//! [`SelectionPolicy`] and sorts every fact of the graph into exactly one of:
//!
//! * **converted**: admitted, and its meaning is *exactly* what a [`ProverSchema`] fact means
//!   (a `NOT NULL` column, a unique key, a foreign key). [`ProverBridge::apply`] writes these
//!   into a schema; this one function is the conversion both `compare_queries` and the
//!   pipeline prover use.
//! * **carried**: admitted, but the schema cannot say it without changing its meaning (a scoped
//!   fact, a functional dependency, a row predicate, a custom fact). The fact stays available,
//!   with its conditions, in [`ProverBridge::carried`] for rules that can use it. It is never
//!   rounded up to something the schema can express.
//! * **excluded**: not admitted under the policy, with the reasons admission gave (a hypothesis,
//!   a failed check, an expired or disabled source, a conflict, ...).
//!
//! # What converts, and why nothing else does
//!
//! | Fact | Prover fact | Only when |
//! | --- | --- | --- |
//! | non-null | `not_null` | the scope is every row |
//! | unique | `unique_keys` | the scope is every row **and** matching is null-safe (the schema's unique key treats `NULL`s as equal; SQL `UNIQUE` lets `NULL` keys repeat) |
//! | inclusion | `foreign_keys` | child **and** parent scope are every row; `sql` matching (the schema's key is `MATCH SIMPLE`) or the stronger `null_safe` |
//!
//! The schema's `ForeignKey` means set inclusion into the **whole** parent table: "every row
//! whose columns are all non-`NULL` has a matching parent row". It does not say the parent
//! columns are unique, and the bridge never adds a unique key because an inclusion exists:
//! join elimination still needs a *separate* admitted unique fact on the parent. A filtered
//! child (a subset of rows), a filtered parent (the inclusion may not survive the filter) and a
//! non-null-matching unique key are therefore carried, not converted. The prover reads a
//! foreign key only together with `NOT NULL` on its columns, so a foreign key alone does not
//! change a `LEFT JOIN`.
//!
//! # Conditions
//!
//! A converted or carried fact keeps the assumptions admission left on it
//! ([`ConvertedFact::conditions`]). [`ProverBridge::notes`] turns them into text for a proof's
//! assumption list.
//!
//! The [exploratory](kumosql_facts::PolicyKind::Exploratory) policy authorizes nothing, so
//! [`ProverBridge::apply`] **writes nothing** under it: an exploratory bridge is for inspection
//! ([`converted`](ProverBridge::converted), [`carried`](ProverBridge::carried),
//! [`excluded`](ProverBridge::excluded), [`admission`](ProverBridge::admission)), never for a
//! proof. A schema carries no marks, so a suggestion written into one would be
//! indistinguishable from a declared key, and a consumer that ignored [`ProverBridge::notes`]
//! would report an unconditional verdict resting on a guess. Every converted fact is reported
//! as not applied instead, with the reason. The conditional `contractual` policy still writes
//! its facts, and its [notes](ProverBridge::notes) list what each still assumes.
//!
//! # Claims
//!
//! A manifest's own statements of warehouse enforcement and passing checks are claims, not
//! evidence (see [`crate::authorization`]). [`ProverBridge::from_contracts`] admits only what
//! the set's [`Authorization`](crate::Authorization) let through, and [`ProverBridge::notes`]
//! lists every claim that was ignored, every authorized claim that did nothing here, and the
//! claims a proof rests on. A claim is named as relied on only when the fact's support gets
//! worse without it ([`ProverBridge::claim_effects`]); alternates are not singled out and an
//! uncertain attribution claims nothing. In a manifest, [`Support::Enforced`] and
//! [`Support::Verified`] mean "the caller authorized a claim", not that KumoSQL or the
//! warehouse established it.
//!
//! No clock, file or network is touched.

use std::collections::{BTreeMap, BTreeSet};

use crate::attribution::{self, ClaimEffect, ClaimRole};
use crate::authorization::{quoted, ClaimKind, ClaimNote};
use crate::manifest::ContractSet;
use kumosql_facts::{
    admit, AdmissionContext, AdmissionReport, Assumption, Conditions, EvidenceTable, Fact,
    FactGraph, FactId, Matching, PolicyKind, Reason, ReasonCode, SelectionPolicy, Status,
};
use kumosql_facts::{CmpOp, Predicate, Term, UnknownHandling, Value};
use kumosql_prover::schema::normalize_table_key;
use kumosql_prover::{ProverSchema, RowCondition, TableSchema};

/// A fact in the prover's own vocabulary, table names normalized (lower case, dotted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProverFact {
    /// `TableSchema::not_null`.
    NotNull {
        /// The table.
        table: String,
        /// The column (lower case).
        column: String,
    },
    /// `TableSchema::unique_keys`.
    UniqueKey {
        /// The table.
        table: String,
        /// The key columns (lower case).
        columns: Vec<String>,
    },
    /// `TableSchema::row_conditions`: in every row of `table` where `scope` is TRUE,
    /// `predicate` is TRUE (or, with `unknown_permitted`, not FALSE). Columns are bare names.
    RowCondition {
        /// The table.
        table: String,
        /// How a proof names the condition (the fact's description).
        label: String,
        /// SQL over the table's columns; `None` is every row.
        scope: Option<String>,
        /// SQL over the table's columns.
        predicate: String,
        /// `true`: a row may make the predicate UNKNOWN.
        unknown_permitted: bool,
    },
    /// `TableSchema::foreign_keys`: set inclusion into the whole parent, no uniqueness claim.
    ForeignKey {
        /// The referencing table.
        table: String,
        /// The referencing columns.
        columns: Vec<String>,
        /// The referenced table.
        parent: String,
        /// The referenced columns, positionally matched.
        parent_columns: Vec<String>,
    },
}

/// How an admitted fact earned its place, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Support {
    /// An enforcement record admitted it. For a loaded manifest that record is a claim the
    /// caller authorized ([`ProverBridge::rests_on_caller_claim`]), not something checked here.
    Enforced,
    /// A passing, fresh, applicable check of exactly this fact, recorded as evidence. For a
    /// loaded manifest it is a claim the caller authorized.
    Verified,
    /// A live declaration or assertion only.
    Contract,
    /// Derived from admitted premises.
    Derived,
}

/// An admitted fact the schema states exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConvertedFact {
    /// The fact.
    pub fact: FactId,
    /// Its description (structure only).
    pub description: String,
    /// The schema fact it becomes.
    pub target: ProverFact,
    /// How it earned admission.
    pub support: Support,
    /// Evidence labels of the live sources behind it.
    pub labels: Vec<String>,
    /// Alternative assumption sets; the fact holds if any one holds. Empty set: unconditional.
    /// Under the exploratory policy an assumption-free alternative does **not** make the fact
    /// authorized: see [`authorized`](Self::authorized).
    pub conditions: Vec<Conditions>,
    /// May a proof present this fact as established? True only when some alternative assumes
    /// nothing **and** the policy authorizes proofs (never the exploratory one): exactly
    /// [`AdmissionReport::authorizes`].
    pub authorized: bool,
}

impl ConvertedFact {
    /// True when some alternative assumes nothing and the policy authorizes proofs
    /// ([`authorized`](Self::authorized)).
    pub fn unconditional(&self) -> bool {
        self.authorized
    }
}

/// Why an admitted fact is not handed to the schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CarryReason {
    /// A scope filter limits it to some rows (or, for an inclusion, a side is filtered): the
    /// schema's facts speak about every row.
    Scoped,
    /// A unique key under SQL matching lets `NULL` keys repeat; the schema's unique key does not.
    SqlMatchingUnique,
    /// The schema has no functional dependencies.
    FunctionalDependency,
    /// The prover cannot read the row predicate (a column name or literal outside what it
    /// reads); the reason is in [`CarriedFact::detail`].
    RowPredicate,
    /// The schema knows nothing of a custom kind.
    Custom,
    /// Another reason, in [`CarriedFact::detail`].
    Other,
}

/// An admitted fact the schema cannot state exactly, kept for later rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CarriedFact {
    /// The fact itself, normalized.
    pub fact: Fact,
    /// Its id.
    pub id: FactId,
    /// Its description (structure only).
    pub description: String,
    /// Why it is not in the schema.
    pub reason: CarryReason,
    /// The reason in words.
    pub detail: String,
    /// How it earned admission.
    pub support: Support,
    /// Evidence labels of the live sources behind it.
    pub labels: Vec<String>,
    /// Alternative assumption sets, as for [`ConvertedFact::conditions`].
    pub conditions: Vec<Conditions>,
    /// As [`ConvertedFact::authorized`]: a rule that uses a carried fact as an established
    /// premise must check this, not [`conditions`](Self::conditions) alone.
    pub authorized: bool,
}

/// A fact admission did not let through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExcludedFact {
    /// The fact.
    pub fact: FactId,
    /// Its description (structure only).
    pub description: String,
    /// `Excluded` (no qualifying evidence or support) or `Withheld` (it conflicts with another).
    pub status: Status,
    /// Why, as admission reported it.
    pub reasons: Vec<Reason>,
}

impl ExcludedFact {
    /// The reasons as one line.
    pub fn summary(&self) -> String {
        let parts: Vec<String> = self.reasons.iter().map(Reason::to_string).collect();
        if parts.is_empty() {
            "not admitted".to_owned()
        } else {
            parts.join("; ")
        }
    }
}

/// A converted fact that could not be written to a schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvedFact {
    /// The fact.
    pub fact: FactId,
    /// Its description.
    pub description: String,
    /// Why not.
    pub reason: String,
}

/// A converted fact as written to a schema (table names resolved to the schema's keys).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppliedFact {
    /// The fact.
    pub fact: FactId,
    /// Its description.
    pub description: String,
    /// What was written.
    pub target: ProverFact,
}

/// What [`ProverBridge::apply`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    /// Facts written, in fact-id order.
    pub applied: Vec<AppliedFact>,
    /// Facts that were not written: an ambiguous table spelling, or every converted fact when
    /// the policy is exploratory (it authorizes nothing).
    pub unresolved: Vec<UnresolvedFact>,
}

/// Text for a proof: what it still assumes, and what was left out and why.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContractNotes {
    /// Residual assumptions of the contract facts the proof could use. Append to a proof's
    /// assumption list.
    pub assumptions: Vec<String>,
    /// Contract facts that did not reach the prover as schema facts, with the reason.
    pub exclusions: Vec<String>,
}

/// Admitted facts sorted for the prover. See the [module](self).
#[derive(Clone, Debug)]
pub struct ProverBridge {
    report: AdmissionReport,
    converted: Vec<ConvertedFact>,
    carried: Vec<CarriedFact>,
    excluded: Vec<ExcludedFact>,
    claims: Vec<ClaimNote>,
    effects: Vec<ClaimEffect>,
}

impl ProverBridge {
    /// Admits a [`ContractSet`] under `policy` and sorts every fact, keeping what the manifest
    /// claimed about itself next to the verdict: [`notes`](Self::notes) lists every claim of
    /// enforcement or success that was ignored (not authorized, no stated check, unknown
    /// population, future date), every authorized claim that did nothing here (stale, over no
    /// rows, for another snapshot, ignored by the policy) and the claims the proof rests on.
    /// A claim is named as relied on only when the fact's support gets worse without it; see
    /// [`claim_effects`](Self::claim_effects). This is the constructor to use for a loaded
    /// manifest.
    pub fn from_contracts(
        contracts: &ContractSet,
        policy: SelectionPolicy,
        ctx: &AdmissionContext,
    ) -> Self {
        let mut bridge = Self::build(contracts.graph(), contracts.evidence(), policy, ctx);
        bridge.claims = contracts.claims().to_vec();
        let mut actual: BTreeMap<FactId, Option<Support>> = BTreeMap::new();
        for c in &bridge.converted {
            actual.insert(c.fact.clone(), Some(c.support));
        }
        for c in &bridge.carried {
            actual.insert(c.id.clone(), Some(c.support));
        }
        for e in &bridge.excluded {
            actual.insert(e.fact.clone(), None);
        }
        bridge.effects = attribution::effects(contracts, policy, ctx, &actual);
        bridge
    }

    /// What every claim the caller authorized did for its fact under this policy and context:
    /// relied on, one of several equivalent sources, superseded, or of no use (and why). Empty
    /// for a bridge not made by [`from_contracts`](Self::from_contracts).
    ///
    /// A fact whose [`Support`] is `Enforced` or `Verified` rests, in a manifest, on the
    /// caller's word, and these effects say on which claims. A claim is named
    /// [`Relied`](crate::ClaimRole::Relied) only when the fact's support gets worse without it;
    /// when attribution is uncertain no reliance is claimed.
    pub fn claim_effects(&self) -> &[ClaimEffect] {
        &self.effects
    }

    /// True when `fact`'s admitted support rests on a claim the caller authorized (alone or
    /// together with others), and not on anything KumoSQL or the warehouse established. A
    /// consumer must not present such a fact as "enforced by the warehouse" or "verified".
    pub fn rests_on_caller_claim(&self, fact: &FactId) -> bool {
        self.effects
            .iter()
            .any(|e| e.claim.fact == *fact && e.role.supports())
    }

    /// Admits `graph` under `policy` and sorts every fact. Pure and deterministic.
    ///
    /// `evidence` is trusted as given. Take it from [`ContractSet::evidence`] (which never
    /// contains a manifest's unauthorized claims); a table assembled by hand is the caller's
    /// statement, and no claim notes are kept.
    pub fn build(
        graph: &FactGraph,
        evidence: &EvidenceTable,
        policy: SelectionPolicy,
        ctx: &AdmissionContext,
    ) -> Self {
        let report = admit(graph, evidence, policy, ctx);
        let mut converted = Vec::new();
        let mut carried = Vec::new();
        let mut excluded = Vec::new();
        for decision in report.decisions() {
            let Some(fact) = graph.fact(&decision.fact) else {
                continue;
            };
            if decision.status != Status::Admitted {
                excluded.push(ExcludedFact {
                    fact: decision.fact.clone(),
                    description: decision.description.clone(),
                    status: decision.status,
                    reasons: decision.reasons.clone(),
                });
                continue;
            }
            let support = support_of(&decision.reasons);
            let labels: Vec<String> = evidence
                .records(&decision.fact)
                .iter()
                .filter(|e| !e.disabled)
                .map(|e| e.label.clone())
                .collect();
            match classify(fact, &decision.description) {
                Ok(target) => converted.push(ConvertedFact {
                    fact: decision.fact.clone(),
                    description: decision.description.clone(),
                    target,
                    support,
                    labels,
                    conditions: decision.conditions.clone(),
                    authorized: report.authorizes(&decision.fact),
                }),
                Err((reason, detail)) => carried.push(CarriedFact {
                    fact: fact.clone(),
                    id: decision.fact.clone(),
                    description: decision.description.clone(),
                    reason,
                    detail,
                    support,
                    labels,
                    conditions: decision.conditions.clone(),
                    authorized: report.authorizes(&decision.fact),
                }),
            }
        }
        Self {
            report,
            converted,
            carried,
            excluded,
            claims: Vec::new(),
            effects: Vec::new(),
        }
    }

    /// The selection policy the facts were admitted under.
    pub fn policy(&self) -> SelectionPolicy {
        self.report.policy
    }

    /// The full admission report, for `explain` and per-fact decisions.
    pub fn admission(&self) -> &AdmissionReport {
        &self.report
    }

    /// Admitted facts the schema states exactly, in fact-id order.
    pub fn converted(&self) -> &[ConvertedFact] {
        &self.converted
    }

    /// Admitted facts the schema cannot state, in fact-id order.
    pub fn carried(&self) -> &[CarriedFact] {
        &self.carried
    }

    /// Facts admission did not let through, in fact-id order.
    pub fn excluded(&self) -> &[ExcludedFact] {
        &self.excluded
    }

    /// Writes the converted facts into `schema` and reports what was written.
    ///
    /// **Fails closed under the exploratory policy**: it authorizes nothing, so no fact is
    /// written, `schema` is left exactly as it was (no fact, table or column is added), and
    /// every converted fact is listed in [`ApplyReport::unresolved`] with the reason. A schema
    /// has nowhere to say "suggestion", and an unconditional proof must never rest on one,
    /// whatever the caller does with [`notes`](Self::notes). Prove with live declarations under
    /// the contractual policy; inspect an exploratory bridge through its accessors.
    ///
    /// A table is found the way the prover finds it: its normalized dotted name, or the one table
    /// that has the name as a suffix (or the other way round). A name that fits **two** tables
    /// is left unresolved, never guessed. A name that fits none is registered as a new table with
    /// unknown columns, so a standalone schema can be built from contracts alone. The same
    /// fact written twice changes nothing.
    pub fn apply(&self, schema: &mut ProverSchema) -> ApplyReport {
        let mut report = ApplyReport::default();
        if self.report.policy.kind == PolicyKind::Exploratory {
            report.unresolved = self
                .converted
                .iter()
                .map(|c| UnresolvedFact {
                    fact: c.fact.clone(),
                    description: c.description.clone(),
                    reason: "the exploratory policy never authorizes a proof, so this suggestion was not written to the schema (admit it under the strict or contractual policy to prove with it)".to_owned(),
                })
                .collect();
            return report;
        }
        for c in &self.converted {
            let resolved = match &c.target {
                ProverFact::NotNull { table, column } => {
                    resolve(schema, table).map(|table| ProverFact::NotNull {
                        table,
                        column: column.clone(),
                    })
                }
                ProverFact::UniqueKey { table, columns } => {
                    resolve(schema, table).map(|table| ProverFact::UniqueKey {
                        table,
                        columns: columns.clone(),
                    })
                }
                ProverFact::RowCondition {
                    table,
                    label,
                    scope,
                    predicate,
                    unknown_permitted,
                } => resolve(schema, table).map(|table| ProverFact::RowCondition {
                    table,
                    label: label.clone(),
                    scope: scope.clone(),
                    predicate: predicate.clone(),
                    unknown_permitted: *unknown_permitted,
                }),
                ProverFact::ForeignKey {
                    table,
                    columns,
                    parent,
                    parent_columns,
                } => resolve(schema, table).and_then(|table| {
                    resolve(schema, parent).map(|parent| ProverFact::ForeignKey {
                        table,
                        columns: columns.clone(),
                        parent,
                        parent_columns: parent_columns.clone(),
                    })
                }),
            };
            match resolved {
                Ok(target) => {
                    write(schema, &target);
                    report.applied.push(AppliedFact {
                        fact: c.fact.clone(),
                        description: c.description.clone(),
                        target,
                    });
                }
                Err(reason) => report.unresolved.push(UnresolvedFact {
                    fact: c.fact.clone(),
                    description: c.description.clone(),
                    reason,
                }),
            }
        }
        report
    }

    /// A schema built from the converted facts alone, for standalone prover use.
    pub fn to_schema(&self) -> (ProverSchema, ApplyReport) {
        let mut schema = ProverSchema::new();
        let report = self.apply(&mut schema);
        (schema, report)
    }

    /// Residual assumptions of the facts `applied` wrote, and the exclusions to report.
    pub fn notes(&self, applied: &ApplyReport) -> ContractNotes {
        let used: BTreeSet<&FactId> = applied.applied.iter().map(|a| &a.fact).collect();
        let exploratory = self.report.policy.kind == PolicyKind::Exploratory;
        let mut notes = ContractNotes::default();
        for c in self.converted.iter().filter(|c| used.contains(&c.fact)) {
            if let Some(line) =
                self.assumption_line(&c.fact, &c.description, &c.conditions, exploratory)
            {
                notes.assumptions.push(line);
            }
        }
        // A fact admitted as enforced or verified from a manifest rests on the caller's word.
        // Name the claims it relies on; when no single claim is necessary say that, and when
        // attribution is uncertain claim nothing specific. A claim that merely sits next to a
        // used fact is not "relied on".
        for fact in self.converted.iter().filter(|c| used.contains(&c.fact)) {
            self.claim_lines(&fact.fact, fact.support, &mut notes.assumptions);
        }
        // Claims that were not evidence, or were authorized and did nothing: explain, so a
        // manifest that says "enforced" or "verified" is never silently read as less (or more)
        // than it is.
        for claim in self.claims.iter().filter(|c| !c.outcome.accepted()) {
            notes.exclusions.push(claim.summary());
        }
        for e in &self.effects {
            let unused = match e.role {
                ClaimRole::NotApplicable | ClaimRole::Superseded => true,
                ClaimRole::Unattributed => !used.contains(&e.claim.fact),
                ClaimRole::Relied | ClaimRole::Shared => false,
            };
            if unused {
                notes
                    .exclusions
                    .push(format!("authorized by the caller, {}", e.summary()));
            }
        }
        for e in &self.excluded {
            notes
                .exclusions
                .push(format!("{} was not used: {}", e.description, e.summary()));
        }
        for c in &self.carried {
            notes.exclusions.push(format!(
                "{} was not given to the prover as a schema fact: {} (kept as an admitted fact)",
                c.description, c.detail
            ));
        }
        for u in &applied.unresolved {
            notes
                .exclusions
                .push(format!("{} was not applied: {}", u.description, u.reason));
        }
        notes
    }

    /// The assumption lines for a used fact admitted as enforced or verified: which authorized
    /// claims it rests on. Specific only when a claim is necessary.
    fn claim_lines(&self, fact: &FactId, support: Support, out: &mut Vec<String>) {
        let basis = match support {
            Support::Enforced => "enforced",
            Support::Verified => "verified",
            Support::Contract | Support::Derived => return,
        };
        let mine = || self.effects.iter().filter(|e| e.claim.fact == *fact);
        let relied: Vec<&ClaimEffect> = mine().filter(|e| e.role == ClaimRole::Relied).collect();
        if !relied.is_empty() {
            for e in relied {
                let word = match e.claim.claim {
                    ClaimKind::Enforcement => {
                        "the caller's statement that the warehouse enforces it"
                    }
                    ClaimKind::PassingObservation { .. } => "the claim that this check passed",
                };
                out.push(format!(
                    "{} is relied on: {word}, authorized by the caller and not checked by KumoSQL",
                    e.claim.subject()
                ));
            }
            return;
        }
        let shared: Vec<&ClaimEffect> = mine().filter(|e| e.role == ClaimRole::Shared).collect();
        if !shared.is_empty() {
            let mut named: Vec<String> = shared.iter().take(3).map(|e| e.claim.subject()).collect();
            if shared.len() > 3 {
                named.push(format!("{} more", shared.len() - 3));
            }
            out.push(format!(
                "fact {} is treated as {basis} on claims authorized by the caller and not checked by KumoSQL: any of {} would suffice, so no single claim is relied on ({})",
                quoted(fact.as_str()),
                shared.len(),
                named.join("; ")
            ));
        } else if mine().any(|e| e.role == ClaimRole::Unattributed) {
            out.push(format!(
                "fact {} is treated as {basis} on claims authorized by the caller and not checked by KumoSQL; which claim it rests on could not be attributed",
                quoted(fact.as_str())
            ));
        }
    }

    fn assumption_line(
        &self,
        fact: &FactId,
        description: &str,
        conditions: &[Conditions],
        exploratory: bool,
    ) -> Option<String> {
        let unconditional = conditions.iter().any(Conditions::is_unconditional);
        if unconditional && !exploratory {
            return None;
        }
        let mut line = match conditions {
            // the common case: the fact itself is the claim nobody has verified
            [only] if only.assumptions.len() == 1 && only.assumptions[0].fact == *fact => {
                let kinds = self.kinds_text(&only.assumptions[0]);
                format!("contract fact {description} is assumed, not established ({kinds})")
            }
            _ => {
                let mut alternatives: Vec<String> = Vec::new();
                for alt in conditions.iter().take(3) {
                    let parts: Vec<String> = alt
                        .assumptions
                        .iter()
                        .map(|a| self.assumption_text(a))
                        .collect();
                    alternatives.push(if parts.is_empty() {
                        "nothing further".to_owned()
                    } else {
                        parts.join(" and ")
                    });
                }
                let mut line = format!(
                    "contract fact {description} holds only if {}",
                    alternatives.join(", or if ")
                );
                if conditions.len() > 3 {
                    line.push_str(", or another alternative");
                }
                line
            }
        };
        if exploratory {
            line.push_str(" (exploratory policy: a suggestion, not an established premise)");
        }
        Some(line)
    }

    fn kinds_text(&self, a: &Assumption) -> String {
        let kinds: Vec<String> = a
            .kinds
            .iter()
            .map(|k| {
                serde_json::to_value(k)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default()
            })
            .collect();
        kinds.join(", ")
    }

    fn assumption_text(&self, a: &Assumption) -> String {
        let description = self
            .report
            .decision(&a.fact)
            .map_or("a fact", |d| d.description.as_str());
        format!("{description} is assumed ({})", self.kinds_text(a))
    }
}

pub(crate) fn support_of(reasons: &[Reason]) -> Support {
    let has = |code: ReasonCode| reasons.iter().any(|r| r.code == code);
    if has(ReasonCode::AdmittedEnforced) {
        Support::Enforced
    } else if has(ReasonCode::AdmittedVerified) {
        Support::Verified
    } else if has(ReasonCode::AdmittedContract) {
        Support::Contract
    } else {
        Support::Derived
    }
}

fn lower(columns: &[kumosql_facts::Column]) -> Option<Vec<String>> {
    let out: Vec<String> = columns.iter().map(|c| c.as_str().to_lowercase()).collect();
    let distinct: BTreeSet<&String> = out.iter().collect();
    (distinct.len() == out.len()).then_some(out)
}

/// The prover fact an admitted fact states exactly, or why there is none.
fn classify(fact: &Fact, description: &str) -> Result<ProverFact, (CarryReason, String)> {
    let scoped = |what: &str| {
        (
            CarryReason::Scoped,
            format!("{what} is limited to some rows, and a schema fact speaks about every row"),
        )
    };
    let case = || {
        (
            CarryReason::Other,
            "its columns differ only by letter case, which the schema treats as one column"
                .to_owned(),
        )
    };
    match fact {
        Fact::NotNull(n) => {
            if !n.scope.filter.is_always() {
                return Err(scoped("the non-null fact"));
            }
            Ok(ProverFact::NotNull {
                table: normalize_table_key(n.scope.relation.as_str()),
                column: n.column.as_str().to_lowercase(),
            })
        }
        Fact::Unique(u) => {
            if !u.scope.filter.is_always() {
                return Err(scoped("the unique key"));
            }
            if u.matching != Matching::NullSafe {
                return Err((
                    CarryReason::SqlMatchingUnique,
                    "uniqueness under SQL matching lets NULL keys repeat, while a schema unique key treats NULLs as equal; declare matching null_safe if rows with a NULL key must not repeat".to_owned(),
                ));
            }
            let columns = lower(&u.columns).ok_or_else(case)?;
            Ok(ProverFact::UniqueKey {
                table: normalize_table_key(u.scope.relation.as_str()),
                columns,
            })
        }
        Fact::Inclusion(i) => {
            if !i.child.filter.is_always() {
                return Err(scoped("the inclusion's child side"));
            }
            if !i.parent.filter.is_always() {
                return Err(scoped("the inclusion's parent side"));
            }
            // `sql` is the schema's MATCH SIMPLE reading; `null_safe` implies it
            let columns = lower(&i.child_columns).ok_or_else(case)?;
            let parent_columns = lower(&i.parent_columns).ok_or_else(case)?;
            Ok(ProverFact::ForeignKey {
                table: normalize_table_key(i.child.relation.as_str()),
                columns,
                parent: normalize_table_key(i.parent.relation.as_str()),
                parent_columns,
            })
        }
        Fact::FunctionalDependency(_) => Err((
            CarryReason::FunctionalDependency,
            "the schema has no functional dependencies".to_owned(),
        )),
        Fact::RowPredicate(r) => {
            let unreadable = |why: String| (CarryReason::RowPredicate, why);
            let scope = if r.scope.filter.is_always() {
                None
            } else {
                Some(predicate_sql(&r.scope.filter).map_err(unreadable)?)
            };
            let predicate = predicate_sql(&r.predicate).map_err(unreadable)?;
            let unknown_permitted = r.unknown == UnknownHandling::Permitted;
            // the prover reads only the fragment it can prove things about: check it now so a
            // condition it would drop stays visible as carried, with the reason
            let mut condition = RowCondition::new(description, scope.as_deref(), &predicate)
                .map_err(|e| {
                    unreadable(format!("the prover cannot read this row condition: {e}"))
                })?;
            condition.unknown_permitted = unknown_permitted;
            Ok(ProverFact::RowCondition {
                table: normalize_table_key(r.scope.relation.as_str()),
                label: condition.label,
                scope: condition.scope,
                predicate: condition.predicate,
                unknown_permitted,
            })
        }
        Fact::Custom(c) => Err((
            CarryReason::Custom,
            format!("the schema does not know the custom kind `{}`", c.kind),
        )),
        _ => Err((CarryReason::Other, "an unknown fact kind".to_owned())),
    }
}

/// A fact predicate as SQL over bare, quoted column names. Every operator keeps its three-valued
/// meaning (`IN` with a NULL, `NOT` of UNKNOWN); an empty `IN` list is FALSE as in the facts.
fn predicate_sql(p: &Predicate) -> Result<String, String> {
    fn term(t: &Term) -> Result<String, String> {
        Ok(match t {
            Term::Column { name } => quote_column(name.as_str())?,
            Term::Value { value } => value_sql(value)?,
        })
    }
    Ok(match p {
        Predicate::True => "TRUE".to_owned(),
        Predicate::False => "FALSE".to_owned(),
        Predicate::Compare { cmp, left, right } => {
            let op = match cmp {
                CmpOp::Eq => "=",
                CmpOp::Ne => "<>",
                CmpOp::Lt => "<",
                CmpOp::Le => "<=",
                CmpOp::Gt => ">",
                CmpOp::Ge => ">=",
                CmpOp::NotDistinct => "IS NOT DISTINCT FROM",
                CmpOp::Distinct => "IS DISTINCT FROM",
            };
            format!("({} {op} {})", term(left)?, term(right)?)
        }
        Predicate::IsNull { term: t } => format!("({} IS NULL)", term(t)?),
        Predicate::In { term: t, values } => {
            if values.is_empty() {
                "FALSE".to_owned()
            } else {
                let items: Result<Vec<String>, String> = values.iter().map(value_sql).collect();
                format!("({} IN ({}))", term(t)?, items?.join(", "))
            }
        }
        Predicate::Not { operand } => format!("(NOT {})", predicate_sql(operand)?),
        Predicate::And { operands } if operands.is_empty() => "TRUE".to_owned(),
        Predicate::Or { operands } if operands.is_empty() => "FALSE".to_owned(),
        Predicate::And { operands } => join(operands, "AND")?,
        Predicate::Or { operands } => join(operands, "OR")?,
    })
}

fn join(operands: &[Predicate], op: &str) -> Result<String, String> {
    let parts: Result<Vec<String>, String> = operands.iter().map(predicate_sql).collect();
    Ok(format!("({})", parts?.join(&format!(" {op} "))))
}

fn quote_column(name: &str) -> Result<String, String> {
    if name.is_empty() || name.chars().any(char::is_control) || name.contains('`') {
        return Err("a column name the prover does not read".to_owned());
    }
    Ok(format!("`{name}`"))
}

fn value_sql(v: &Value) -> Result<String, String> {
    Ok(match v {
        Value::Null => "NULL".to_owned(),
        Value::Bool(true) => "TRUE".to_owned(),
        Value::Bool(false) => "FALSE".to_owned(),
        Value::Int(i) => i.to_string(),
        Value::Str(s) => {
            if s.chars().any(char::is_control) {
                return Err("a string literal with a control character".to_owned());
            }
            format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
        }
    })
}

/// The key of the one table `name` names in `schema`, the normalized name when none does, or an
/// error when it fits several.
fn resolve(schema: &mut ProverSchema, name: &str) -> Result<String, String> {
    let wanted = normalize_table_key(name);
    if schema.tables.contains_key(&wanted) {
        return Ok(wanted);
    }
    let wanted_parts: Vec<&str> = wanted.split('.').collect();
    let fits: Vec<String> = schema
        .tables
        .keys()
        .filter(|key| {
            let parts: Vec<&str> = key.split('.').collect();
            if wanted_parts.len() <= parts.len() {
                parts[parts.len() - wanted_parts.len()..] == wanted_parts[..]
            } else {
                wanted_parts[wanted_parts.len() - parts.len()..] == parts[..]
            }
        })
        .cloned()
        .collect();
    match fits.len() {
        0 => {
            schema.add_table(&wanted, TableSchema::default());
            Ok(wanted)
        }
        1 => Ok(fits.into_iter().next().unwrap_or(wanted)),
        n => Err(format!(
            "the table name `{wanted}` fits {n} tables of the schema; name it with its dataset or project"
        )),
    }
}

fn write(schema: &mut ProverSchema, fact: &ProverFact) {
    let (table, fragment) = match fact {
        ProverFact::NotNull { table, column } => (
            table,
            TableSchema::default().with_not_null([column.as_str()]),
        ),
        ProverFact::UniqueKey { table, columns } => (
            table,
            TableSchema::default().with_unique_key(columns.iter().map(String::as_str)),
        ),
        ProverFact::RowCondition {
            table,
            label,
            scope,
            predicate,
            unknown_permitted,
        } => {
            let mut fragment = TableSchema::default();
            fragment.row_conditions.push(RowCondition {
                label: label.clone(),
                scope: scope.clone(),
                predicate: predicate.clone(),
                unknown_permitted: *unknown_permitted,
            });
            (table, fragment)
        }
        ProverFact::ForeignKey {
            table,
            columns,
            parent,
            parent_columns,
        } => (
            table,
            TableSchema::default().with_foreign_key(
                columns.iter().map(String::as_str),
                parent,
                parent_columns.iter().map(String::as_str),
            ),
        ),
    };
    schema.add_table(table, fragment);
}
