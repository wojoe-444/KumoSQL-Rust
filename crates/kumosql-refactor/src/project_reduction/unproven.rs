//! What a run could not prove: the change itself, and read-only queries to check it with.
//!
//! Nothing here is evidence. A check query compares the rows of one output before and after the
//! change, on the caller's data; the caller runs it.

use std::collections::BTreeMap;

use kumosql_pipeline::Pipeline;
use serde_json::{json, Value};

use super::verify::file_changes;
use crate::pipeline_equivalence::inlined_for_check;

/// Appended to a dataset name to say where the proposed tables are built.
const PROPOSED: &str = "_proposed";

/// The change from `before` to `after` as an entry: `files` (with their new text), `diff`, and one
/// check query per `(model, why it did not hold)` of `failing`. `original` and `proposed` are
/// the two states loaded.
pub(super) fn entry(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
    original: &Pipeline,
    proposed: Option<&Pipeline>,
    failing: &[(String, String)],
) -> Value {
    let changes = file_changes(before, after);
    let diff: String = changes
        .iter()
        .map(|c| {
            crate::util::unified_diff(
                &c.path,
                before.get(&c.path).map(String::as_str),
                after.get(&c.path).map(String::as_str),
            )
        })
        .collect();
    let files: Vec<Value> = changes
        .iter()
        .map(|c| json!({"path": c.path, "action": c.action, "after": c.after}))
        .collect();
    let checks: Vec<Value> = proposed
        .map(|proposed| {
            failing
                .iter()
                .filter_map(|(model, reason)| check(original, proposed, model, reason))
                .collect()
        })
        .unwrap_or_default();
    json!({"files": files, "diff": diff, "checks": checks})
}

/// A query whose one value, `violations`, is 0 when `model` has the same rows, as often, in both
/// states. `None` when a state has no such model.
fn check(original: &Pipeline, proposed: &Pipeline, model: &str, reason: &str) -> Option<Value> {
    original.models.get(model)?;
    proposed.models.get(model)?;
    let mut notes: Vec<&str> = Vec::new();
    let inlined = inlined_for_check(original, model).zip(inlined_for_check(proposed, model));
    // tables read by name must be the same ones on both sides
    let inlined = inlined.filter(|((_, a), (_, b))| {
        a.union(b).all(|table| {
            original.models.get(table).map(|m| &m.sql) == proposed.models.get(table).map(|m| &m.sql)
        })
    });
    let (left, right) = match inlined {
        Some(((left, _), (right, _))) => {
            if left == right {
                notes.push(
                    "both sides are the same query once upstream models are pasted in: the change \
                     alters how often it is evaluated",
                );
            }
            (left, right)
        }
        None => {
            notes.push(
                "the queries could not be pasted together: build the changed models into the \
                 _proposed dataset first",
            );
            let parts = model.rsplit_once('.');
            let other = parts.map_or_else(
                || format!("{model}{PROPOSED}"),
                |(dataset, name)| format!("{dataset}{PROPOSED}.{name}"),
            );
            (
                format!("SELECT * FROM `{model}`"),
                format!("SELECT * FROM `{other}`"),
            )
        }
    };
    if reason.contains("nondeterministic") || reason.contains("breaks ties") {
        notes.push(
            "the query picks rows or values that can differ between runs: a count above 0 may be \
             noise, and 0 does not show it cannot differ",
        );
    }
    let sql = format!(
        "WITH kumosql_current AS (\n{left}\n), kumosql_proposed AS (\n{right}\n)\n\
         SELECT COUNT(*) AS violations FROM (\n  SELECT row_json FROM (\n    \
         SELECT TO_JSON_STRING(c) AS row_json, 1 AS side FROM kumosql_current AS c\n    \
         UNION ALL\n    SELECT TO_JSON_STRING(p), -1 FROM kumosql_proposed AS p\n  )\n  \
         GROUP BY row_json\n  HAVING SUM(side) != 0\n)"
    );
    let mut out = json!({"model": model, "sql": sql});
    if !notes.is_empty() {
        out["note"] = json!(notes.join("; "));
    }
    Some(out)
}
