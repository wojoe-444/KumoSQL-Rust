//! Reproducible proof records.
//!
//! A [`ProofRecord`] says what produced a proof result so that someone else can audit it: the
//! KumoSQL version (and the commit it was built from, when the build could read one offline),
//! the rules the canonicalizer fired, the facts the proof used with the source of each, the
//! assumptions it rests on and the fingerprints of the two normalized queries.
//!
//! A record is built *from* an [`EquivalenceResult`] and some context. It does not change the
//! result types.
//!
//! A record can also carry the [`RecordInputs`] needed to prove the pair again (the SQL text and
//! the declarations), and then it is a self-contained file: `kumosql replay` re-checks it offline.
//! Records with inputs contain SQL, so writing one is always the caller's explicit choice.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::equivalence::{EquivalenceResult, EquivalenceStatus, ProveOptions};

/// The `schema` value of a record.
pub const PROOF_RECORD_SCHEMA: &str = "kumosql/proof-record/v1";

/// The version of this crate, which is the version of every KumoSQL crate in the workspace.
pub const KUMOSQL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The git commit this build came from, when the build script could read one without the
/// network: `git rev-parse` in a source checkout. `None` for a build from a packaged crate.
pub fn kumosql_commit() -> Option<&'static str> {
    option_env!("KUMOSQL_GIT_COMMIT").filter(|c| !c.is_empty())
}

/// The status a record holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordStatus {
    Proven,
    NotEquivalent,
    Unknown,
}

impl From<EquivalenceStatus> for RecordStatus {
    fn from(status: EquivalenceStatus) -> Self {
        match status {
            EquivalenceStatus::Proven => RecordStatus::Proven,
            EquivalenceStatus::NotEquivalent => RecordStatus::NotEquivalent,
            EquivalenceStatus::Unknown => RecordStatus::Unknown,
        }
    }
}

/// Where a fact a proof used came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactSource {
    /// Declared in a contract manifest.
    Declaration,
    /// Stated by a pipeline assertion.
    Assertion,
    /// Stated by warehouse metadata.
    Warehouse,
    /// A suggestion.
    Hypothesis,
    /// Read from the table schema (column names and types).
    Schema,
}

/// One fact a proof used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordFact {
    /// A `fact1:...` identifier for a contract fact, `schema:<table>` for a schema table.
    pub id: String,
    pub source: FactSource,
}

/// What it takes to prove the pair again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordInputs {
    pub left_sql: String,
    pub right_sql: String,
    pub same_tie_breaking: bool,
    /// The contract manifest the proof ran under (`kumosql/contracts/v1`), if any.
    pub contracts: Option<Value>,
    /// The table schema the proof ran under, if any.
    pub schema: Option<Value>,
}

/// What produced a proof result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProofRecord {
    pub schema: String,
    pub kumosql_version: String,
    /// The build's git commit; `null` when the build had none.
    pub kumosql_commit: Option<String>,
    pub status: RecordStatus,
    /// How the pair was decided (`canonical`, `canonical + predicate solver`, ...).
    pub method: Option<String>,
    /// The IDs of the rules the canonicalizer fired, in the order they first fired.
    pub rule_ids: Vec<String>,
    /// The facts the proof used, each with its source.
    pub facts: Vec<RecordFact>,
    /// What the proof assumes besides its facts.
    pub assumptions: Vec<String>,
    pub left_fingerprint: Option<String>,
    pub right_fingerprint: Option<String>,
    /// The inputs to prove the pair again. Present only in a record meant to be replayed: they
    /// contain the SQL text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<RecordInputs>,
}

impl ProofRecord {
    /// The record of `result`, which used `facts`.
    pub fn from_result(result: &EquivalenceResult, facts: Vec<RecordFact>) -> Self {
        ProofRecord {
            schema: PROOF_RECORD_SCHEMA.into(),
            kumosql_version: KUMOSQL_VERSION.into(),
            kumosql_commit: kumosql_commit().map(str::to_owned),
            status: result.status.into(),
            method: result.proof_method.clone(),
            rule_ids: rule_ids(result),
            facts,
            assumptions: result.assumptions.clone(),
            left_fingerprint: result.left_fingerprint.clone(),
            right_fingerprint: result.right_fingerprint.clone(),
            inputs: None,
        }
    }

    /// Name the functional-dependency rewrites (see [`fd_rule_ids`]) before the rules already
    /// listed: they fired first.
    pub fn with_fd_rules(mut self, fd: Vec<String>) -> Self {
        if self.status != RecordStatus::Proven {
            return self;
        }
        let rest = std::mem::take(&mut self.rule_ids);
        self.rule_ids = fd;
        for id in rest {
            if !self.rule_ids.contains(&id) {
                self.rule_ids.push(id);
            }
        }
        self
    }

    /// The same record, able to be replayed.
    pub fn with_inputs(mut self, inputs: RecordInputs) -> Self {
        self.inputs = Some(inputs);
        self
    }

    /// The record without its inputs: what a proof report may always carry.
    pub fn without_inputs(mut self) -> Self {
        self.inputs = None;
        self
    }

    /// Read a record, refusing anything that is not a `kumosql/proof-record/v1` document.
    pub fn from_json(text: &str) -> Result<Self, String> {
        let record: ProofRecord = serde_json::from_str(text)
            .map_err(|_| "expected a kumosql/proof-record/v1 document".to_string())?;
        if record.schema != PROOF_RECORD_SCHEMA {
            return Err(format!("expected schema {PROOF_RECORD_SCHEMA}"));
        }
        Ok(record)
    }

    /// The record as indented JSON with a final newline.
    pub fn to_json_pretty(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).unwrap_or_default();
        text.push('\n');
        text
    }
}

/// The `schema` value of the record a project-level output proof carries.
pub const OUTPUT_RECORD_SCHEMA: &str = "kumosql/output-proof-record/v1";

/// The record of one proved output of a project (a `reduce`, `minimize`, `verify` or
/// `consolidate` result): what produced the proof and which two texts it relates.
///
/// `before_fingerprint` and `after_fingerprint` are the SHA-256 of the output's SQL as the
/// project had it and as the candidate has it. They let anyone holding the SQL check that a proof
/// still speaks about it: if either text changed, so did a fingerprint and the record no longer
/// applies. The record holds no SQL. It is not replayable by `kumosql replay`: the proof it
/// describes also read the models upstream of the output, so only a fresh run re-proves it.
pub fn output_record(
    method: &str,
    assumptions: &[String],
    before_sql: &str,
    after_sql: &str,
) -> Value {
    serde_json::json!({
        "schema": OUTPUT_RECORD_SCHEMA,
        "kumosql_version": KUMOSQL_VERSION,
        "kumosql_commit": kumosql_commit(),
        "method": method,
        "assumptions": assumptions,
        "before_fingerprint": crate::util::fingerprint(before_sql),
        "after_fingerprint": crate::util::fingerprint(after_sql),
    })
}

/// The prefix of the diagnostic the canonicalizer reports each fired step with.
const STEP_PREFIX: &str = "step: ";
/// The prefix of the diagnostic another rewrite reports its stable ID with (`fd/...`).
const RULE_PREFIX: &str = "rule: ";

/// A stable ID for a canonicalizer step: `canonical/` and the step's description in lower-case
/// words joined by `-`. The description is the rule's name in the source, so an ID changes only
/// when the rule is renamed (a record names the version it came from).
pub fn rule_id(step: &str) -> String {
    let mut slug = String::new();
    let mut pending_dash = false;
    for c in step.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(c.to_ascii_lowercase());
        } else {
            pending_dash = true;
        }
    }
    format!("canonical/{slug}")
}

/// The IDs of the rules that fired for `result`, in the order they first fired: the functional
/// dependency rewrites (`fd/...`) that preceded the comparison, then the canonicalizer's steps
/// (`canonical/...`). Only a proof reports them; a pair that was not proven names none.
pub fn rule_ids(result: &EquivalenceResult) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for diagnostic in &result.diagnostics {
        let id = match (
            diagnostic.strip_prefix(RULE_PREFIX),
            diagnostic.strip_prefix(STEP_PREFIX),
        ) {
            (Some(id), _) => id.to_owned(),
            (None, Some(step)) => rule_id(step),
            (None, None) => continue,
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// The IDs of the functional-dependency rewrites (`fd/...`) that make `left` and `right` comparable
/// under the dependencies of `opts.schema`, in the order made. They are recomputed here with the
/// same rewrite the prover applies, so a proof carries them without the prover reporting them.
pub fn fd_rule_ids(left: &str, right: &str, opts: &ProveOptions) -> Vec<String> {
    use crate::fd_rewrite::{simplify_query, RewriteKind, SimplifyOptions};
    let Some(schema) = opts
        .schema
        .as_ref()
        .filter(|s| s.has_functional_dependencies())
    else {
        return Vec::new();
    };
    let options = SimplifyOptions::for_comparison();
    let mut ids: Vec<String> = Vec::new();
    for sql in [left, right] {
        let Ok(query) = kumosql_sql::parse_query(sql) else {
            continue;
        };
        for rewrite in simplify_query(&query, schema, &options).applied {
            let id = match rewrite.kind {
                RewriteKind::GroupByDependentsRemoved => "fd/group-by-dependents-removed",
                RewriteKind::PartitionByDependentsRemoved => "fd/partition-by-dependents-removed",
                RewriteKind::DistinctToGroupBy => "fd/distinct-to-group-by",
                RewriteKind::DistinctRemovedByKey => "fd/distinct-removed-by-key",
                RewriteKind::AggregateOverDetermined => "fd/aggregate-over-determined",
            };
            if !ids.iter().any(|known| known == id) {
                ids.push(id.to_owned());
            }
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::equivalence::{prove_equivalent, ProveOptions};

    #[test]
    fn rule_ids_are_lower_case_slugs() {
        assert_eq!(
            rule_id("LEFT JOIN to INNER JOIN (the WHERE clause rejects the NULL row)"),
            "canonical/left-join-to-inner-join-the-where-clause-rejects-the-null-row"
        );
        assert_eq!(
            rule_id("WHERE TRUE dropped"),
            "canonical/where-true-dropped"
        );
    }

    #[test]
    fn a_record_names_the_rules_that_fired() {
        let result = prove_equivalent(
            "SELECT id FROM orders WHERE TRUE AND NOT (NOT (id > 1))",
            "SELECT id FROM orders WHERE id > 1",
            &ProveOptions::default(),
        );
        assert!(result.proven(), "{result:?}");
        let record = ProofRecord::from_result(&result, Vec::new());
        assert_eq!(record.status, RecordStatus::Proven);
        assert!(
            record
                .rule_ids
                .contains(&"canonical/double-negation-removed".to_string()),
            "{:?}",
            record.rule_ids
        );
        assert_eq!(record.kumosql_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(record.left_fingerprint, record.right_fingerprint);
        assert!(record.left_fingerprint.is_some());
    }

    #[test]
    fn a_record_round_trips_and_refuses_other_documents() {
        let result = prove_equivalent("SELECT 1 AS a", "SELECT 1 AS a", &ProveOptions::default());
        let record = ProofRecord::from_result(&result, Vec::new());
        let text = record.to_json_pretty();
        assert_eq!(ProofRecord::from_json(&text).unwrap(), record);
        assert!(ProofRecord::from_json("{}").is_err());
        assert!(ProofRecord::from_json(&text.replace("proof-record", "other")).is_err());
        // inputs are only written when attached
        assert!(!text.contains("\"inputs\""));
    }
}
