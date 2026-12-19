//! From admitted facts to the prover.
//!
//! [`ProverBridge::build`] runs [`kumosql_facts::admit`] under a caller-chosen
//! [`SelectionPolicy`] and sorts every fact of the graph into exactly one of:
//!
//! * **converted**: admitted, and its meaning is *exactly* what a [`ProverSchema`] fact means
//!   (a `NOT NULL` column, a unique key, a foreign key, a functional dependency with its scope). [`ProverBridge::apply`] writes these
//!   into a schema; this one function is the conversion both `compare_queries` and the
//!   pipeline prover use.
//! * **carried**: admitted, but the schema cannot say it without changing its meaning (most
//!   scoped facts, a row predicate the prover cannot read, a custom fact). The fact stays available,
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
//! | unique | `scoped_unique_keys` | the scope is a filter with exact SQL conjuncts; either matching is kept. Only `LEFT JOIN` removal reads it, when the `ON` applies every conjunct to the joined table (see [`ScopedUniqueKey`]). Never written as a table key |
//! | inclusion | `foreign_keys` | child **and** parent scope are every row; `sql` matching (the schema's key is `MATCH SIMPLE`) or the stronger `null_safe` |
//! | functional dependency | `functional_dependencies` | always: the scope filter becomes SQL conjuncts and the determinant matching is kept; carried only when the filter has no exact SQL text |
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
    admit, AdmissionContext, AdmissionReport, Assumption, CmpOp, Conditions, EvidenceTable, Fact,
    FactGraph, FactId, Matching, PolicyKind, Predicate, Reason, ReasonCode, SelectionPolicy,
    Status, Term, UnknownHandling, Value,
};
use kumosql_prover::schema::normalize_table_key;
use kumosql_prover::{
    FunctionalDependency, ProverSchema, RowCondition, ScopedUniqueKey, TableSchema,
};

/// A fact in the prover's own vocabulary: table names dotted as the prover keys them (letter
/// case kept), column names lower case.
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
    /// `TableSchema::scoped_unique_keys`: no two rows where every `scope` conjunct is TRUE agree
    /// on the key columns. Never a key of the whole table.
    ScopedUniqueKey {
        /// The table.
        table: String,
        /// The key columns (lower case).
        columns: Vec<String>,
        /// The rows it is about, as SQL conjuncts over the table's own columns (never empty).
        scope: Vec<String>,
        /// Whether a key tuple containing `NULL` still agrees with another one.
        null_safe: bool,
    },
    /// `TableSchema::functional_dependencies`: rows that agree on the determinant agree on the
    /// dependent columns (never a key: duplicate identical rows stay legal).
    FunctionalDependency {
        /// The table.
        table: String,
        /// The determining columns (lower case, possibly none).
        determinant: Vec<String>,
        /// The determined columns (lower case).
        dependent: Vec<String>,
        /// The rows it is about, as SQL conjuncts over the table's own columns (empty: every row).
        scope: Vec<String>,
        /// Whether a determinant tuple containing `NULL` still agrees with another one.
        null_safe: bool,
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
    /// A functional dependency whose scope filter cannot be written as exact SQL conjuncts (an
    /// empty `IN` list, a control character in a string). Every other dependency converts, with
    /// its scope, because the schema keeps scoped dependencies.
    FunctionalDependency,
    /// The prover cannot read the row predicate (a column name or literal outside what it
    /// reads); the reason is in [`CarriedFact::detail`].
    RowPredicate,
    /// The schema knows nothing of a custom kind.
    Custom,
    /// Cross-table column agreement, handled by join-shortcut rewriting rather than schema facts.
    ColumnAgreement,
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

impl AppliedFact {
    /// The exact premise text a proof records when it relies on this fact, so a proof's
    /// assumption can be traced back to the contract fact that wrote it. `None` for a functional
    /// dependency, whose premise also names its position in the table's list.
    pub fn premise(&self) -> Option<String> {
        Some(match &self.target {
            ProverFact::NotNull { table, column } => {
                format!("{table}.{column} is NOT NULL (declared)")
            }
            ProverFact::UniqueKey { table, columns } => {
                format!(
                    "({}) is unique in {table} (declared key)",
                    columns.join(", ")
                )
            }
            ProverFact::ScopedUniqueKey {
                table,
                columns,
                scope,
                null_safe,
            } => {
                let key = ScopedUniqueKey::new(columns, scope.iter().cloned())?;
                let key = if *null_safe { key } else { key.sql_matching() };
                key.text(table)
            }
            ProverFact::RowCondition {
                table,
                label,
                scope,
                predicate,
                unknown_permitted,
            } => RowCondition {
                label: label.clone(),
                scope: scope.clone(),
                predicate: predicate.clone(),
                unknown_permitted: *unknown_permitted,
            }
            .describe(table),
            ProverFact::ForeignKey {
                table,
                columns,
                parent,
                parent_columns,
            } => format!(
                "{table}({}) references {parent}({}) (declared foreign key)",
                columns.join(", "),
                parent_columns.join(", ")
            ),
            ProverFact::FunctionalDependency { .. } => return None,
        })
    }
}

/// What [`ProverBridge::apply`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplyReport {
    /// Facts written, in fact-id order.
    pub applied: Vec<AppliedFact>,
    /// Facts that were not written: an ambiguous or less-qualified table name, a table or column
    /// the facts spell in more than one way, or every converted fact when the policy is
    /// exploratory (it authorizes nothing).
    pub unresolved: Vec<UnresolvedFact>,
}

impl ApplyReport {
    /// The facts written by this apply whose [premise](AppliedFact::premise) is exactly
    /// `premise`, a line of a proof's assumptions. Empty when the premise did not come from a
    /// contract fact (a type, a model's own key, a rule's note) or names a functional dependency.
    pub fn sources_of(&self, premise: &str) -> Vec<&AppliedFact> {
        self.applied
            .iter()
            .filter(|a| a.premise().as_deref() == Some(premise))
            .collect()
    }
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
    /// Every table every fact of the graph names, as spelled, for [`apply`](Self::apply).
    pub(crate) mentions: Vec<Mention>,
    /// Admitted `Matching::NullSafe` inclusions (including unscoped ones converted to
    /// `ProverFact::ForeignKey`, which otherwise drops the null-safe flag).
    pub(crate) null_safe_inclusions: Vec<(FactId, kumosql_facts::InclusionFact, Vec<String>)>,
}

impl ProverBridge {
    /// Analyze authorized evidence with the default one-day observation window.
    /// An otherwise applicable stale pass is conditional. Keep [`Self::notes`]
    /// alongside the result when using the resulting schema. Use
    /// [`Self::from_contracts`] to supply a different policy or age limit.
    pub fn for_analysis(contracts: &ContractSet, ctx: &AdmissionContext) -> Self {
        Self::from_contracts(contracts, SelectionPolicy::default(), ctx)
    }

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
        let mut mentions = Vec::new();
        let mut null_safe_inclusions = Vec::new();
        for decision in report.decisions() {
            let Some(fact) = graph.fact(&decision.fact) else {
                continue;
            };
            mentions.extend(mentions_of(&decision.fact, fact));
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
            if let Fact::Inclusion(inc) = fact {
                if inc.matching == Matching::NullSafe {
                    null_safe_inclusions.push((decision.fact.clone(), inc.clone(), labels.clone()));
                }
            }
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
            mentions,
            null_safe_inclusions,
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
    /// A table is found by its normalized dotted name, or else as the one table (of the schema,
    /// or named by another fact of the bridge) that qualifies the name further: `sales.orders`
    /// is `proj.sales.orders`. A name is **never** taken to be a *less* qualified table, so
    /// `p1.ds.t` and `p2.ds.t` are not both written to a schema table `ds.t` (that fact is left
    /// unresolved, with the reason). A name that fits **two** tables, or that matches a table only
    /// when letter case is ignored, is left unresolved, never guessed. A name that fits none is
    /// registered as a new table with unknown columns, so a standalone schema can be built from
    /// contracts alone. The same fact written twice changes nothing.
    ///
    /// **One spelling per table and column.** Admission compares names byte for byte, so a
    /// failed or conflicting check spelled `ds.Orders` (or `p.ds.orders`, or column `ID`) never
    /// reaches a fact spelled `ds.orders` (or column `id`). When the facts of the graph, admitted
    /// or not, name one schema table or column in more than one spelling, no fact on it is
    /// written: each is listed in [`ApplyReport::unresolved`] with the spellings found.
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
        let resolver = Resolver::new(schema, &self.mentions);
        let spellings = Spellings::new(&resolver, &self.mentions);
        let resolve = |table: &str, fact: &FactId| -> Result<String, String> {
            let key = resolver.resolve(table)?;
            let columns: Vec<String> = self
                .mentions
                .iter()
                .filter(|m| m.fact == *fact && normalize_table_key(&m.relation) == *table)
                .flat_map(|m| m.columns.iter().cloned())
                .collect();
            match spellings.conflict(&key, &columns) {
                Some(why) => Err(why),
                None => Ok(key),
            }
        };
        for c in &self.converted {
            let resolve = |table: &str| resolve(table, &c.fact);
            let resolved = match &c.target {
                ProverFact::NotNull { table, column } => {
                    resolve(table).map(|table| ProverFact::NotNull {
                        table,
                        column: column.clone(),
                    })
                }
                ProverFact::UniqueKey { table, columns } => {
                    resolve(table).map(|table| ProverFact::UniqueKey {
                        table,
                        columns: columns.clone(),
                    })
                }
                ProverFact::ScopedUniqueKey {
                    table,
                    columns,
                    scope,
                    null_safe,
                } => resolve(table).map(|table| ProverFact::ScopedUniqueKey {
                    table,
                    columns: columns.clone(),
                    scope: scope.clone(),
                    null_safe: *null_safe,
                }),
                ProverFact::FunctionalDependency {
                    table,
                    determinant,
                    dependent,
                    scope,
                    null_safe,
                } => resolve(table).map(|table| ProverFact::FunctionalDependency {
                    table,
                    determinant: determinant.clone(),
                    dependent: dependent.clone(),
                    scope: scope.clone(),
                    null_safe: *null_safe,
                }),
                ProverFact::RowCondition {
                    table,
                    label,
                    scope,
                    predicate,
                    unknown_permitted,
                } => resolve(table).map(|table| ProverFact::RowCondition {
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
                } => resolve(table).and_then(|table| {
                    resolve(parent).map(|parent| ProverFact::ForeignKey {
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
    pub(crate) fn claim_lines(&self, fact: &FactId, support: Support, out: &mut Vec<String>) {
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

    pub(crate) fn assumption_line(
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

/// A scope filter as SQL conjuncts over unqualified columns (`WHERE` semantics: a row is in scope
/// when the filter is `TRUE`), or `None` when some part has no exact SQL text.
fn predicate_conjuncts(p: &Predicate) -> Option<Vec<String>> {
    let mut out = Vec::new();
    push_conjuncts(p, &mut out)?;
    Some(out)
}

fn push_conjuncts(p: &Predicate, out: &mut Vec<String>) -> Option<()> {
    match p {
        Predicate::True => {}
        Predicate::And { operands } => {
            for o in operands {
                push_conjuncts(o, out)?;
            }
        }
        other => out.push(scope_sql(other)?),
    }
    Some(())
}

fn scope_sql(p: &Predicate) -> Option<String> {
    Some(match p {
        Predicate::True => "TRUE".to_owned(),
        Predicate::False => "FALSE".to_owned(),
        Predicate::Compare { cmp, left, right } => {
            let (l, r) = (scope_term_sql(left)?, scope_term_sql(right)?);
            match cmp {
                CmpOp::Eq => format!("{l} = {r}"),
                CmpOp::Ne => format!("{l} <> {r}"),
                CmpOp::Lt => format!("{l} < {r}"),
                CmpOp::Le => format!("{l} <= {r}"),
                CmpOp::Gt => format!("{l} > {r}"),
                CmpOp::Ge => format!("{l} >= {r}"),
                CmpOp::NotDistinct => format!("{l} IS NOT DISTINCT FROM {r}"),
                CmpOp::Distinct => format!("{l} IS DISTINCT FROM {r}"),
            }
        }
        Predicate::IsNull { term } => format!("{} IS NULL", scope_term_sql(term)?),
        Predicate::In { term, values } => {
            if values.is_empty() {
                return None;
            }
            let list: Option<Vec<String>> = values.iter().map(scope_value_sql).collect();
            format!("{} IN ({})", scope_term_sql(term)?, list?.join(", "))
        }
        Predicate::Not { operand } => format!("NOT ({})", scope_sql(operand)?),
        Predicate::And { operands } => {
            if operands.is_empty() {
                return Some("TRUE".to_owned());
            }
            let parts: Option<Vec<String>> = operands.iter().map(scope_sql).collect();
            format!("({})", parts?.join(" AND "))
        }
        Predicate::Or { operands } => {
            if operands.is_empty() {
                return Some("FALSE".to_owned());
            }
            let parts: Option<Vec<String>> = operands.iter().map(scope_sql).collect();
            format!("({})", parts?.join(" OR "))
        }
    })
}

fn scope_term_sql(t: &Term) -> Option<String> {
    match t {
        Term::Column { name } => {
            let n = name.as_str();
            if n.is_empty() || n.chars().any(char::is_control) {
                return None;
            }
            Some(format!("`{}`", n.replace('\\', "\\\\").replace('`', "\\`")))
        }
        Term::Value { value } => scope_value_sql(value),
        Term::Arith { op, left, right } => Some(format!(
            "({} {} {})",
            scope_term_sql(left)?,
            op.symbol(),
            scope_term_sql(right)?
        )),
    }
}

fn scope_value_sql(v: &Value) -> Option<String> {
    match v {
        Value::Null => Some("NULL".to_owned()),
        Value::Bool(b) => Some(if *b { "TRUE" } else { "FALSE" }.to_owned()),
        Value::Int(i) => Some(i.to_string()),
        Value::Str(s) => {
            let mut out = String::from("'");
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\'' => out.push_str("\\'"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c.is_control() => return None,
                    c => out.push(c),
                }
            }
            out.push('\'');
            Some(out)
        }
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
                // a key of the in-scope rows only, kept with its exact scope and matching
                let scope = predicate_conjuncts(&u.scope.filter)
                    .filter(|conjuncts| !conjuncts.is_empty())
                    .ok_or_else(|| scoped("the unique key"))?;
                return Ok(ProverFact::ScopedUniqueKey {
                    table: normalize_table_key(u.scope.relation.as_str()),
                    columns: lower(&u.columns).ok_or_else(case)?,
                    scope,
                    null_safe: u.matching == Matching::NullSafe,
                });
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
        Fact::FunctionalDependency(d) => {
            let unconvertible = || {
                (
                    CarryReason::FunctionalDependency,
                    "its scope filter cannot be written as exact SQL conjuncts".to_owned(),
                )
            };
            let scope = predicate_conjuncts(&d.scope.filter).ok_or_else(unconvertible)?;
            Ok(ProverFact::FunctionalDependency {
                table: normalize_table_key(d.scope.relation.as_str()),
                determinant: lower(&d.determinant).ok_or_else(case)?,
                dependent: lower(&d.dependent).ok_or_else(case)?,
                scope,
                null_safe: d.determinant_matching == Matching::NullSafe,
            })
        }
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
        Fact::ColumnAgreement(_) => Err((
            CarryReason::ColumnAgreement,
            "the prover schema cannot express cross-table column agreement (used by join-shortcut rewriting)".to_owned(),
        )),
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
            Term::Arith { op, left, right } => {
                format!("({} {} {})", term(left)?, op.symbol(), term(right)?)
            }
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

/// One relation a fact of the graph mentions, as the caller spelled it, with the columns the
/// fact names on it (as spelled).
#[derive(Clone, Debug)]
pub(crate) struct Mention {
    pub(crate) fact: FactId,
    pub(crate) relation: String,
    pub(crate) columns: Vec<String>,
}

fn mentions_of(id: &FactId, fact: &Fact) -> Vec<Mention> {
    fn filter_columns(p: &Predicate, out: &mut Vec<String>) {
        fn term(t: &Term, out: &mut Vec<String>) {
            out.extend(t.columns().iter().map(|c| c.as_str().to_owned()));
        }
        match p {
            Predicate::True | Predicate::False => {}
            Predicate::Compare { left, right, .. } => {
                term(left, out);
                term(right, out);
            }
            Predicate::IsNull { term: t } | Predicate::In { term: t, .. } => term(t, out),
            Predicate::Not { operand } => filter_columns(operand, out),
            Predicate::And { operands } | Predicate::Or { operands } => {
                for o in operands {
                    filter_columns(o, out);
                }
            }
        }
    }
    let mention = |scope: &kumosql_facts::Scope, named: &[&kumosql_facts::Column]| {
        let mut columns: Vec<String> = named.iter().map(|c| c.as_str().to_owned()).collect();
        filter_columns(&scope.filter, &mut columns);
        Mention {
            fact: id.clone(),
            relation: scope.relation.as_str().to_owned(),
            columns,
        }
    };
    match fact {
        Fact::NotNull(n) => vec![mention(&n.scope, &[&n.column])],
        Fact::Unique(u) => vec![mention(&u.scope, &u.columns.iter().collect::<Vec<_>>())],
        Fact::Inclusion(i) => vec![
            mention(&i.child, &i.child_columns.iter().collect::<Vec<_>>()),
            mention(&i.parent, &i.parent_columns.iter().collect::<Vec<_>>()),
        ],
        Fact::ColumnAgreement(ca) => vec![
            mention(
                &ca.source,
                &ca.source_keys
                    .iter()
                    .chain(&ca.source_columns)
                    .collect::<Vec<_>>(),
            ),
            mention(
                &ca.reference,
                &ca.reference_keys
                    .iter()
                    .chain(&ca.reference_columns)
                    .collect::<Vec<_>>(),
            ),
        ],
        Fact::FunctionalDependency(d) => vec![mention(
            &d.scope,
            &d.determinant.iter().chain(&d.dependent).collect::<Vec<_>>(),
        )],
        Fact::RowPredicate(r) => {
            let mut m = mention(&r.scope, &[]);
            filter_columns(&r.predicate, &mut m.columns);
            vec![m]
        }
        // a custom fact never reaches the schema, but its spelling of a table still counts
        other => other
            .relations()
            .into_iter()
            .map(|r| Mention {
                fact: id.clone(),
                relation: r.as_str().to_owned(),
                columns: Vec::new(),
            })
            .collect(),
    }
}

/// A table name as written, without backticks or blanks and **with its letter case**: two
/// spellings that differ here are two names to the facts crate, which compares byte for byte.
fn spelling(name: &str) -> String {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in name.trim().chars() {
        match ch {
            '`' => quoted = !quoted,
            '.' => {
                if !current.is_empty() {
                    parts.push(std::mem::take(&mut current));
                }
            }
            c if c.is_whitespace() && !quoted => {}
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts.join(".")
}

fn parts(key: &str) -> Vec<&str> {
    key.split('.').collect()
}

/// `longer` names `shorter` with more qualifiers in front: `p.ds.t` over `ds.t`.
fn qualifies(longer: &str, shorter: &str) -> bool {
    let (l, s) = (parts(longer), parts(shorter));
    l.len() > s.len() && l[l.len() - s.len()..] == s[..]
}

/// How the bridge finds a table, without touching the schema.
///
/// A name is the table whose key it is, or else the one table (of the schema, or named by
/// another fact of the bridge) that qualifies it further. It is **never** a less qualified key:
/// `p1.ds.t` and `p2.ds.t` are not both `ds.t`. A key that matches only when letter case is
/// ignored is never taken: dataset and table names are case sensitive.
pub(crate) struct Resolver {
    existing: BTreeSet<String>,
    named: BTreeSet<String>,
}

impl Resolver {
    pub(crate) fn new(schema: &ProverSchema, mentions: &[Mention]) -> Self {
        Self {
            existing: schema.tables.keys().cloned().collect(),
            named: mentions
                .iter()
                .map(|m| normalize_table_key(&m.relation))
                .collect(),
        }
    }

    fn known(&self) -> impl Iterator<Item = &String> {
        self.existing
            .iter()
            .chain(self.named.difference(&self.existing))
    }

    /// Every key `name` could denote: what the spelling guard checks, so a name that cannot be
    /// resolved still counts against each table it might be.
    fn candidates(&self, name: &str) -> Vec<String> {
        let wanted = normalize_table_key(name);
        if self.existing.contains(&wanted) {
            return vec![wanted];
        }
        let lower = wanted.to_lowercase();
        let mut out: BTreeSet<String> = self
            .known()
            .filter(|k| {
                qualifies(k, &wanted)
                    || (self.existing.contains(*k) && qualifies(&wanted, k))
                    || (**k != wanted
                        && (k.to_lowercase() == lower || qualifies(&k.to_lowercase(), &lower)))
            })
            .cloned()
            .collect();
        out.insert(wanted);
        out.into_iter().collect()
    }

    /// The key a fact on `name` is written under, or why it is not written.
    pub(crate) fn resolve(&self, name: &str) -> Result<String, String> {
        let wanted = normalize_table_key(name);
        if self.existing.contains(&wanted) {
            return Ok(wanted);
        }
        let lower = wanted.to_lowercase();
        if let Some(k) = self.known().find(|k| {
            **k != wanted
                && (k.to_lowercase() == lower || qualifies(&k.to_lowercase(), &lower))
                && !qualifies(k, &wanted)
        }) {
            return Err(format!(
                "the table name `{wanted}` differs only by letter case from the table `{k}`; dataset and table names are case sensitive, so it is not guessed"
            ));
        }
        if let Some(k) = self.existing.iter().find(|k| qualifies(&wanted, k)) {
            return Err(format!(
                "the schema names the table `{k}`, which may or may not be `{wanted}` (another project or dataset has a table of that name); name the schema's table in full"
            ));
        }
        let fits: Vec<&String> = self.known().filter(|k| qualifies(k, &wanted)).collect();
        match fits.as_slice() {
            [] => Ok(wanted),
            [only] => Ok((*only).clone()),
            many => Err(format!(
                "the table name `{wanted}` fits {} tables of the schema; name it with its dataset or project",
                many.len()
            )),
        }
    }
}

/// Names a resolved table or column carries in more than one spelling. The facts crate compares
/// names byte for byte, so a failed check under one spelling never reaches a fact under another:
/// writing either would let the failure be bypassed by respelling.
#[derive(Default)]
pub(crate) struct Spellings {
    tables: BTreeMap<String, BTreeSet<String>>,
    columns: BTreeMap<(String, String), BTreeSet<String>>,
}

impl Spellings {
    pub(crate) fn new(resolver: &Resolver, mentions: &[Mention]) -> Self {
        let mut s = Self::default();
        for m in mentions {
            for key in resolver.candidates(&m.relation) {
                s.tables
                    .entry(key.clone())
                    .or_default()
                    .insert(spelling(&m.relation));
                for c in &m.columns {
                    s.columns
                        .entry((key.clone(), c.to_lowercase()))
                        .or_default()
                        .insert(c.clone());
                }
            }
        }
        s
    }

    /// Why a fact on `key` naming `columns` may not be written, if it may not.
    pub(crate) fn conflict(&self, key: &str, columns: &[String]) -> Option<String> {
        let list = |set: &BTreeSet<String>| {
            set.iter()
                .map(|n| format!("`{n}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if let Some(names) = self.tables.get(key).filter(|n| n.len() > 1) {
            return Some(format!(
                "the facts name the table `{key}` in {} spellings ({}); facts are checked against each other by exact name, so a failed or conflicting check under one spelling would not reach this one: use one spelling per table",
                names.len(),
                list(names)
            ));
        }
        for c in columns {
            if let Some(names) = self
                .columns
                .get(&(key.to_owned(), c.to_lowercase()))
                .filter(|n| n.len() > 1)
            {
                return Some(format!(
                    "the facts name one column of `{key}` in {} spellings ({}); the schema treats them as one column, but facts are checked against each other by exact name: use one spelling per column",
                    names.len(),
                    list(names)
                ));
            }
        }
        None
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
        ProverFact::ScopedUniqueKey {
            table,
            columns,
            scope,
            null_safe,
        } => {
            let mut fragment = TableSchema::default();
            if let Some(mut key) = ScopedUniqueKey::new(columns, scope.iter().cloned()) {
                if !null_safe {
                    key = key.sql_matching();
                }
                fragment = fragment.with_scoped_unique_key(key);
            }
            (table, fragment)
        }
        ProverFact::FunctionalDependency {
            table,
            determinant,
            dependent,
            scope,
            null_safe,
        } => {
            let mut fd = FunctionalDependency::new(determinant, dependent);
            for conjunct in scope {
                fd = fd.scoped(conjunct.clone());
            }
            if !null_safe {
                fd = fd.sql_matching();
            }
            (table, TableSchema::default().with_functional_dependency(fd))
        }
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
    // a parent the schema did not know becomes a table with unknown columns
    if let ProverFact::ForeignKey { parent, .. } = fact {
        schema.add_table(parent, TableSchema::default());
    }
}
