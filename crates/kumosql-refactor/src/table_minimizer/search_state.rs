//! The state of the rewrite search, so a run that stopped early can continue where it stopped.
//!
//! The search is deterministic: from the same tables, protected set and options it visits the
//! same candidate moves in the same order. A [`SearchState`] records the accepted state, the
//! moves taken, how many candidates of the current round were already rejected and the counters,
//! all counted in prover checks and accepted steps (never in seconds). Resuming from the state of
//! a run stopped at `n` checks and finishing with a total budget of `m` checks therefore gives the
//! result of one uninterrupted run with a budget of `m` checks.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::*;

/// The format of a saved state. A state of another version is refused, never guessed.
pub const SEARCH_STATE_VERSION: u32 = 1;

/// A set of tables and the moves taken to reach it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    pub tables: BTreeMap<String, String>,
    pub moves: Vec<String>,
}

/// A table the search added (a factored query) and the name it was given. A resumed search
/// reuses these names, so it names new tables as the uninterrupted search would have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddedTable {
    pub fingerprint: String,
    pub key: String,
    pub parts: Vec<String>,
}

/// Where the search stands. See the module documentation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchState {
    pub version: u32,
    /// A digest of the tables, protected set and options that shape the search. A state is only
    /// resumed on the same problem.
    pub problem: String,
    /// `main` (descending from the input), `fold` (that descent ended; folding every unprotected
    /// table is next), `folded` (descending from the folded tables) or `done`.
    pub phase: String,
    /// The best tables of the first descent.
    pub main: Branch,
    /// The tables of the second descent, once it started.
    pub folded: Option<Branch>,
    /// Candidates of the current round already rejected (the round restarts from the same tables).
    pub skip: usize,
    pub steps: usize,
    pub tried: usize,
    pub rejected: usize,
    pub rejected_moves: Vec<Value>,
    /// Rejected moves worth offering unproven, `(move, tables with it)`, by a digest of the
    /// tables each was tried from. Saved so that a resumed search, which does not try them
    /// again, still reports them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub offers: BTreeMap<String, Vec<(String, BTreeMap<String, String>)>>,
    /// Rejected moves by reason code (see [`Rejections`]). A state saved before reasons were
    /// counted has none; its rejections are counted as `unclassified` when it is resumed.
    #[serde(default)]
    pub rejection_counts: BTreeMap<String, usize>,
    pub added_tables: Vec<AddedTable>,
    /// The assumptions each accepted move's proof rested on, by move, so a resumed run ranks the
    /// moves of the earlier run as one run would.
    #[serde(default)]
    pub assumed: BTreeMap<String, Vec<String>>,
    /// The moves refused for their axes so far.
    #[serde(default)]
    pub refused: Vec<RefusedMove>,
}

impl SearchState {
    /// Whether the search ended on its own (no limit stopped it).
    pub fn complete(&self) -> bool {
        self.phase == "done"
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn from_json(value: &Value) -> Result<SearchState, MinimizationError> {
        let state: SearchState = serde_json::from_value(value.clone())
            .map_err(|_| err("the saved search state is not readable"))?;
        if state.version != SEARCH_STATE_VERSION {
            return Err(err(format!(
                "the saved search state has version {}, this build reads version {SEARCH_STATE_VERSION}",
                state.version
            )));
        }
        Ok(state)
    }
}

/// A digest of everything that shapes the search except its budgets.
/// A digest of one set of tables.
pub(super) fn state_digest(state: &BTreeMap<String, String>) -> String {
    hex::encode(Sha256::digest(json!(state).to_string().as_bytes()))
}

pub(super) fn problem_digest(setup: &Setup, options: &MinimizeOptions) -> String {
    let sources: BTreeMap<&String, &Value> = options.sources.iter().collect();
    let mut description = json!({
        "version": SEARCH_STATE_VERSION,
        "original": setup.original,
        "protected": setup.protected,
        "protected_opaque": setup.protected_opaque,
        "pinned": setup.pinned,
        "fixed": setup.fixed,
        "checked": setup.checked,
        "keep_columns": setup.keep_columns,
        "factor": options.factor,
        "lower_score_only": options.lower_score_only,
        "sources": sources,
        "admission": format!("{:?}", options.admission),
        "congruence": options.congruence,
        "shared_choice": options.shared_choice,
        // The folds offered to the search: a state saved by a build that offered other folds
        // (a copy of the body at every read) would replay another candidate list, so it is
        // refused rather than continued.
        "folds": "shared-with-1",
    });
    // only with an execution admission, so a state saved without one stays valid
    if options.admit_execution {
        description["admit_execution"] = json!(true);
    }
    if options.same_tie_breaking {
        description["same_tie_breaking"] = json!(true);
    }
    // only with exclusions, so a state saved without any stays valid
    let excluded = super::exclusions::Exclusions::new(&options.exclude_moves).ids();
    if !excluded.is_empty() {
        description["exclude_moves"] = json!(excluded);
    }
    // only when the axes rule moves out, so a state saved without it stays valid
    if let Some(ranking) = options.ranking.as_deref().filter(|r| r.refuses()) {
        description["ranking"] = json!({
            "weights": ranking.weights,
            "max_worsening": ranking.max_worsening,
            "allow_worsening": ranking.allow_worsening,
            "cost": ranking.cost.is_some(),
        });
    }
    // the cap shapes which moves are admitted; a state of the default cap keeps its digest
    if setup.max_sql_bytes != MAX_SQL_CHARS {
        description["max_sql_bytes"] = json!(setup.max_sql_bytes);
    }
    let mut hasher = Sha256::new();
    hasher.update(description.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

/// The names the search gave to the tables it added.
pub(super) fn added_tables(setup: &Setup) -> Vec<AddedTable> {
    let back = setup.back.borrow();
    setup
        .new_tables
        .borrow()
        .iter()
        .map(|(fingerprint, key)| AddedTable {
            fingerprint: fingerprint.clone(),
            key: key.clone(),
            parts: back.get(key).cloned().unwrap_or_default(),
        })
        .collect()
}

/// Give the added tables of a saved state the names they had.
pub(super) fn restore_names(setup: &Setup, added: &[AddedTable]) {
    for table in added {
        setup
            .back
            .borrow_mut()
            .insert(table.key.clone(), table.parts.clone());
        setup.add_known(table.key.clone());
        setup.tables.borrow_mut().insert(table.key.clone());
        setup
            .new_tables
            .borrow_mut()
            .insert(table.fingerprint.clone(), table.key.clone());
    }
    setup.reads_cache.borrow_mut().clear();
}
