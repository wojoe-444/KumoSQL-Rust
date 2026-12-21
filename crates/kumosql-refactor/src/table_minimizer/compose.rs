//! Prove a move one model at a time, and compose the local proofs.
//!
//! Proving a kept output by expanding everything upstream into it makes the SQL grow with the
//! length of the chain until it is "too large". The composition argument avoids that:
//!
//! > Let `S` be a set of models that are **equal** in the original and in the candidate: the same
//! > output columns in the same order, and the same rows for the same sources. A model `m` joins
//! > `S` when either
//! > 1. its SQL is textually unchanged, it is deterministic, and every model it reads is in `S`
//! >    (an unchanged query over equal inputs gives equal output: congruence), or
//! > 2. its SQL was edited and the prover shows the edited query equal to its previous version
//! >    with every model of `S` left as an opaque table that both sides read by name. This covers
//! >    a fold too: the reader after the fold reads other tables than before, and the proof
//! >    expands the folded body into the *before* side, locally.
//!
//! By induction every model of `S` returns the same rows in both projects, so a kept output that
//! is in `S` is proved without ever expanding the models upstream of it.
//!
//! What never joins `S` (those stay on the inlining path, or are rejected with their reason):
//! a model whose output columns changed, a model that reads a model outside `S` without being
//! edited itself, a model with nondeterministic SQL (except as already unchanged along with all
//! it reads), a model whose proof was not admitted (for instance one resting on a declared key),
//! and any model touched by table names that differ only by case.
//!
//! Under an execution admission ([`MinimizeOptions::admit_execution`]) a model whose only
//! nondeterminism is stable-per-query calls (`CURRENT_DATE()`) may join `S`: by congruence
//! resting on [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`] (one evaluation time for
//! both projects), which the link records, or by a local proof that lists the same assumption.

use super::*;

/// Why one model is known to return the same rows in both projects.
#[derive(Debug, Clone)]
pub(super) enum Link {
    /// Its SQL and every table it reads are as given.
    Unchanged,
    /// Its SQL is as given and every model it reads is equal (congruence). `stable`: its SQL
    /// calls stable-per-query functions (`CURRENT_DATE()`), so the equality rests on
    /// [`kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION`], admitted by an execution admission.
    Congruent { stable: bool },
    /// Its SQL was edited and is proved equal to the previous version over equal inputs.
    Local {
        reason: String,
        assumptions: Vec<String>,
        admission: Admission,
    },
}

impl Link {
    /// The assumptions and admission a proof that reads this model by name inherits: those of a
    /// local proof, or the stable-per-query assumption of a congruence over stable calls.
    pub(super) fn reliance(&self) -> Option<(Vec<String>, Admission)> {
        match self {
            Link::Local {
                assumptions,
                admission,
                ..
            } => Some((assumptions.clone(), admission.clone())),
            Link::Congruent { stable: true } => {
                let text = kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION;
                Some((
                    vec![text.to_string()],
                    Admission::permit(AdmissionReason::new(AdmissionCode::AuthorizedPremise, text)),
                ))
            }
            Link::Unchanged | Link::Congruent { stable: false } => None,
        }
    }
}

/// How a protected table was proved, as the report records it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Provenance {
    /// `direct` (one proof of the table against its original) or `composed` (local proofs of the
    /// models between the sources and the table, joined by congruence).
    pub method: String,
    /// The local proofs a composed proof rests on, upstream first.
    pub chain: Vec<Value>,
}

/// The models of a candidate that are equal to the original, each with its justification.
pub(super) struct Composition {
    links: BTreeMap<String, Link>,
}

impl Composition {
    /// Every equal model: the tables a proof may read by name instead of expanding.
    pub(super) fn stop(&self) -> BTreeSet<String> {
        self.links.keys().cloned().collect()
    }

    /// Whether the proof of `key` is by composition alone: it is itself in the set, through a
    /// local proof or by congruence.
    pub(super) fn composes(&self, key: &str) -> bool {
        matches!(
            self.links.get(key),
            Some(Link::Local { .. } | Link::Congruent { .. })
        )
    }

    /// The links that are not plain `Unchanged` among the models `key` reads, directly or not
    /// (and `key` itself), upstream first.
    pub(super) fn chain(
        &self,
        setup: &Setup,
        state: &BTreeMap<String, String>,
        key: &str,
    ) -> Vec<(String, &Link)> {
        let mut order = Vec::new();
        post_order(setup, state, key, &mut BTreeSet::new(), &mut order);
        order
            .into_iter()
            .filter_map(|model| {
                let link = self.links.get(&model)?;
                (!matches!(link, Link::Unchanged)).then_some((model, link))
            })
            .collect()
    }
}

/// The models `key` reads (itself last), each after the models it reads.
fn post_order(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    key: &str,
    seen: &mut BTreeSet<String>,
    order: &mut Vec<String>,
) {
    if !seen.insert(key.to_string()) {
        return;
    }
    let Some(sql) = state.get(key) else {
        return;
    };
    for read in setup.reads(sql) {
        post_order(setup, state, &read, seen, order);
    }
    order.push(key.to_string());
}

/// Find the models of `state` that equal their original, among everything `keys` reads.
#[allow(dead_code)]
pub(super) fn compose(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    before: &BTreeMap<String, Vec<String>>,
    after: &BTreeMap<String, Vec<String>>,
    keys: &[String],
    deadline: Option<std::time::Instant>,
) -> Composition {
    let unchanged = shared(setup, state);
    compose_with_unchanged(setup, state, before, after, &unchanged, keys, deadline)
}

/// [`compose`] reusing a precomputed `shared(setup, state)` set, proving independent edited models
/// in parallel topological waves.
pub(super) fn compose_with_unchanged(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    before: &BTreeMap<String, Vec<String>>,
    after: &BTreeMap<String, Vec<String>>,
    unchanged: &BTreeSet<String>,
    keys: &[String],
    deadline: Option<std::time::Instant>,
) -> Composition {
    let mut links: BTreeMap<String, Link> = unchanged
        .iter()
        .map(|k| (k.clone(), Link::Unchanged))
        .collect();
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();
    for key in keys {
        post_order(setup, state, key, &mut seen, &mut order);
    }
    let mut remaining: Vec<String> = Vec::new();
    for key in order {
        if links.contains_key(&key) {
            continue;
        }
        let Some(original) = setup.original.get(&key) else {
            continue;
        };
        let sql = &state[&key];
        let columns = before.get(&key);
        if columns.is_none_or(Vec::is_empty) || columns != after.get(&key) {
            continue;
        }
        if setup.touching.contains(&key)
            || setup.ambiguous.contains(&key)
            || sql.len() > setup.max_sql_bytes
            || setup.volatile(sql)
            || setup.volatile(original)
        {
            continue;
        }
        remaining.push(key);
    }
    if remaining.is_empty() {
        return Composition { links };
    }
    // Precompute reads for every remaining eligible model.
    let reads_map: HashMap<String, BTreeSet<String>> = remaining
        .iter()
        .map(|k| (k.clone(), setup.reads(&state[k])))
        .collect();
    let mut remaining: Vec<String> = remaining;
    let mut snap: Option<ProveSnapshot> = None;
    loop {
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            break;
        }
        // First settle every unchanged model whose dependencies are already proven in `links`.
        let mut settled_any = false;
        let mut still_pending: Vec<String> = Vec::with_capacity(remaining.len());
        let pending_set: BTreeSet<String> = remaining.iter().cloned().collect();
        for key in remaining {
            let reads = &reads_map[&key];
            if state[&key] == setup.original[&key] {
                if reads.iter().all(|r| links.contains_key(r)) {
                    let stable = setup.stable(&state[&key]);
                    links.insert(key, Link::Congruent { stable });
                    settled_any = true;
                } else if reads.iter().any(|r| pending_set.contains(r)) {
                    still_pending.push(key);
                }
                // else: an upstream model failed permanently, so this unchanged model can never join
            } else {
                still_pending.push(key);
            }
        }
        if settled_any {
            remaining = still_pending;
            continue;
        }
        // Now collect all edited models with no pending dependency (exact topological frontier).
        let pending_set: BTreeSet<String> = still_pending.iter().cloned().collect();
        let mut wave_prove: Vec<String> = Vec::new();
        let mut deferred: Vec<String> = Vec::new();
        for key in still_pending {
            if state[&key] == setup.original[&key]
                || reads_map[&key].iter().any(|r| pending_set.contains(r))
            {
                deferred.push(key);
            } else {
                wave_prove.push(key);
            }
        }
        if wave_prove.is_empty() {
            break;
        }
        let stop: BTreeSet<String> = links.keys().cloned().collect();
        let snap_ref = snap.get_or_insert_with(|| ProveSnapshot::build(setup, state));
        let schema = snap_ref.schema_for_stop(before, &stop);
        let outcomes = par_map_deadline(&wave_prove, deadline, |key| {
            let mut local = HashMap::new();
            snap_ref.prove_expanded(key, &stop, &schema, None, deadline, &mut local)
        });
        let Some(outcomes) = outcomes else {
            break;
        };
        let mut cache = setup.proofs.borrow_mut();
        for (key, ((ok, assumptions, reason, admission), entry, timed_out)) in
            wave_prove.into_iter().zip(outcomes)
        {
            if timed_out {
                setup.timed_out.set(setup.timed_out.get() + 1);
            }
            if let Some((sig, val)) = entry {
                cache.insert(sig, val);
            }
            if ok {
                links.insert(
                    key,
                    Link::Local {
                        reason,
                        assumptions,
                        admission,
                    },
                );
            }
        }
        drop(cache);
        remaining = deferred;
    }
    Composition { links }
}

/// The report entry of one link of a chain.
pub(super) fn chain_entry(setup: &Setup, model: &str, link: &Link) -> Value {
    let (kind, reason) = match link {
        Link::Unchanged => ("unchanged", String::new()),
        Link::Congruent { stable: false } => (
            "unchanged_query_over_equal_inputs",
            "its SQL is as given and every model it reads is equal".to_string(),
        ),
        Link::Congruent { stable: true } => (
            "unchanged_query_over_equal_inputs",
            format!(
                "its SQL is as given and every model it reads is equal, assuming {}",
                kumosql_prover::volatile::STABLE_QUERY_ASSUMPTION
            ),
        ),
        Link::Local { reason, .. } => ("local_proof", reason.clone()),
    };
    json!({"model": setup.user_name(model), "link": kind, "reason": setup.label(&reason)})
}
