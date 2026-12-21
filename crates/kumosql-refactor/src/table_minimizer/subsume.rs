//! Moves onto proven supersets.
//!
//! **Subsume** (`subsume <table> into <superset>`): a table that another table already answers
//! (a filtered subset, a column subset, computed columns, a coarser rollup of an additive
//! aggregate, ...) is removed, and each of its readers reads the superset through the thin query
//! [`kumosql_analysis::model_reuse::rewrite_over_model`] proved for it. The exact `merge` move is
//! the special case of an identity rewrite.
//!
//! **Factor a superset** (`factor superset <new> out of <readers>`): the near-duplicate SELECTs
//! of [`kumosql_analysis::duplicates::find_near_duplicates`] (WITH tables, derived tables and
//! whole tables that drifted: an extra column, an extra filter, a different constant) are
//! replaced by thin callers over one new shared superset table, planned from the bodies
//! themselves by [`crate::shared_models::near_dup`].
//!
//! Neither move is trusted: like every move, the state it gives is kept only when the search's
//! `check` proves every protected table equal with an admitted proof. Candidates are bounded and
//! tried in a fixed order, so the search stays deterministic.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use kumosql_analysis::duplicates::{find_near_duplicates, NearDuplicateCluster, NearOptions};
use kumosql_analysis::model_reuse::{rewrite_over_model, ReuseOptions};
use kumosql_sql::ast::*;
use sha2::{Digest, Sha256};

use super::{
    best, columns_after_delta, count_ascii_ci, deadline_passed, new_table, occurrences, MoveDelta,
    Occurrence, RoundIndex, Setup,
};
use crate::pipeline_equivalence::AdmissionPolicy;
use crate::shared_models::near_dup::{plans, SupersetPlan};
use crate::shared_models::NEAR_DUPLICATE_KINDS;
use crate::sqltools::{cte_names, print, single_query};

/// Superset candidates tried for one table, best first.
const MAX_SUPERSETS_PER_TABLE: usize = 4;

/// The smallest near-duplicate SELECT (in AST nodes) worth a shared superset.
const NEAR_MIN_NODES: usize = 8;

/// The name the model reuse search reads the superset by when its own name cannot be used.
const MODEL_PLACEHOLDER: &str = "kumo_superset";

/// The names to try the superset under: its own last name part (so the thin query reads
/// naturally), then a placeholder.
fn model_names(other: &str, query_sql: &str, model_sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let own = other.rsplit('.').next().unwrap_or(other).to_lowercase();
    if !own.is_empty() && own.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        out.push(own);
    }
    if count_ascii_ci(query_sql, MODEL_PLACEHOLDER) == 0
        && count_ascii_ci(model_sql, MODEL_PLACEHOLDER) == 0
    {
        out.push(MODEL_PLACEHOLDER.to_string());
    }
    out.dedup();
    out
}

/// The proved query for `query_sql` over the table `other` (whose SQL is `model_sql`), reading
/// `other` by its key, if any. Cached.
fn rewrite_over(
    setup: &Setup,
    columns: &BTreeMap<String, Vec<String>>,
    query_sql: &str,
    model_sql: &str,
    other: &str,
    query_reads: Option<&BTreeSet<String>>,
    model_reads: Option<&BTreeSet<String>>,
) -> Option<String> {
    let signature = (query_sql.to_string(), model_sql.to_string());
    if let Some(hit) = setup.reuse.borrow().get(&signature) {
        return hit.clone();
    }
    // The reuse search only proposes: it may rest on any premise, since the search's `check`
    // proves the state again and admits it under the run's own authority.
    let mut options = ReuseOptions {
        admission: AdmissionPolicy {
            authorized_facts: true,
            accept_error_scope: true,
        },
        ..ReuseOptions::default()
    };
    let mut tables: BTreeSet<String> = match query_reads {
        Some(r) => r.clone(),
        None => setup.all_reads(query_sql),
    };
    match model_reads {
        Some(r) => tables.extend(r.iter().cloned()),
        None => tables.extend(setup.all_reads(model_sql)),
    }
    for table in &tables {
        if let Some(cols) = columns.get(table).filter(|c| !c.is_empty()) {
            options.schema.insert(table.clone(), cols.clone());
        }
    }
    for (table, _, not_null, keys, types) in &setup.facts {
        if !tables.contains(table) {
            continue;
        }
        if !not_null.is_empty() {
            options.not_null.insert(table.clone(), not_null.clone());
        }
        if !keys.is_empty() {
            options.unique_keys.insert(table.clone(), keys.clone());
        }
        if !types.is_empty() {
            options
                .types
                .insert(table.clone(), types.iter().cloned().collect());
        }
    }
    let mut found = None;
    for name in model_names(other, query_sql, model_sql) {
        options.model_name = name.clone();
        let reuse = rewrite_over_model(query_sql, model_sql, &options);
        if let ("rewritten", Some(sql)) = (reuse.status.as_str(), &reuse.sql) {
            found = pointed_at(sql, other, &name);
            if found.is_some() {
                break;
            }
        } else if !reuse.reason.contains("same name as the model") {
            // A non-name-clash rejection does not depend on `model_name`, so retrying
            // with the placeholder would repeat the exact same failed analysis.
            break;
        }
    }
    setup.reuse.borrow_mut().insert(signature, found.clone());
    found
}

/// `sql` with its reads of the model `name` pointed at `other`, keeping `name` as the alias the
/// thin query's columns are qualified by.
fn pointed_at(sql: &str, other: &str, name: &str) -> Option<String> {
    let mut query = single_query(sql)?;
    if cte_names(&query).contains(name) {
        return None;
    }
    let target = crate::sqltools::object_name(other);
    let mut read = false;
    query.visit_tables_mut(&mut |factor, bound| {
        if bound {
            return;
        }
        if let TableFactor::Table {
            name: read_name,
            alias,
            ..
        } = factor
        {
            let parts = read_name.parts();
            if parts.len() == 1 && parts[0].eq_ignore_ascii_case(name) {
                *read_name = target.clone();
                if alias.is_none() {
                    *alias = Some(Ident::new(name));
                }
                read = true;
            }
        }
    });
    read.then(|| print(&query))
}

/// `subsume <key> into <other>` for every unprotected table `key` that a superset table `other`
/// answers through a proved thin query.
pub(super) fn subsume_moves(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    columns: &BTreeMap<String, Vec<String>>,
    readers: &BTreeMap<String, BTreeSet<String>>,
    round: &RoundIndex,
    deadline: Option<Instant>,
) -> Option<Vec<(String, MoveDelta)>> {
    let resolve = |n: &str| setup.resolve(n);
    let protected: BTreeSet<&String> = setup.protected.iter().chain(setup.pinned.iter()).collect();
    let read_to_tables = round.subsume_eligible_index(setup, columns);
    let mut counts = vec![0usize; round.keys.len()];
    let mut touched: Vec<usize> = Vec::new();
    let mut out = Vec::new();
    let mut work_items: Vec<(usize, Vec<usize>)> = Vec::new();
    for (ki, key) in round.keys.iter().enumerate() {
        if deadline_passed(deadline) {
            return None;
        }
        let sql = &state[key];
        let users = &readers[key];
        if protected.contains(key)
            || setup.fixed.contains(key)
            || users.is_empty()
            || users.iter().any(|u| setup.fixed.contains(u))
            || round.volatile[ki]
            || sql.len() > setup.max_sql_bytes
        {
            continue;
        }
        let reads = &round.all_reads[ki];
        if reads.is_empty() || columns.get(key).is_none_or(Vec::is_empty) {
            continue;
        }
        // supersets sharing a read via inverted index, the most shared first, then by name
        touched.clear();
        for r in reads {
            if let Some(bucket) = read_to_tables.get(r) {
                for &oi in bucket {
                    if oi == ki {
                        continue;
                    }
                    if counts[oi] == 0 {
                        touched.push(oi);
                    }
                    counts[oi] += 1;
                }
            }
        }
        let mut candidates: Vec<(usize, usize)> = touched
            .iter()
            .filter_map(|&oi| {
                let shared = counts[oi];
                counts[oi] = 0;
                (!round.depends_on_idx(oi, ki)).then_some((shared, oi))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let top: Vec<usize> = candidates
            .into_iter()
            .take(MAX_SUPERSETS_PER_TABLE)
            .map(|(_, oi)| oi)
            .collect();
        if !top.is_empty() {
            work_items.push((ki, top));
        }
    }
    if work_items.is_empty() {
        return Some(Vec::new());
    }
    let eval_one = |s: &Setup, ki: usize, top: &[usize]| -> Option<Vec<(String, MoveDelta)>> {
        let key = &round.keys[ki];
        let sql = &state[key];
        let users = &readers[key];
        let reads = &round.all_reads[ki];
        let resolve = |n: &str| s.resolve(n);
        let mut moves_out = Vec::new();
        for &oi in top {
            if deadline_passed(deadline) {
                return None;
            }
            let other = &round.keys[oi];
            let other_sql = &state[other];
            if other_sql.len() > s.max_sql_bytes {
                continue;
            }
            let Some(thin) = rewrite_over(
                s,
                columns,
                sql,
                other_sql,
                other,
                Some(reads),
                Some(&round.all_reads[oi]),
            ) else {
                continue;
            };
            let mut thin_readers: BTreeMap<String, String> = BTreeMap::new();
            let mut plain_readers: BTreeMap<String, String> = BTreeMap::new();
            let mut direct_readers: BTreeMap<String, String> = BTreeMap::new();
            let mut complete = true;
            let mut oversized = false;
            for u in users {
                if deadline_passed(deadline) {
                    return None;
                }
                let Ok(through) = crate::sqltools::inline_into(&state[u], key, &thin, &resolve)
                else {
                    complete = false;
                    break;
                };
                if through.len() > s.max_sql_bytes {
                    oversized = true;
                    break;
                }
                plain_readers.insert(u.clone(), through.clone());
                let through = best(s, &through, columns).remove(0);
                let alone = round
                    .index
                    .get(u)
                    .map(|&ui| round.all_reads[ui].iter().all(|r| r == key))
                    .unwrap_or_else(|| s.all_reads(&state[u]).iter().all(|r| r == key));
                let direct = alone
                    .then(|| crate::sqltools::inline_into(&state[u], key, sql, &resolve).ok())
                    .flatten()
                    .filter(|folded| folded.len() <= s.max_sql_bytes)
                    .map(|folded| best(s, &folded, columns).remove(0))
                    .filter(|folded| folded.len() <= s.max_sql_bytes)
                    .and_then(|folded| {
                        rewrite_over(
                            s,
                            columns,
                            &folded,
                            other_sql,
                            other,
                            None,
                            Some(&round.all_reads[oi]),
                        )
                    })
                    .map(|d| best(s, &d, columns).remove(0));
                direct_readers.insert(u.clone(), direct.unwrap_or_else(|| through.clone()));
                thin_readers.insert(u.clone(), through);
            }
            if !complete || oversized {
                continue;
            }
            let mut pushed = false;
            let mut variants = vec![(String::new(), direct_readers)];
            for (suffix, readers) in [
                (" (thin)", thin_readers),
                (" (unsimplified)", plain_readers),
            ] {
                if variants.iter().all(|(_, v)| *v != readers) {
                    variants.push((suffix.to_string(), readers));
                }
            }
            for (suffix, changed) in variants {
                if changed.values().any(|sq| sq.len() > s.max_sql_bytes) {
                    continue;
                }
                moves_out.push((
                    format!("subsume {key} into {other}{suffix}"),
                    MoveDelta::remove_and_change(key.clone(), changed),
                ));
                pushed = true;
            }
            if pushed {
                break;
            }
        }
        Some(moves_out)
    };
    if work_items.len() >= 2 && kumosql_prover::work::remaining().is_none() {
        let snap = setup.snapshot();
        let remaining_deadline = kumosql_prover::deadline::remaining();
        let batch = kumosql_core::parallel::par_map_balanced(&work_items, 2, |(ki, top)| {
            let _d = kumosql_prover::deadline::scope(remaining_deadline);
            let worker = snap.to_setup();
            let res = eval_one(&worker, *ki, top);
            (res, worker)
        });
        for (res, worker) in batch {
            setup.merge_caches_from(worker);
            out.extend(res?);
        }
    } else {
        for (ki, top) in &work_items {
            out.extend(eval_one(setup, *ki, top)?);
        }
    }
    let _ = resolve;
    Some(out)
}

/// Where a cluster member sits: `(kind, name)` as an [`Occurrence`] spells it.
fn place(location: &str) -> Option<(&'static str, String)> {
    if location == "query" {
        return Some(("table", String::new()));
    }
    if let Some(name) = location.strip_prefix("cte:") {
        return Some(("cte", name.to_lowercase()));
    }
    location
        .strip_prefix("subquery:")
        .map(|alias| ("derived", alias.to_lowercase()))
}

/// The near-duplicate clusters of the editable tables of `state`. Cached by a digest of editable
/// `(key, sql)` pairs so cache hits and misses avoid printing every AST.
fn clusters(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    deadline: Option<Instant>,
) -> Option<Vec<NearDuplicateCluster>> {
    let mut hasher = Sha256::new();
    for (k, sql) in state {
        if setup.fixed.contains(k) {
            continue;
        }
        hasher.update(k.as_bytes());
        hasher.update([0x1f]);
        hasher.update(sql.as_bytes());
        hasher.update([0x1e]);
    }
    let signature = hex::encode(hasher.finalize());
    if let Some(hit) = setup.near.borrow().get(&signature) {
        return Some(hit.clone());
    }
    let mut parsed: BTreeMap<String, Query> = BTreeMap::new();
    for (k, sql) in state {
        if deadline_passed(deadline) {
            return None;
        }
        if setup.fixed.contains(k) {
            continue;
        }
        if let Some(q) = single_query(sql) {
            parsed.insert(k.clone(), q);
        }
    }
    if deadline_passed(deadline) {
        return None;
    }
    let found = find_near_duplicates(
        &parsed,
        &NearOptions {
            min_nodes: NEAR_MIN_NODES,
            ..NearOptions::default()
        },
    );
    setup.near.borrow_mut().insert(signature, found.clone());
    Some(found)
}

/// `sql` with the body of `occurrence` replaced by `body`, when that body is still there.
fn replace_body(setup: &Setup, sql: &str, occurrence: &Occurrence, body: &Query) -> Option<String> {
    if occurrence.kind == "table" {
        return Some(print(body));
    }
    let mut query = single_query(sql)?;
    let ctes = cte_names(&query);
    let mut done = false;
    match occurrence.kind {
        "cte" => {
            let with = query.with.as_mut().filter(|w| !w.recursive)?;
            for cte in &mut with.ctes {
                if cte.name.value.to_lowercase() == occurrence.name
                    && super::standalone(setup, &cte.query, &ctes)
                        .is_some_and(|(text, _)| text == occurrence.sql)
                {
                    *cte.query = body.clone();
                    done = true;
                    break;
                }
            }
        }
        "derived" => {
            let select = super::top_select_mut(&mut query)?;
            'outer: for twj in &mut select.from {
                let factors = std::iter::once(&mut twj.relation)
                    .chain(twj.joins.iter_mut().map(|j| &mut j.relation));
                for factor in factors {
                    if let TableFactor::Derived {
                        subquery,
                        alias: Some(alias),
                        sample: None,
                    } = factor
                    {
                        if alias.value.to_lowercase() == occurrence.name
                            && super::standalone(setup, subquery, &ctes)
                                .is_some_and(|(text, _)| text == occurrence.sql)
                        {
                            **subquery = body.clone();
                            done = true;
                            break 'outer;
                        }
                    }
                }
            }
        }
        _ => {}
    }
    done.then(|| print(&query))
}

/// `factor superset <new> out of <readers>` for every absorbable near-duplicate cluster whose
/// members are all standalone SELECTs of editable tables.
pub(super) fn near_factor_moves(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    columns: &BTreeMap<String, Vec<String>>,
    round: &RoundIndex,
    deadline: Option<Instant>,
    cached_occurrences: Option<&BTreeMap<String, Vec<(String, Occurrence)>>>,
    cached_words: &mut Option<BTreeSet<String>>,
) -> Option<Vec<(String, MoveDelta)>> {
    let mut by_place: BTreeMap<(String, &'static str, String), Occurrence> = BTreeMap::new();
    for (key, sql) in state {
        if deadline_passed(deadline) {
            return None;
        }
        if setup.fixed.contains(key) {
            continue;
        }
        if let Some(occs) = cached_occurrences.and_then(|c| c.get(key)) {
            for (_, occurrence) in occs {
                by_place
                    .entry((key.clone(), occurrence.kind, occurrence.name.clone()))
                    .or_insert_with(|| occurrence.clone());
            }
        } else {
            for (_, occurrence) in occurrences(setup, key, sql) {
                by_place
                    .entry((key.clone(), occurrence.kind, occurrence.name.clone()))
                    .or_insert(occurrence);
            }
        }
    }
    let mut out = Vec::new();
    for cluster in clusters(setup, state, deadline)? {
        if deadline_passed(deadline) {
            return None;
        }
        if !NEAR_DUPLICATE_KINDS.contains(&cluster.kind.as_str()) {
            continue;
        }
        // every copy of every variant, as a standalone occurrence
        let mut members: Vec<(usize, Occurrence)> = Vec::new();
        let mut complete = true;
        for (index, variant) in cluster.variants.iter().enumerate() {
            for (model, location) in &variant.occurrences {
                let found = place(location)
                    .and_then(|(kind, name)| by_place.get(&(model.clone(), kind, name)));
                match found {
                    Some(o) => members.push((index, o.clone())),
                    None => complete = false,
                }
            }
        }
        if !complete || members.len() < 2 {
            continue;
        }
        // the variants as their standalone bodies (the first copy of each)
        let mut bodies: Vec<Query> = Vec::new();
        for index in 0..cluster.variants.len() {
            let Some((_, o)) = members.iter().find(|(i, _)| *i == index) else {
                complete = false;
                break;
            };
            match single_query(&o.sql) {
                Some(q) if !setup.volatile(&o.sql) => bodies.push(q),
                _ => {
                    complete = false;
                    break;
                }
            }
        }
        if !complete {
            continue;
        }
        let mut fingerprints: Vec<&str> = cluster
            .variants
            .iter()
            .map(|v| v.fingerprint.as_str())
            .collect();
        fingerprints.sort();
        let fingerprint = format!("near:{}", fingerprints.join("|"));
        let occurrences: Vec<Occurrence> = members.iter().map(|(_, o)| o.clone()).collect();
        let readers: BTreeSet<String> = members.iter().map(|(_, o)| o.key.clone()).collect();
        let target = new_table(setup, &fingerprint, &occurrences, state, cached_words);
        if readers.contains(&target) || readers.iter().any(|r| round.depends_on(&target, r)) {
            continue;
        }
        let target_name = crate::sqltools::object_name(&target);
        let Ok(found) = plans(&bodies, &target_name) else {
            continue;
        };
        let readers_text = readers.iter().cloned().collect::<Vec<_>>().join(", ");
        for (position, plan) in found.iter().enumerate() {
            if deadline_passed(deadline) {
                return None;
            }
            let Some(delta) = factored(setup, state, round, &target, plan, &members) else {
                continue;
            };
            let suffix = match (position, plan.widened.is_some()) {
                (0, _) => "",
                (_, true) => " (disjunction)",
                (_, false) => " (unfiltered)",
            };
            let label = format!("factor superset {target} out of {readers_text}{suffix}");
            let after = columns_after_delta(setup, columns, &delta);
            let mut simple_changed = delta.changed.clone();
            for r in &readers {
                if deadline_passed(deadline) {
                    return None;
                }
                if let Some(sql) = delta.changed.get(r) {
                    simple_changed.insert(r.clone(), best(setup, sql, &after).remove(0));
                }
            }
            if simple_changed != delta.changed {
                out.push((
                    format!("{label} (simplified)"),
                    MoveDelta {
                        removed: Vec::new(),
                        changed: simple_changed,
                    },
                ));
            }
            out.push((label, delta));
        }
    }
    Some(out)
}

/// Delta with the superset table added and every member's body replaced by its thin caller.
fn factored(
    setup: &Setup,
    state: &BTreeMap<String, String>,
    round: &RoundIndex,
    target: &str,
    plan: &SupersetPlan,
    members: &[(usize, Occurrence)],
) -> Option<MoveDelta> {
    let mut changed: BTreeMap<String, String> = BTreeMap::new();
    changed.insert(target.to_string(), print(&plan.shared));
    for (index, occurrence) in members {
        let current = changed
            .get(&occurrence.key)
            .or_else(|| state.get(&occurrence.key))?
            .clone();
        let replaced = replace_body(setup, &current, occurrence, &plan.callers[*index])?;
        changed.insert(occurrence.key.clone(), replaced);
    }
    if round.has_oversized || changed.values().any(|s| s.len() > setup.max_sql_bytes) {
        return None;
    }
    Some(MoveDelta {
        removed: Vec::new(),
        changed,
    })
}
