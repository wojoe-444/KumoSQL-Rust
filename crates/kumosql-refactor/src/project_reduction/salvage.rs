//! When the rewritten project does not re-prove as a whole, keep the rewrites that do.
//!
//! Rewrites are grouped by the tables they touch: two changed tables that read one another, now
//! or before, belong to one group, so a rewrite that depends on another goes or stays with it.
//! Groups are added one at a time to the removal-only patch, and the whole patched project is
//! proved again each time: what is returned was proved as it is, never assumed from the parts.

use super::*;
use crate::table_minimizer::TableMinimization;

/// The changed tables of `m`, grouped.
fn groups(
    project: &Project,
    plan: &Plan,
    m: &TableMinimization,
) -> (BTreeSet<String>, Vec<BTreeSet<String>>) {
    let mut changed: BTreeSet<String> = plan
        .needed
        .iter()
        .filter(|k| m.tables.get(*k) != project.sql.get(*k))
        .cloned()
        .collect();
    changed.extend(m.added.iter().cloned());
    let by_name: BTreeMap<String, &String> =
        changed.iter().map(|k| (k.to_lowercase(), k)).collect();
    let mut joined: BTreeMap<&String, BTreeSet<&String>> = BTreeMap::new();
    for key in &changed {
        let mut reads: Vec<&String> = project
            .reads
            .get(key)
            .into_iter()
            .flatten()
            .filter_map(|r| changed.get(r))
            .collect();
        if let Some(query) = m
            .tables
            .get(key)
            .and_then(|sql| crate::sqltools::query_or_error(sql).ok())
        {
            for table in query.referenced_tables() {
                let parts = [
                    table.project.as_deref(),
                    table.dataset.as_deref(),
                    Some(table.name.as_str()),
                ];
                let name = parts.into_iter().flatten().collect::<Vec<_>>().join(".");
                let found = by_name.get(&name.to_lowercase()).copied().or_else(|| {
                    project
                        .pipeline
                        .resolve(&name)
                        .and_then(|k| changed.get(&k))
                });
                reads.extend(found);
            }
        }
        for other in reads {
            joined.entry(key).or_default().insert(other);
            joined.entry(other).or_default().insert(key);
        }
    }
    let mut seen: BTreeSet<&String> = BTreeSet::new();
    let mut out = Vec::new();
    for key in &changed {
        if seen.contains(key) {
            continue;
        }
        let mut group = BTreeSet::new();
        let mut todo = vec![key];
        while let Some(next) = todo.pop() {
            if seen.insert(next) {
                group.insert(next.clone());
                todo.extend(joined.get(next).into_iter().flatten().copied());
            }
        }
        out.push(group);
    }
    (changed, out)
}

/// `m` with only the changes to the tables of `accepted`.
fn only(
    project: &Project,
    m: &TableMinimization,
    changed: &BTreeSet<String>,
    accepted: &BTreeSet<String>,
) -> TableMinimization {
    let mut out = m.clone();
    out.added.retain(|k| accepted.contains(k));
    for key in changed.difference(accepted) {
        match project.sql.get(key) {
            Some(sql) => out.tables.insert(key.clone(), sql.clone()),
            None => out.tables.remove(key),
        };
    }
    out.moves.retain(|text| {
        !text
            .split_whitespace()
            .any(|word| changed.contains(word) && !accepted.contains(word))
    });
    let moves: BTreeSet<&String> = out.moves.iter().collect();
    out.move_ids.retain(|entry| {
        entry["move"]
            .as_str()
            .is_some_and(|text| moves.iter().any(|m| *m == text))
    });
    out
}

/// The project's files with a patch applied.
fn patched(project: &Project, changes: &[FileChange]) -> BTreeMap<String, String> {
    let mut files = project.files.clone();
    for change in changes {
        if change.action == "delete" {
            files.remove(&change.path);
        } else {
            files.insert(change.path.clone(), change.after.clone());
        }
    }
    files
}

/// The largest entry a rejected move is shown as.
const MAX_ENTRY_BYTES: usize = 64 * 1024;

/// Add to `result.unproven` each move the search rejected from its answer for want of an admitted
/// proof: the files with it, on top of `result`'s patch, and a check for each output it left
/// unproven. `result` itself does not change.
pub(super) fn offer_rejected_moves(
    project: &Project,
    plan: &mut Plan,
    m: &TableMinimization,
    result: &mut ProjectReduction,
    table_type: &str,
    notes: &[String],
    timeout: Option<Duration>,
    in_memory_pipeline: bool,
) {
    let settlement = plan.settlement.clone();
    let mut too_large = 0usize;
    for offer in &m.unproved_moves {
        let mut moved = m.clone();
        moved.tables = offer.tables.clone();
        moved.added = offer.added.clone();
        moved.moves.push(offer.label.clone());
        let after: Vec<(String, String)> = moved
            .tables
            .iter()
            .filter(|(k, _)| plan.needed.contains(*k) || moved.added.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        plan.settlement = migration::settle(project, plan, &after, &moved.moves, timeout);
        if !plan.settlement.refused.is_empty() {
            continue;
        }
        let (mut candidate, final_sql, added) =
            build_with_state(project, plan, Some(&moved), table_type, notes, false);
        refuse_removed_reads(project, plan, &final_sql, &mut candidate);
        // a move that could not be written back has no SQL of its own to show
        if candidate
            .notes
            .iter()
            .any(|n| !notes.contains(n) && !result.notes.contains(n))
        {
            continue;
        }
        let before = patched(project, &result.files);
        let with_move = patched(project, &candidate.files);
        let proposed = if in_memory_pipeline {
            Some(Pipeline::from_queries(
                final_sql.iter().chain(added.iter()),
                None,
            ))
        } else {
            kumosql_pipeline::load_from_files(&with_move, None).ok()
        };
        let mut entry = unproven::entry(
            &before,
            &with_move,
            &project.pipeline,
            proposed.as_ref(),
            &offer.failing,
        );
        let empty = |key: &str| entry[key].as_array().is_none_or(Vec::is_empty);
        if empty("files") || empty("checks") {
            continue;
        }
        entry["moves"] = json!([offer.label]);
        entry["unproved"] = json!(offer
            .failing
            .iter()
            .map(|(model, reason)| json!({"model": model, "reason": reason}))
            .collect::<Vec<_>>());
        if entry.to_string().len() > MAX_ENTRY_BYTES {
            too_large += 1;
            continue;
        }
        result.unproven.push(entry);
    }
    plan.settlement = settlement;
    if too_large > 0 {
        result.notes.push(format!(
            "{too_large} rejected moves are too large to show under unproven"
        ));
    }
}

/// The best patch: the removal-only `base` plus every group of rewrites of `m` the whole
/// project still proves with, and the SQL it leaves. The groups left out are in
/// [`ProjectReduction::unproven`].
pub(super) fn keep_proven_rewrites(
    project: &Project,
    plan: &mut Plan,
    m: &TableMinimization,
    base: (ProjectReduction, BTreeMap<String, String>),
    table_type: &str,
    notes: &[String],
    timeout: Option<Duration>,
    in_memory_pipeline: bool,
) -> (ProjectReduction, BTreeMap<String, String>) {
    let (changed, groups) = groups(project, plan, m);
    let (mut best, mut best_sql) = base;
    let mut settlement = plan.settlement.clone();
    let mut accepted: BTreeSet<String> = BTreeSet::new();
    let mut unproven: Vec<Value> = Vec::new();
    let mut kept = 0usize;
    for group in &groups {
        let trial: BTreeSet<String> = accepted.union(group).cloned().collect();
        let filtered = only(project, m, &changed, &trial);
        let after: Vec<(String, String)> = filtered
            .tables
            .iter()
            .filter(|(k, _)| plan.needed.contains(*k) || filtered.added.contains(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        plan.settlement = migration::settle(project, plan, &after, &filtered.moves, timeout);
        let refused = plan.settlement.refused.clone();
        let (mut candidate, final_sql, added) =
            build_with_state(project, plan, Some(&filtered), table_type, notes, false);
        if in_memory_pipeline {
            verify_pipeline(project, &mut candidate, plan, &final_sql, &added, timeout);
        } else {
            verify(project, &mut candidate, plan, timeout);
        }
        refuse_removed_reads(project, plan, &final_sql, &mut candidate);
        if candidate.verified && refused.is_empty() {
            candidate.timed_out |= best.timed_out;
            best = candidate;
            best_sql = final_sql;
            settlement = plan.settlement.clone();
            accepted = trial;
            kept += 1;
            continue;
        }
        best.timed_out |= candidate.timed_out;
        let why: Vec<String> = candidate
            .notes
            .iter()
            .filter(|n| !notes.contains(n))
            .cloned()
            .collect();
        let mut failing: Vec<(String, String)> = plan
            .kept
            .iter()
            .filter_map(|name| {
                let prefix = format!("{name} did not re-prove: ");
                why.iter()
                    .find_map(|n| n.strip_prefix(&prefix))
                    .map(|reason| (name.clone(), reason.to_string()))
            })
            .collect();
        if failing.is_empty() {
            let reason = why
                .first()
                .cloned()
                .unwrap_or_else(|| "the patched project did not re-prove".into());
            failing = plan
                .kept
                .iter()
                .map(|name| (name.clone(), reason.clone()))
                .collect();
        }
        let before = patched(project, &best.files);
        let with_group = patched(project, &candidate.files);
        let proposed = if in_memory_pipeline {
            Some(Pipeline::from_queries(
                final_sql.iter().chain(added.iter()),
                None,
            ))
        } else {
            kumosql_pipeline::load_from_files(&with_group, None).ok()
        };
        let mut entry = unproven::entry(
            &before,
            &with_group,
            &project.pipeline,
            proposed.as_ref(),
            &failing,
        );
        entry["moves"] = json!(m
            .moves
            .iter()
            .filter(|text| text.split_whitespace().any(|w| group.contains(w)))
            .collect::<Vec<_>>());
        entry["unproved"] = json!(failing
            .iter()
            .map(|(model, reason)| json!({"model": model, "reason": reason}))
            .collect::<Vec<_>>());
        unproven.push(entry);
    }
    plan.settlement = settlement;
    if !unproven.is_empty() {
        best.notes.push(if kept == 0 {
            "the rewritten queries did not re-prove after writing them back; only unneeded actions \
             were removed. See unproven for the rewrites and their check queries"
                .into()
        } else {
            format!(
                "{} of {} independent rewrites did not re-prove after writing them back and were \
                 left out; see unproven for them and their check queries",
                unproven.len(),
                groups.len()
            )
        });
    }
    best.unproven = unproven;
    (best, best_sql)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table_minimizer::{minimize_tables, MinimizeOptions};

    fn project() -> Project {
        let files: BTreeMap<String, String> = [
            (
                "workflow_settings.yaml",
                "defaultProject: shop\ndefaultDataset: reporting\n",
            ),
            (
                "definitions/orders.sqlx",
                "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"orders\" }\n",
            ),
            (
                "definitions/stores.sqlx",
                "config { type: \"declaration\", database: \"shop\", schema: \"raw\", name: \"stores\" }\n",
            ),
            (
                "definitions/stg_orders.sqlx",
                "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"orders\")} WHERE status = 'paid'\n",
            ),
            (
                "definitions/int_orders.sqlx",
                "config { type: \"view\" }\nSELECT id, amount FROM ${ref(\"stg_orders\")} WHERE amount > 0\n",
            ),
            (
                "definitions/mart_orders.sqlx",
                "config { type: \"table\" }\nSELECT id FROM ${ref(\"int_orders\")} WHERE amount > 10\n",
            ),
            (
                "definitions/stg_stores.sqlx",
                "config { type: \"view\" }\nSELECT store_id, region FROM ${ref(\"stores\")} WHERE active\n",
            ),
            (
                "definitions/mart_stores.sqlx",
                "config { type: \"table\" }\nSELECT store_id FROM ${ref(\"stg_stores\")} WHERE region = 'north'\n",
            ),
        ]
        .into_iter()
        .map(|(p, t)| (p.to_string(), t.to_string()))
        .collect();
        load_project(files, None).unwrap()
    }

    /// A rewrite of one chain that changes its rows is left out with every rewrite of that chain;
    /// the other chain's stays, and the kept state is proved as a whole.
    #[test]
    fn a_rewrite_that_does_not_reprove_drops_only_its_own_group() {
        let project = project();
        let options = ReduceOptions::default();
        let keep = ["mart_orders".to_string(), "mart_stores".to_string()];
        let mut plan = plan(&project, &keep, &options).unwrap();
        let mut m = minimize_tables(
            &plan.tables,
            &plan.protected,
            &MinimizeOptions {
                sources: plan.sources.clone(),
                admission: plan.admission,
                lower_score_only: true,
                ..MinimizeOptions::default()
            },
        )
        .unwrap();
        assert!(!m.moves.is_empty(), "{m:?}");
        let orders = "shop.reporting.mart_orders".to_string();
        let changed = m.tables[&orders].replace("> 10", "> 11");
        assert_ne!(changed, m.tables[&orders]);
        m.tables.insert(orders.clone(), changed);

        let (mut base, base_sql, added) =
            build_with_state(&project, &plan, None, "view", &[], false);
        verify(&project, &mut base, &plan, None);
        assert!(base.verified && added.is_empty(), "{:?}", base.notes);
        let (result, sql) = keep_proven_rewrites(
            &project,
            &mut plan,
            &m,
            (base, base_sql),
            "view",
            &[],
            None,
            false,
        );

        assert!(result.verified, "{:?}", result.notes);
        let removed: Vec<&str> = result
            .removed
            .iter()
            .filter_map(|e| e["model"].as_str())
            .collect();
        assert_eq!(removed, ["shop.reporting.stg_stores"]);
        assert!(sql.contains_key("shop.reporting.int_orders"));
        assert_eq!(sql[&orders], project.sql[&orders]);
        assert_eq!(result.unproven.len(), 1, "{:#?}", result.unproven);
        let left_out = &result.unproven[0];
        assert_eq!(left_out["unproved"][0]["model"], orders.as_str());
        let check = left_out["checks"][0]["sql"].as_str().unwrap();
        assert!(
            check.contains("> 11") && check.contains("violations"),
            "{check}"
        );
        assert!(left_out["diff"].as_str().unwrap().contains("> 11"));
    }
}
