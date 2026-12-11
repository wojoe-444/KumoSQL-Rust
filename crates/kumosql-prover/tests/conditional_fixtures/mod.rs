//! Adversarial fixtures for conditional SQL proofs: a data-driven corpus plus a runner.
//!
//! Read `README.md` next to this file first. In short: every case in
//! `tests/fixtures/conditional_proofs.json` is one proposed rewrite (`original` -> `proposed`), the
//! premises it needs, and small databases that show what happens with and without each premise.
//! [`run_case`] re-derives everything the fixture claims by executing it with the in-repo
//! evaluator (`kumosql_prover::eval`), so a mislabelled fixture fails instead of misleading a rule.
//!
//! Import it from another test target with
//!
//! ```ignore
//! #[path = "conditional_fixtures/mod.rs"]
//! mod conditional_fixtures;
//! ```
//!
//! Nothing here touches a warehouse, the network or `kumosql-eval`/DuckDB: the only execution
//! engine is the bounded evaluator inside `kumosql-prover`, so the corpus runs anywhere
//! `cargo test -p kumosql-prover` does. Diagnostics carry fixture data (tiny synthetic rows) only.

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use kumosql_prover::eval::{bag_difference, evaluate_sql, Database, EvalError, Relation, Table};
use kumosql_prover::{
    prove_equivalent, EquivalenceStatus, ProveOptions, ProverSchema, Value as SqlValue,
};
use serde::Deserialize;
use serde_json::Value as Json;

/// The corpus shipped with the crate.
pub const CORPUS_JSON: &str = include_str!("../fixtures/conditional_proofs.json");

/// The only format version this module reads.
pub const FORMAT_VERSION: u32 = 1;

// ---------------------------------------------------------------------------------------------
// fixture format
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Corpus {
    pub format_version: u32,
    pub description: String,
    pub cases: Vec<Case>,
}

/// Why the case exists. Every category must stay covered (see `conditional_proofs.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// A functional dependency holds on a bag that contains duplicate identical rows.
    FdDuplicateRows,
    /// Keys and foreign keys with nullable components (NULL-safe versus SQL-`UNIQUE` semantics).
    NullableCompositeKey,
    /// The relationship is scoped by a filter on the parent (or only the child is filtered).
    FilteredParent,
    /// A join can multiply rows: uniqueness versus coverage versus mutual inclusion.
    Fanout,
    /// `UNION` branches that are disjoint, or only look disjoint, with duplicates inside a branch.
    DisjointBranches,
    /// Null-extended rows of an outer join and facts about the null-supplying side.
    OuterJoinNullExtension,
    /// Empty tables, empty groups and tables whose rows do not satisfy a filter.
    EmptyInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Validity {
    /// The rewrite is equivalent on every database that satisfies all premises.
    Valid,
    /// Some database satisfies all stated premises and the two queries differ on it.
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiseKind {
    FunctionalDependency,
    UniqueKey,
    NotNull,
    Inclusion,
    Disjointness,
    Cardinality,
    RowCondition,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rewrite {
    pub original: String,
    pub proposed: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableDecl {
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Premise {
    pub id: String,
    pub kind: PremiseKind,
    /// The fact in words, including its NULL and duplicate semantics.
    pub description: String,
    /// Returns zero rows exactly when the premise holds on a database. This is the executable
    /// meaning of the premise; the runner uses it to check every instance's `violates` list.
    pub violation_sql: String,
    /// `true` when dropping this premise must change the result on some instance (a witness).
    /// `false` documents a premise the rewrite does not need on the corpus databases.
    #[serde(default = "yes")]
    pub necessary: bool,
    /// Required when `necessary` is false: why the premise is listed anyway.
    #[serde(default)]
    pub unnecessary_reason: Option<String>,
    /// `true` when the fact is also declared in the case's `prover_schema`.
    #[serde(default)]
    pub in_prover_schema: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Satisfies every premise; the queries agree. Shows the premises are not vacuous.
    Support,
    /// Violates at least one premise and the queries differ: the witness for the dropped premise.
    Witness,
    /// Satisfies every premise and the queries differ: the rewrite is invalid under the premises.
    Counterexample,
    /// Anything else (for example a violated premise that does not matter). Bags are still checked.
    Edge,
}

pub type JsonRows = Vec<Vec<Json>>;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instance {
    pub id: String,
    pub role: Role,
    pub note: String,
    /// Table name -> rows (JSON `null`, booleans, integers, floats and strings). A declared table
    /// that is missing here is empty.
    pub tables: BTreeMap<String, JsonRows>,
    /// The premises this database violates, by id. Everything else must hold; the runner checks
    /// the list against each premise's `violation_sql`.
    #[serde(default)]
    pub violates: Vec<String>,
    /// The expected result bag of `rewrite.original` (row order is irrelevant). Required unless the
    /// case is declared unsupported.
    #[serde(default)]
    pub original: Option<JsonRows>,
    /// The expected result bag of `rewrite.proposed`.
    #[serde(default)]
    pub proposed: Option<JsonRows>,
}

/// What the in-repo evaluator is expected to do with the case.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExecutionExpectation {
    /// Both queries and every premise check run; the expected bags are asserted.
    #[default]
    Supported,
    /// The evaluator is expected to refuse (`EvalError::Unsupported`) with a message containing
    /// `reason_contains`. Such a case is reported as [`Outcome::Unsupported`], never as verified.
    Unsupported { reason_contains: String },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    pub id: String,
    pub title: String,
    pub category: Category,
    pub validity: Validity,
    /// Why the rewrite is (in)valid, in one or two sentences.
    pub why: String,
    /// Rule families that should consume the case (free-form tags such as `inclusion_join`).
    #[serde(default)]
    pub rule_families: Vec<String>,
    pub rewrite: Rewrite,
    pub tables: BTreeMap<String, TableDecl>,
    pub premises: Vec<Premise>,
    pub instances: Vec<Instance>,
    /// A `ProverSchema` JSON (`{"tables": {...}}`) holding the premises that the current prover
    /// understands (`in_prover_schema: true`).
    #[serde(default)]
    pub prover_schema: Option<Json>,
    #[serde(default)]
    pub execution: ExecutionExpectation,
}

impl Corpus {
    pub fn case(&self, id: &str) -> Option<&Case> {
        self.cases.iter().find(|c| c.id == id)
    }

    pub fn in_category(&self, category: Category) -> impl Iterator<Item = &Case> {
        self.cases.iter().filter(move |c| c.category == category)
    }

    pub fn for_rule_family<'a>(&'a self, family: &'a str) -> impl Iterator<Item = &'a Case> {
        self.cases
            .iter()
            .filter(move |c| c.rule_families.iter().any(|f| f == family))
    }
}

/// Parse and structurally validate the corpus shipped with the crate.
pub fn load_corpus() -> Corpus {
    parse_corpus(CORPUS_JSON).expect("tests/fixtures/conditional_proofs.json is valid")
}

pub fn parse_corpus(text: &str) -> Result<Corpus, String> {
    let corpus: Corpus = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if corpus.format_version != FORMAT_VERSION {
        return Err(format!(
            "format_version {} (this reader understands {FORMAT_VERSION})",
            corpus.format_version
        ));
    }
    let mut seen = BTreeSet::new();
    for case in &corpus.cases {
        if !seen.insert(case.id.clone()) {
            return Err(format!("duplicate case id {}", case.id));
        }
        let problems = case.structure_problems();
        if !problems.is_empty() {
            return Err(format!("{}: {}", case.id, problems.join("; ")));
        }
    }
    Ok(corpus)
}

// ---------------------------------------------------------------------------------------------
// building databases and rows
// ---------------------------------------------------------------------------------------------

fn sql_value(v: &Json) -> Result<SqlValue, String> {
    Ok(match v {
        Json::Null => SqlValue::Null,
        Json::Bool(b) => SqlValue::Bool(*b),
        Json::Number(n) => match n.as_i64() {
            Some(i) => SqlValue::Int(i),
            None => SqlValue::Float(n.as_f64().ok_or_else(|| format!("bad number {n}"))?),
        },
        Json::String(s) => SqlValue::Str(s.clone()),
        other => return Err(format!("unsupported fixture value {other}")),
    })
}

fn sql_rows(rows: &JsonRows) -> Result<Vec<Vec<SqlValue>>, String> {
    rows.iter()
        .map(|r| r.iter().map(sql_value).collect())
        .collect()
}

impl Case {
    /// The in-memory database of one instance.
    pub fn database(&self, instance: &Instance) -> Result<Database, String> {
        let mut db = Database::new();
        for (name, decl) in &self.tables {
            let rows = match instance.tables.get(name) {
                Some(rows) => sql_rows(rows)?,
                None => Vec::new(),
            };
            for row in &rows {
                if row.len() != decl.columns.len() {
                    return Err(format!(
                        "instance {}: a row of {name} has {} values, expected {}",
                        instance.id,
                        row.len(),
                        decl.columns.len()
                    ));
                }
            }
            db.insert(
                name,
                Table {
                    columns: decl.columns.clone(),
                    rows,
                },
            );
        }
        Ok(db)
    }

    pub fn premise_ids(&self) -> Vec<&str> {
        self.premises.iter().map(|p| p.id.as_str()).collect()
    }

    /// The prover schema of the case, when it declares one.
    pub fn prover_schema(&self) -> Option<ProverSchema> {
        let json = self.prover_schema.as_ref()?;
        Some(ProverSchema::from_json(&json.to_string()).expect("prover_schema is valid"))
    }

    /// Whether every premise is declared in `prover_schema`, so the prover is given the whole
    /// premise set (a proof or a refutation under a strict subset says nothing about the case).
    pub fn schema_is_complete(&self) -> bool {
        self.prover_schema.is_some() && self.premises.iter().all(|p| p.in_prover_schema)
    }

    /// Checks that need no execution.
    pub fn structure_problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let premise_ids: BTreeSet<&str> = self.premises.iter().map(|p| p.id.as_str()).collect();
        if premise_ids.len() != self.premises.len() {
            out.push("duplicate premise id".into());
        }
        if self.id.trim().is_empty() || self.why.trim().is_empty() {
            out.push("id and why must not be empty".into());
        }
        if self.validity == Validity::Valid && self.premises.is_empty() {
            out.push("a valid conditional case needs at least one premise".into());
        }
        let mut instance_ids = BTreeSet::new();
        for i in &self.instances {
            if !instance_ids.insert(i.id.as_str()) {
                out.push(format!("duplicate instance id {}", i.id));
            }
            for v in &i.violates {
                if !premise_ids.contains(v.as_str()) {
                    out.push(format!("instance {} violates unknown premise {v}", i.id));
                }
            }
            for t in i.tables.keys() {
                if !self.tables.contains_key(t) {
                    out.push(format!("instance {} fills undeclared table {t}", i.id));
                }
            }
            if self.supported() && (i.original.is_none() || i.proposed.is_none()) {
                out.push(format!(
                    "instance {} must declare both expected bags (or the case must be unsupported)",
                    i.id
                ));
            }
            match i.role {
                Role::Support | Role::Counterexample if !i.violates.is_empty() => out.push(
                    format!("instance {}: {:?} must satisfy every premise", i.id, i.role),
                ),
                Role::Witness if i.violates.is_empty() => {
                    out.push(format!("instance {}: a witness violates a premise", i.id))
                }
                _ => {}
            }
        }
        for p in &self.premises {
            if !p.necessary && p.unnecessary_reason.as_deref().unwrap_or("").is_empty() {
                out.push(format!(
                    "premise {} is not necessary: say why in unnecessary_reason",
                    p.id
                ));
            }
            if p.in_prover_schema && self.prover_schema.is_none() {
                out.push(format!(
                    "premise {} claims in_prover_schema without a prover_schema",
                    p.id
                ));
            }
        }
        match self.validity {
            Validity::Valid => {
                if !self.instances.iter().any(|i| i.role == Role::Support) {
                    out.push("a valid case needs a support instance (non-vacuous premises)".into());
                }
                if self
                    .instances
                    .iter()
                    .any(|i| i.role == Role::Counterexample)
                {
                    out.push("a valid case has no counterexample".into());
                }
                for p in self.premises.iter().filter(|p| p.necessary) {
                    let witnessed = self.instances.iter().any(|i| {
                        i.role == Role::Witness && i.violates == std::slice::from_ref(&p.id)
                    });
                    if !witnessed {
                        out.push(format!(
                            "necessary premise {} has no witness violating exactly it",
                            p.id
                        ));
                    }
                }
            }
            Validity::Invalid => {
                if !self
                    .instances
                    .iter()
                    .any(|i| i.role == Role::Counterexample)
                {
                    out.push("an invalid case needs a counterexample instance".into());
                }
            }
        }
        if let Some(schema) = &self.prover_schema {
            if let Err(e) = ProverSchema::from_json(&schema.to_string()) {
                out.push(format!("prover_schema: {e}"));
            }
        }
        out
    }

    fn supported(&self) -> bool {
        matches!(self.execution, ExecutionExpectation::Supported)
    }
}

// ---------------------------------------------------------------------------------------------
// execution
// ---------------------------------------------------------------------------------------------

/// What executing one query on one instance did.
#[derive(Debug, Clone, PartialEq)]
pub enum Execution {
    Rows(Vec<Vec<SqlValue>>),
    /// The evaluator refuses the query. This is not a result: nothing about it is verified.
    Unsupported(String),
    /// The query raised a runtime error on this instance.
    Error(String),
}

impl Execution {
    fn from(result: Result<Relation, EvalError>) -> Execution {
        match result {
            Ok(r) => Execution::Rows(r.rows),
            Err(EvalError::Unsupported(m)) => Execution::Unsupported(m),
            Err(EvalError::Runtime(m)) => Execution::Error(m),
        }
    }

    pub fn rows(&self) -> Option<&Vec<Vec<SqlValue>>> {
        match self {
            Execution::Rows(r) => Some(r),
            _ => None,
        }
    }
}

/// One instance, executed.
#[derive(Debug, Clone)]
pub struct ExecutedInstance {
    pub id: String,
    /// Premises whose `violation_sql` returned rows; `None` when a check could not run.
    pub violated: Option<BTreeSet<String>>,
    pub original: Execution,
    pub proposed: Execution,
}

impl ExecutedInstance {
    /// Whether the two queries returned the same bag; `None` unless both really ran.
    pub fn results_equal(&self) -> Option<bool> {
        let (a, b) = (self.original.rows()?, self.proposed.rows()?);
        let (only_a, only_b) = bag_diff(a, b);
        Some(only_a.is_empty() && only_b.is_empty())
    }
}

fn relation(rows: &[Vec<SqlValue>]) -> Relation {
    Relation {
        columns: Vec::new(),
        rows: rows.to_vec(),
    }
}

/// Rows only in `a` and rows only in `b`, as bags.
pub fn bag_diff(
    a: &[Vec<SqlValue>],
    b: &[Vec<SqlValue>],
) -> (Vec<Vec<SqlValue>>, Vec<Vec<SqlValue>>) {
    bag_difference(&relation(a), &relation(b))
}

/// Execute every instance of a case with the in-repo evaluator.
pub fn execute_case(case: &Case) -> Result<Vec<ExecutedInstance>, String> {
    let mut out = Vec::new();
    for instance in &case.instances {
        let db = case.database(instance)?;
        let mut violated = Some(BTreeSet::new());
        for p in &case.premises {
            match Execution::from(evaluate_sql(&p.violation_sql, &db)) {
                Execution::Rows(rows) => {
                    if !rows.is_empty() {
                        if let Some(set) = violated.as_mut() {
                            set.insert(p.id.clone());
                        }
                    }
                }
                other => {
                    return Err(format!(
                        "premise {} check could not run on instance {}: {other:?} (premise checks \
                         must always be executable)",
                        p.id, instance.id
                    ))
                }
            }
        }
        out.push(ExecutedInstance {
            id: instance.id.clone(),
            violated,
            original: Execution::from(evaluate_sql(&case.rewrite.original, &db)),
            proposed: Execution::from(evaluate_sql(&case.rewrite.proposed, &db)),
        });
    }
    Ok(out)
}

impl Case {
    /// Instances (by id) that satisfy every premise in `premises` yet make the two queries
    /// differ: the evidence against a rule that admits this rewrite while relying on only those
    /// premises. Computed from executed results, never from the declared roles. Empty means the
    /// corpus has no refutation of that premise set; it does not prove the rule sound.
    pub fn refuting_instances(
        &self,
        executed: &[ExecutedInstance],
        premises: &[&str],
    ) -> Vec<String> {
        executed
            .iter()
            .filter(|e| {
                e.results_equal() == Some(false)
                    && e.violated
                        .as_ref()
                        .is_some_and(|v| premises.iter().all(|p| !v.contains(*p)))
            })
            .map(|e| e.id.clone())
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------
// checking a case
// ---------------------------------------------------------------------------------------------

/// How a case ended. Only [`Outcome::Verified`] means the fixture's claims were checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every claim of the fixture was re-derived by execution.
    Verified,
    /// The fixture declares the case unsupported and the evaluator refused, as declared. Nothing
    /// about the rewrite is verified; the case is reported separately and never counted as a pass.
    Unsupported { reasons: Vec<String> },
    /// The fixture and the execution disagree, or the corpus is malformed.
    Failed { problems: Vec<String> },
}

#[derive(Debug, Clone)]
pub struct CaseReport {
    pub id: String,
    pub outcome: Outcome,
    /// What the current prover said (supported cases only).
    pub prover: Option<ProverObservation>,
}

/// What `prove_equivalent` says about the case today. Informational: soundness violations are
/// reported as failures, everything else is data for rule authors.
#[derive(Debug, Clone)]
pub struct ProverObservation {
    pub without_premises: EquivalenceStatus,
    pub with_premises: Option<EquivalenceStatus>,
}

fn status_name(s: EquivalenceStatus) -> &'static str {
    match s {
        EquivalenceStatus::Proven => "proven",
        EquivalenceStatus::NotEquivalent => "not_equivalent",
        EquivalenceStatus::Unknown => "unknown",
    }
}

impl ProverObservation {
    pub fn describe(&self) -> String {
        format!(
            "no premises: {}; with premises: {}",
            status_name(self.without_premises),
            self.with_premises.map_or("n/a", status_name)
        )
    }
}

/// Check one case end to end.
pub fn run_case(case: &Case) -> CaseReport {
    let failed = |problems: Vec<String>| CaseReport {
        id: case.id.clone(),
        outcome: Outcome::Failed { problems },
        prover: None,
    };
    let structure = case.structure_problems();
    if !structure.is_empty() {
        return failed(structure);
    }
    let executed = match execute_case(case) {
        Ok(e) => e,
        Err(e) => return failed(vec![e]),
    };

    let mut problems = Vec::new();
    let mut unsupported = Vec::new();
    let mut errors = Vec::new();

    for (instance, run) in case.instances.iter().zip(&executed) {
        // premise labels: declared `violates` must equal what the violation SQL says
        let declared: BTreeSet<String> = instance.violates.iter().cloned().collect();
        if let Some(actual) = &run.violated {
            if *actual != declared {
                problems.push(format!(
                    "instance {}: declared violates {declared:?}, violation_sql says {actual:?}",
                    instance.id
                ));
            }
        }
        for (side, execution, expected) in [
            ("original", &run.original, &instance.original),
            ("proposed", &run.proposed, &instance.proposed),
        ] {
            match execution {
                Execution::Unsupported(m) => {
                    unsupported.push(format!("instance {} {side}: {m}", instance.id))
                }
                Execution::Error(m) => errors.push(format!(
                    "instance {} {side} raised a runtime error: {m}",
                    instance.id
                )),
                Execution::Rows(actual) => {
                    let Some(expected) = expected else { continue };
                    match sql_rows(expected) {
                        Err(e) => problems.push(format!("instance {} {side}: {e}", instance.id)),
                        Ok(expected) => {
                            let (extra, missing) = bag_diff(actual, &expected);
                            if !extra.is_empty() || !missing.is_empty() {
                                problems.push(format!(
                                    "instance {} {side}: result bag differs from the fixture \
                                     (evaluator-only rows {extra:?}, fixture-only rows {missing:?})",
                                    instance.id
                                ));
                            }
                        }
                    }
                }
            }
        }
        // roles are claims about the executed results
        if let Some(equal) = run.results_equal() {
            let ok = match instance.role {
                Role::Support => equal,
                Role::Witness | Role::Counterexample => !equal,
                Role::Edge => true,
            };
            if !ok {
                problems.push(format!(
                    "instance {} is a {:?} but the queries {} on it",
                    instance.id,
                    instance.role,
                    if equal { "agree" } else { "differ" }
                ));
            }
        }
    }
    problems.extend(errors);

    match (&case.execution, unsupported.is_empty()) {
        (ExecutionExpectation::Supported, false) => problems.push(format!(
            "the evaluator refused a query the fixture declares supported: {unsupported:?}. \
             Never leave this silent: declare `execution: unsupported` with the reason, or \
             rewrite the case"
        )),
        (ExecutionExpectation::Unsupported { .. }, true) => problems.push(
            "the fixture declares `execution: unsupported` but the evaluator ran every query; \
             remove the declaration so the case is verified"
                .into(),
        ),
        (ExecutionExpectation::Unsupported { reason_contains }, false) => {
            if !unsupported.iter().any(|m| m.contains(reason_contains)) {
                problems.push(format!(
                    "unsupported, but not for the declared reason {reason_contains:?}: {unsupported:?}"
                ));
            }
        }
        (ExecutionExpectation::Supported, true) => {}
    }

    if !problems.is_empty() {
        return failed(problems);
    }
    if !unsupported.is_empty() {
        return CaseReport {
            id: case.id.clone(),
            outcome: Outcome::Unsupported {
                reasons: unsupported,
            },
            prover: None,
        };
    }

    // case-level claims, from executed results
    let all: Vec<&str> = case.premise_ids();
    match case.validity {
        Validity::Valid => {
            let refuting = case.refuting_instances(&executed, &all);
            if !refuting.is_empty() {
                problems.push(format!(
                    "valid case, but instances {refuting:?} satisfy every premise and differ"
                ));
            }
            for p in case.premises.iter().filter(|p| p.necessary) {
                let others: Vec<&str> = all.iter().copied().filter(|q| *q != p.id).collect();
                let witnesses: Vec<String> = case
                    .refuting_instances(&executed, &others)
                    .into_iter()
                    .filter(|id| {
                        executed
                            .iter()
                            .find(|e| e.id == *id)
                            .and_then(|e| e.violated.as_ref())
                            .is_some_and(|v| v.len() == 1 && v.contains(&p.id))
                    })
                    .collect();
                if witnesses.is_empty() {
                    problems.push(format!(
                        "dropping premise {} changes no instance's result: it has no executed witness",
                        p.id
                    ));
                }
            }
        }
        Validity::Invalid => {
            if case.refuting_instances(&executed, &all).is_empty() {
                problems.push(
                    "invalid case, but no instance satisfying every premise makes the queries differ"
                        .into(),
                );
            }
        }
    }

    // the current prover must never contradict executed evidence
    let prover = observe_prover(case, &executed, &mut problems);

    if problems.is_empty() {
        CaseReport {
            id: case.id.clone(),
            outcome: Outcome::Verified,
            prover: Some(prover),
        }
    } else {
        failed(problems)
    }
}

fn observe_prover(
    case: &Case,
    executed: &[ExecutedInstance],
    problems: &mut Vec<String>,
) -> ProverObservation {
    let differs_somewhere = executed.iter().any(|e| e.results_equal() == Some(false));
    let timeout = Some(std::time::Duration::from_secs(20));

    let options = ProveOptions {
        timeout,
        ..ProveOptions::default()
    };
    let bare = prove_equivalent(&case.rewrite.original, &case.rewrite.proposed, &options);
    if bare.status == EquivalenceStatus::Proven && differs_somewhere {
        problems.push(
            "UNSOUND: the prover proves the rewrite equivalent with no premises although an \
             instance shows the queries differ"
                .into(),
        );
    }

    let with_premises = if case.schema_is_complete() {
        let mut options = ProveOptions::default().with_schema(case.prover_schema().unwrap());
        options.timeout = timeout;
        let r = prove_equivalent(&case.rewrite.original, &case.rewrite.proposed, &options);
        match (case.validity, r.status) {
            (Validity::Invalid, EquivalenceStatus::Proven) => problems.push(
                "UNSOUND: the prover proves an invalid case under its full premise set".into(),
            ),
            (Validity::Valid, EquivalenceStatus::NotEquivalent) => problems.push(
                "the prover refutes a valid case under its full premise set (a spurious \
                 counterexample, or a fixture that is not valid)"
                    .into(),
            ),
            _ => {}
        }
        Some(r.status)
    } else {
        None
    };
    ProverObservation {
        without_premises: bare.status,
        with_premises,
    }
}

/// Run every case and collect the reports.
pub fn run_corpus(corpus: &Corpus) -> Vec<CaseReport> {
    corpus.cases.iter().map(run_case).collect()
}

/// Counts for a summary line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Tally {
    pub verified: usize,
    pub unsupported: usize,
    pub failed: usize,
}

pub fn tally(reports: &[CaseReport]) -> Tally {
    let mut t = Tally::default();
    for r in reports {
        match r.outcome {
            Outcome::Verified => t.verified += 1,
            Outcome::Unsupported { .. } => t.unsupported += 1,
            Outcome::Failed { .. } => t.failed += 1,
        }
    }
    t
}

/// Panic with every problem if any case failed; return the tally otherwise. Unsupported cases
/// do not fail the run but are never included in `verified`.
pub fn assert_corpus_ok(reports: &[CaseReport]) -> Tally {
    let failures: Vec<String> = reports
        .iter()
        .filter_map(|r| match &r.outcome {
            Outcome::Failed { problems } => {
                Some(format!("{}:\n  - {}", r.id, problems.join("\n  - ")))
            }
            _ => None,
        })
        .collect();
    assert!(
        failures.is_empty(),
        "fixture cases failed:\n{}",
        failures.join("\n")
    );
    tally(reports)
}

// ---------------------------------------------------------------------------------------------
// plugging in a rule
// ---------------------------------------------------------------------------------------------

/// What a rule under test claims about a case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleVerdict {
    /// The rule admits the rewrite while assuming exactly these premises (by id).
    Admits { assumes: Vec<String> },
    /// The rule declines (the safe default; never an error).
    Abstains,
}

/// A rule's disagreement with the corpus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleFinding {
    pub case: String,
    pub message: String,
}

/// Run `rule` on every case and report where it contradicts the corpus: an admission whose
/// assumed premises are refuted by an executed instance is unsound. Abstaining is never a
/// finding here; assert the cases a rule must admit separately.
///
/// Cases the evaluator cannot execute are skipped and returned in `skipped`: they give no
/// evidence either way.
pub fn check_rule(
    corpus: &Corpus,
    mut rule: impl FnMut(&Case) -> RuleVerdict,
) -> (Vec<RuleFinding>, Vec<String>) {
    let mut findings = Vec::new();
    let mut skipped = Vec::new();
    for case in &corpus.cases {
        let verdict = rule(case);
        let RuleVerdict::Admits { assumes } = verdict else {
            continue;
        };
        let known: BTreeSet<&str> = case.premise_ids().into_iter().collect();
        if let Some(bad) = assumes.iter().find(|a| !known.contains(a.as_str())) {
            findings.push(RuleFinding {
                case: case.id.clone(),
                message: format!("assumes unknown premise {bad}"),
            });
            continue;
        }
        let executed = match execute_case(case) {
            Ok(e) => e,
            Err(e) => {
                findings.push(RuleFinding {
                    case: case.id.clone(),
                    message: e,
                });
                continue;
            }
        };
        if executed
            .iter()
            .any(|e| e.results_equal().is_none() || e.violated.is_none())
        {
            // cannot execute: an admission here is unverified, not endorsed
            skipped.push(case.id.clone());
            continue;
        }
        let assumed: Vec<&str> = assumes.iter().map(String::as_str).collect();
        let refuting = case.refuting_instances(&executed, &assumed);
        if !refuting.is_empty() {
            findings.push(RuleFinding {
                case: case.id.clone(),
                message: format!(
                    "unsound admission assuming {assumes:?}: instances {refuting:?} satisfy those \
                     premises and the queries differ"
                ),
            });
        }
    }
    (findings, skipped)
}
