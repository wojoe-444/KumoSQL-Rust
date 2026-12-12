//! From admitted facts to the prover.
//!
//! [`ProverBridge::build`] runs [`kumosql_facts::admit`] under a caller-chosen
//! [`SelectionPolicy`] and sorts every fact of the graph into exactly one of:
//!
//! * **converted**: admitted, and its meaning is *exactly* what a [`ProverSchema`] fact means
//!   (a `NOT NULL` column, a unique key, a foreign key, a functional dependency with its scope). [`ProverBridge::apply`] writes these
//!   into a schema; this one function is the conversion both `compare_queries` and the
//!   pipeline prover use.
//! * **carried**: admitted, but the schema cannot say it without changing its meaning (a scoped
//!   fact, a row predicate, a custom fact). The fact stays available,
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
//! assumption list. Under the [exploratory](kumosql_facts::PolicyKind::Exploratory) policy
//! nothing is authorized: every note says so.
//!
//! No clock, file or network is touched.

use std::collections::BTreeSet;

use kumosql_facts::{
    admit, AdmissionContext, AdmissionReport, Assumption, CmpOp, Conditions, EvidenceTable, Fact,
    FactGraph, FactId, Matching, PolicyKind, Predicate, Reason, ReasonCode, SelectionPolicy,
    Status, Term, Value,
};
use kumosql_prover::schema::normalize_table_key;
use kumosql_prover::{FunctionalDependency, ProverSchema, TableSchema};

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
    /// The warehouse enforces it.
    Enforced,
    /// A passing, fresh, applicable check of exactly this fact.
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
    pub conditions: Vec<Conditions>,
}

impl ConvertedFact {
    /// True when some alternative assumes nothing and the policy authorizes proofs.
    pub fn unconditional(&self) -> bool {
        self.conditions.iter().any(Conditions::is_unconditional)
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
    /// The schema has no row predicates.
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
    /// Facts that could not be written (an ambiguous table spelling).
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
}

impl ProverBridge {
    /// Admits `graph` under `policy` and sorts every fact. Pure and deterministic.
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
            match classify(fact) {
                Ok(target) => converted.push(ConvertedFact {
                    fact: decision.fact.clone(),
                    description: decision.description.clone(),
                    target,
                    support,
                    labels,
                    conditions: decision.conditions.clone(),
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
                }),
            }
        }
        Self {
            report,
            converted,
            carried,
            excluded,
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
    /// A table is found the way the prover finds it: its normalized dotted name, or the one table
    /// that has the name as a suffix (or the other way round). A name that fits **two** tables
    /// is left unresolved, never guessed. A name that fits none is registered as a new table with
    /// unknown columns, so a standalone schema can be built from contracts alone. The same
    /// fact written twice changes nothing.
    pub fn apply(&self, schema: &mut ProverSchema) -> ApplyReport {
        let mut report = ApplyReport::default();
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
                ProverFact::FunctionalDependency {
                    table,
                    determinant,
                    dependent,
                    scope,
                    null_safe,
                } => resolve(schema, table).map(|table| ProverFact::FunctionalDependency {
                    table,
                    determinant: determinant.clone(),
                    dependent: dependent.clone(),
                    scope: scope.clone(),
                    null_safe: *null_safe,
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

fn support_of(reasons: &[Reason]) -> Support {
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
        other => out.push(predicate_sql(other)?),
    }
    Some(())
}

fn predicate_sql(p: &Predicate) -> Option<String> {
    Some(match p {
        Predicate::True => "TRUE".to_owned(),
        Predicate::False => "FALSE".to_owned(),
        Predicate::Compare { cmp, left, right } => {
            let (l, r) = (term_sql(left)?, term_sql(right)?);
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
        Predicate::IsNull { term } => format!("{} IS NULL", term_sql(term)?),
        Predicate::In { term, values } => {
            if values.is_empty() {
                return None;
            }
            let list: Option<Vec<String>> = values.iter().map(value_sql).collect();
            format!("{} IN ({})", term_sql(term)?, list?.join(", "))
        }
        Predicate::Not { operand } => format!("NOT ({})", predicate_sql(operand)?),
        Predicate::And { operands } => {
            if operands.is_empty() {
                return Some("TRUE".to_owned());
            }
            let parts: Option<Vec<String>> = operands.iter().map(predicate_sql).collect();
            format!("({})", parts?.join(" AND "))
        }
        Predicate::Or { operands } => {
            if operands.is_empty() {
                return Some("FALSE".to_owned());
            }
            let parts: Option<Vec<String>> = operands.iter().map(predicate_sql).collect();
            format!("({})", parts?.join(" OR "))
        }
    })
}

fn term_sql(t: &Term) -> Option<String> {
    match t {
        Term::Column { name } => {
            let n = name.as_str();
            if n.is_empty() || n.chars().any(char::is_control) {
                return None;
            }
            Some(format!("`{}`", n.replace('\\', "\\\\").replace('`', "\\`")))
        }
        Term::Value { value } => value_sql(value),
    }
}

fn value_sql(v: &Value) -> Option<String> {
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
fn classify(fact: &Fact) -> Result<ProverFact, (CarryReason, String)> {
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
        Fact::RowPredicate(_) => Err((
            CarryReason::RowPredicate,
            "the schema has no row predicates".to_owned(),
        )),
        Fact::Custom(c) => Err((
            CarryReason::Custom,
            format!("the schema does not know the custom kind `{}`", c.kind),
        )),
        _ => Err((CarryReason::Other, "an unknown fact kind".to_owned())),
    }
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
