//! Assuming that the enabled assertions of a project pass, for a prover schema.
//!
//! A project refactor (consolidation, model reuse, the reduction) may let its proofs rest on a
//! declared key or NOT NULL column only when the admission policy authorizes declared facts
//! ([`AdmissionPolicy::authorized_facts`]). The prover does not say *which* fact a proof used, so
//! that authorization covers every fact of the schema at once. [`assume_active_assertions`]
//! therefore narrows the schema first: it keeps a unique key or NOT NULL column only when an
//! enabled assertion of the project states exactly that fact over every row, drops every other
//! fact the policy would otherwise authorize (a declaration alone, a fact stated only by a
//! disabled assertion, one whose `disabled` is computed, one stated only by an assertion that
//! goes away with the change, a [`WithheldFact`]), and only then authorizes declared facts.
//!
//! The result is still conditional: an assertion is a check that runs after the data is written,
//! and KumoSQL never runs it. Every fact assumed this way is listed by its `table: fact` name, and
//! the caller reports it as an assumption of the proof. A fact a contract records as violated
//! ([`WithheldFact`]) is removed in every mode, since a proof that rests on a known violation is
//! never wanted.
//!
//! Nothing here reads a file or runs a query.

use std::collections::{BTreeMap, BTreeSet};

use kumosql_analysis::assertion_facts::mine_pipeline;
use kumosql_facts::{Fact, Matching, Predicate};
use kumosql_pipeline::Pipeline;
use kumosql_prover::admission::AdmissionPolicy;
use kumosql_prover::{ProverSchema, TableSchema};
use serde_json::{json, Value};

/// A declared fact the caller knows is violated (for example a contract with a failed check):
/// no proof may rest on it, whatever the admission policy says.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WithheldFact {
    /// A unique key, by its columns in any order.
    Key { table: String, columns: Vec<String> },
    /// A NOT NULL column.
    NotNull { table: String, column: String },
}

/// `a` and `b` name the same table: equal once backticks and case are ignored, or one is the
/// other with more of its path (`p.shop.orders` and `shop.orders`).
pub fn same_table(a: &str, b: &str) -> bool {
    let clean = |t: &str| t.replace('`', "").to_lowercase();
    let (a, b) = (clean(a), clean(b));
    a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}"))
}

impl WithheldFact {
    /// Whether this is the key `columns` (`key`) or the NOT NULL column `columns[0]` of `table`.
    pub fn matches(&self, table: &str, key: bool, columns: &[String]) -> bool {
        match self {
            WithheldFact::Key {
                table: t,
                columns: c,
            } => {
                let mut want: Vec<String> = c.iter().map(|c| c.to_lowercase()).collect();
                let mut have: Vec<String> = columns.iter().map(|c| c.to_lowercase()).collect();
                want.sort();
                have.sort();
                key && same_table(t, table) && want == have
            }
            WithheldFact::NotNull { table: t, column } => {
                !key && same_table(t, table)
                    && columns.first().map(|c| c.to_lowercase()) == Some(column.to_lowercase())
            }
        }
    }
}

/// The unique keys (null-safe, every row) and NOT NULL columns (every row) the enabled
/// assertions of a project state, each with the models that state it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveAssertionFacts {
    /// `(table, sorted key columns)` -> models.
    pub unique: BTreeMap<(String, Vec<String>), BTreeSet<String>>,
    /// `(table, column)` -> models.
    pub not_null: BTreeMap<(String, String), BTreeSet<String>>,
}

impl ActiveAssertionFacts {
    /// The facts of `pipeline`'s enabled assertions, leaving out those a model in `gone` states
    /// (an assertion that the change removes stops checking anything). A uniqueness check that
    /// lets `NULL` keys repeat (SQL matching) does not establish a schema key, so it is left out.
    pub fn of(pipeline: &Pipeline, gone: &BTreeSet<String>) -> Self {
        let mut out = Self::default();
        for m in &mine_pipeline(pipeline).mined {
            if !m.status.is_enabled()
                || gone.contains(&m.origin.model)
                || m.origin.parent.as_ref().is_some_and(|p| gone.contains(p))
            {
                continue;
            }
            match &m.fact {
                Fact::Unique(f)
                    if f.scope.filter == Predicate::True && f.matching == Matching::NullSafe =>
                {
                    let mut cols: Vec<String> = f
                        .columns
                        .iter()
                        .map(|c| c.as_str().to_lowercase())
                        .collect();
                    cols.sort();
                    out.unique
                        .entry((f.scope.relation.as_str().to_lowercase(), cols))
                        .or_default()
                        .insert(m.origin.model.clone());
                }
                Fact::NotNull(f) if f.scope.filter == Predicate::True => {
                    out.not_null
                        .entry((
                            f.scope.relation.as_str().to_lowercase(),
                            f.column.as_str().to_lowercase(),
                        ))
                        .or_default()
                        .insert(m.origin.model.clone());
                }
                _ => {}
            }
        }
        out
    }

    fn key_models(&self, table: &str, columns: &[String]) -> Option<&BTreeSet<String>> {
        let mut cols: Vec<String> = columns.iter().map(|c| c.to_lowercase()).collect();
        cols.sort();
        self.unique
            .iter()
            .find(|((t, c), _)| *c == cols && same_table(t, table))
            .map(|(_, m)| m)
    }

    fn not_null_models(&self, table: &str, column: &str) -> Option<&BTreeSet<String>> {
        let column = column.to_lowercase();
        self.not_null
            .iter()
            .find(|((t, c), _)| *c == column && same_table(t, table))
            .map(|(_, m)| m)
    }
}

/// Add to `schema` the unique keys and NOT NULL columns the enabled assertions of `pipeline` state
/// that it does not hold yet. [`crate::pipeline_equivalence::prover_schema`] reads the assertions
/// in a model's own config; a `type: "assertion"` file over a declared source or another model
/// states a fact just as well, and only here does it reach the schema. An assertion a model of
/// `gone` owns adds nothing, and neither does one on a column its table does not have.
///
/// The facts are declared ones: a proof that rests on them is admitted only when the policy
/// authorizes declared facts, so call this only when it may ([`assume_active_assertions`] keeps
/// the ones it assumes and lists them).
pub fn add_active_assertions(
    pipeline: &Pipeline,
    schema: &mut ProverSchema,
    gone: &BTreeSet<String>,
) {
    let active = ActiveAssertionFacts::of(pipeline, gone);
    let fitting = |schema: &ProverSchema, table: &str| -> Option<String> {
        if let Some(key) = schema.tables.keys().find(|k| k.eq_ignore_ascii_case(table)) {
            return Some(key.clone());
        }
        let mut hits = schema.tables.keys().filter(|k| same_table(k, table));
        match (hits.next(), hits.next()) {
            (Some(key), None) => Some(key.clone()),
            (None, _) => Some(table.to_string()),
            // two tables fit the shorter name: which one the assertion checks is not known
            _ => None,
        }
    };
    let holds = |schema: &ProverSchema, key: &str, columns: &[String]| {
        schema.tables.get(key).is_none_or(|t| {
            t.columns.is_empty()
                || columns
                    .iter()
                    .all(|c| t.columns.iter().any(|have| have.eq_ignore_ascii_case(c)))
        })
    };
    for (table, columns) in active.unique.keys() {
        let Some(key) = fitting(schema, table).filter(|k| holds(schema, k, columns)) else {
            continue;
        };
        let known = schema.tables.get(&key).is_some_and(|t| {
            t.unique_keys.iter().any(|k| {
                let mut have: Vec<String> = k.iter().map(|c| c.to_lowercase()).collect();
                have.sort();
                have == *columns
            })
        });
        if !known {
            schema.add_table(
                &key,
                TableSchema::default().with_unique_key(columns.iter().map(String::as_str)),
            );
        }
    }
    for (table, column) in active.not_null.keys() {
        if let Some(key) =
            fitting(schema, table).filter(|k| holds(schema, k, std::slice::from_ref(column)))
        {
            schema.add_table(
                &key,
                TableSchema::default().with_not_null([column.as_str()]),
            );
        }
    }
}

/// The schema of `pipeline` for proofs under `admission`: with authorized declared facts, what the
/// project's `type: "assertion"` files state counts too ([`add_active_assertions`]).
pub fn admitted_schema(pipeline: &Pipeline, admission: AdmissionPolicy) -> ProverSchema {
    let mut schema = crate::pipeline_equivalence::prover_schema(pipeline);
    if admission.authorized_facts {
        add_active_assertions(pipeline, &mut schema, &BTreeSet::new());
    }
    schema
}

/// One fact of a narrowed schema and what became of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactOutcome {
    /// `table: key (a, b)` or `table: not null c`.
    pub fact: String,
    /// The enabled assertions that state it (empty for a declaration alone).
    pub assertions: Vec<String>,
    /// The premise text a proof records when it relies on the fact.
    pub premise: String,
    /// The read-only check of a unique key or NOT NULL column (`{sql, expect}`), when the
    /// policy requires one before a declared fact is admitted.
    pub check_sql: Option<Value>,
    /// The table, whether the fact is a key, and its columns (none for other kinds).
    pub check: Option<(String, bool, Vec<String>)>,
    /// `None`: kept (assumed when the policy was widened). Otherwise why it was removed:
    /// `failed_observation`, `declaration_only` or `not_assertion_backed`.
    pub withheld: Option<&'static str>,
}

/// What [`assume_active_assertions`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssumedSchema {
    /// The admission policy for the proofs: `authorized_facts` is set when some fact is assumed.
    pub admission: AdmissionPolicy,
    /// Every unique key and NOT NULL column of the schema and its outcome.
    pub facts: Vec<FactOutcome>,
    /// Whether the caller asked for the assumption.
    pub requested: bool,
}

/// The read-only query that finds a violation of the unique key `columns` (`key`) or the NOT
/// NULL column `columns[0]` of `table` (it returns a zero count when the fact holds), built by
/// [`kumosql_prover::assumption_checks`]: identifiers only, never data. `{sql, expect}`.
pub fn fact_check_sql(table: &str, key: bool, columns: &[String]) -> Option<Value> {
    use kumosql_prover::{Assumption, AssumptionCategory, CheckTarget, ContractFactCheck};
    let target = if key {
        CheckTarget::Unique {
            table: table.to_string(),
            columns: columns.to_vec(),
        }
    } else {
        CheckTarget::NotNull {
            table: table.to_string(),
            column: columns.first()?.clone(),
        }
    };
    let text = if key {
        format!("{table}: key ({})", columns.join(", "))
    } else {
        format!("{table}: not null {}", columns[0])
    };
    let assumption = Assumption::declared(
        AssumptionCategory::Data,
        "contract_declaration",
        Some(target.subject()),
        text.clone(),
    );
    let check = kumosql_prover::assumption_checks(
        &[assumption],
        None,
        None,
        &[ContractFactCheck { text, target }],
    )
    .into_iter()
    .next()?;
    Some(json!({"sql": check.sql?, "expect": check.expect}))
}

impl AssumedSchema {
    /// The facts assumed by an assertion (`table: fact`).
    pub fn assumed(&self) -> Vec<String> {
        if !self.admission.authorized_facts || !self.requested {
            return Vec::new();
        }
        self.facts
            .iter()
            .filter(|f| f.withheld.is_none() && !f.assertions.is_empty())
            .map(|f| f.fact.clone())
            .collect()
    }

    /// The assumed facts whose premise is among a proof's `assumptions`.
    pub fn relied_on<'a>(&'a self, assumptions: &'a [String]) -> Vec<&'a FactOutcome> {
        if !self.admission.authorized_facts || !self.requested {
            return Vec::new();
        }
        self.facts
            .iter()
            .filter(|f| {
                f.withheld.is_none()
                    && !f.assertions.is_empty()
                    && assumptions.iter().any(|a| a.contains(&f.premise))
            })
            .collect()
    }

    /// The `fact_dependencies` of a report: each assumed fact the proof relied on and the
    /// assertions that state it.
    pub fn dependencies(&self, assumptions: &[String]) -> Vec<Value> {
        self.relied_on(assumptions)
            .into_iter()
            .map(|f| {
                json!({
                    "fact": f.fact,
                    "premise": f.premise,
                    "assertions": f.assertions,
                    "admitted_as": "assumed_passing_assertion",
                })
            })
            .collect()
    }

    /// One assumption line per assumed fact a proof with these `assumptions` relied on, naming
    /// its assertions.
    pub fn assumption_lines(&self, assumptions: &[String]) -> Vec<String> {
        self.relied_on(assumptions)
            .into_iter()
            .map(|f| {
                format!(
                    "assumed to pass: the enabled assertion{} {} that state{} {} (not checked by KumoSQL)",
                    if f.assertions.len() == 1 { "" } else { "s" },
                    f.assertions.join(", "),
                    if f.assertions.len() == 1 { "s" } else { "" },
                    f.fact
                )
            })
            .collect()
    }

    /// How a proof with these `assumptions` stands: `unresolved` when not `proved`,
    /// `conditional` when it rests on a declared fact (assumed or authorized) or on a stable
    /// selection, `scoped` when it holds only where both sides succeed and the policy accepts
    /// that, `unconditional` otherwise.
    pub fn proof_outcome(&self, proved: bool, assumptions: &[String]) -> &'static str {
        let errors = kumosql_prover::canonical::ERRORS_ASSUMPTION;
        if !proved {
            "unresolved"
        } else if assumptions.iter().any(|a| {
            let lower = a.to_lowercase();
            a.contains("(declared") || lower.contains("limit") || lower.contains("tie")
        }) {
            "conditional"
        } else if self.admission.accept_error_scope && assumptions.iter().any(|a| a == errors) {
            "scoped"
        } else {
            "unconditional"
        }
    }

    /// Attach the read-only check of every unique key and NOT NULL column still in the schema,
    /// for a policy that requires a passing check before a declared fact is admitted.
    pub fn attach_checks(&mut self) {
        for f in self.facts.iter_mut().filter(|f| f.withheld.is_none()) {
            f.check_sql = f
                .check
                .as_ref()
                .and_then(|(table, key, columns)| fact_check_sql(table, *key, columns));
        }
    }

    /// The `fact_admission` member of a report.
    pub fn to_json(&self) -> Value {
        let checks: Vec<Value> = self
            .facts
            .iter()
            .filter_map(|f| {
                f.check_sql
                    .as_ref()
                    .map(|c| json!({"fact": f.fact, "check_sql": c}))
            })
            .collect();
        json!({
            "assume_assertions": self.requested,
            "authorized_facts": self.admission.authorized_facts,
            "accept_error_scope": self.admission.accept_error_scope,
            "assumed": self.assumed(),
            "withheld": self.facts.iter().filter_map(|f| f.withheld.map(|why| json!({"fact": f.fact, "reason": why}))).collect::<Vec<_>>(),
            "check_sql": !checks.is_empty(),
            "checks": checks,
        })
    }
}

/// Narrow `schema` for proofs over `pipeline` (see the module documentation).
///
/// * Every fact matching `withheld` is removed.
/// * With `assume` and no `admission.authorized_facts`: when some unique key or NOT NULL column
///   of the schema is stated by an enabled assertion that no model of `gone` owns, every other
///   key, NOT NULL, no-NaN, scoped key and foreign key is removed and `authorized_facts` is set.
///   With no such fact nothing else changes and nothing is authorized.
pub fn assume_active_assertions(
    pipeline: &Pipeline,
    schema: &mut ProverSchema,
    gone: &BTreeSet<String>,
    withheld: &[WithheldFact],
    assume: bool,
    admission: AdmissionPolicy,
) -> AssumedSchema {
    let active = ActiveAssertionFacts::of(pipeline, gone);
    let mut facts = Vec::new();
    for (table, t) in schema.tables.iter_mut() {
        let mut keep_keys = Vec::new();
        for key in std::mem::take(&mut t.unique_keys) {
            let name = format!("{table}: key ({})", key.join(", "));
            let models: Vec<String> = active
                .key_models(table, &key)
                .map(|m| m.iter().cloned().collect())
                .unwrap_or_default();
            let failed = withheld.iter().any(|w| w.matches(table, true, &key));
            facts.push(FactOutcome {
                fact: name,
                assertions: models,
                premise: format!("({}) is unique in {table} (declared key)", key.join(", ")),
                withheld: failed.then_some("failed_observation"),
                check_sql: None,
                check: Some((table.clone(), true, key.clone())),
            });
            if !failed {
                keep_keys.push(key);
            }
        }
        t.unique_keys = keep_keys;
        let mut keep_nn = Vec::new();
        for column in std::mem::take(&mut t.not_null) {
            let name = format!("{table}: not null {column}");
            let models: Vec<String> = active
                .not_null_models(table, &column)
                .map(|m| m.iter().cloned().collect())
                .unwrap_or_default();
            let failed = withheld
                .iter()
                .any(|w| w.matches(table, false, std::slice::from_ref(&column)));
            facts.push(FactOutcome {
                fact: name,
                assertions: models,
                premise: format!("{table}.{column} is NOT NULL (declared)"),
                withheld: failed.then_some("failed_observation"),
                check_sql: None,
                check: Some((table.clone(), false, vec![column.clone()])),
            });
            if !failed {
                keep_nn.push(column);
            }
        }
        t.not_null = keep_nn;
    }
    let mut admission = admission;
    let any_assumed = facts
        .iter()
        .any(|f| f.withheld.is_none() && !f.assertions.is_empty());
    if assume && !admission.authorized_facts && any_assumed {
        // the authorization covers the whole schema: leave in it only what an assertion states
        let backed: BTreeSet<String> = facts
            .iter()
            .filter(|f| f.withheld.is_none() && !f.assertions.is_empty())
            .map(|f| f.fact.clone())
            .collect();
        for f in facts.iter_mut().filter(|f| f.withheld.is_none()) {
            if !backed.contains(&f.fact) {
                f.withheld = Some("declaration_only");
            }
        }
        for (table, t) in schema.tables.iter_mut() {
            t.unique_keys
                .retain(|k| backed.contains(&format!("{table}: key ({})", k.join(", "))));
            t.not_null
                .retain(|c| backed.contains(&format!("{table}: not null {c}")));
            for fk in std::mem::take(&mut t.foreign_keys) {
                facts.push(FactOutcome {
                    fact: format!(
                        "{table}: foreign key ({}) references {}",
                        fk.columns.join(", "),
                        fk.parent
                    ),
                    assertions: Vec::new(),
                    premise: String::new(),
                    check_sql: None,
                    check: None,
                    withheld: Some("not_assertion_backed"),
                });
            }
            for c in std::mem::take(&mut t.not_nan) {
                facts.push(FactOutcome {
                    fact: format!("{table}: not nan {c}"),
                    assertions: Vec::new(),
                    premise: String::new(),
                    check_sql: None,
                    check: None,
                    withheld: Some("not_assertion_backed"),
                });
            }
            for k in std::mem::take(&mut t.scoped_unique_keys) {
                facts.push(FactOutcome {
                    fact: k.text(table),
                    assertions: Vec::new(),
                    premise: String::new(),
                    check_sql: None,
                    check: None,
                    withheld: Some("not_assertion_backed"),
                });
            }
        }
        admission.authorized_facts = true;
    }
    AssumedSchema {
        admission,
        facts,
        requested: assume,
    }
}
