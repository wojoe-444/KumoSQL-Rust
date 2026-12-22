//! Metric consistency: one normalized description of everything that determines the value of an
//! output column.
//!
//! Two columns can share SELECT text and still be different metrics (a `WHERE`, a filter an
//! upstream model applies, a join that repeats rows, another grain), and two columns written
//! differently can be the same metric (`COUNTIF(p)`, `SUM(IF(p, 1, 0))`). A
//! [`MetricDefinition`] states what the column is: the aggregate and what it aggregates, the
//! condition inside it, a division's numerator and denominator, constants pulled out as a scale,
//! the rows it reads (every filter, tagged with the model that wrote it), the grain it is computed
//! at, the joins that can repeat rows and how `NULL` is handled. Whatever cannot be resolved
//! (templates, UDFs, missing schema, a `UNION`) is listed in `unresolved` with a reason, and the
//! rest of the definition is still filled in. [`union_branch_metric_definitions`] reads a column
//! of a `UNION` as one definition per branch.
//!
//! The definition is data, not a verdict: it reports a fan-out join without saying how bad it is
//! and it never claims two columns are the same metric. [`MetricDefinition::semantic_eq`] is the
//! only comparison offered, and it is `false` whenever something is unresolved.
//!
//! See `docs/metric-consistency.md`.

mod candidates;
mod consistency;
mod definition;
mod derive;
pub(crate) mod diff;
mod locate;
pub(crate) mod malloy_metrics;
pub(crate) mod predicate;
mod rational;

pub use candidates::*;
pub use consistency::*;
pub use definition::*;
pub use diff::*;
pub use malloy_metrics::*;

use kumosql_pipeline::table_profile::DeclaredGrains;
use kumosql_pipeline::Pipeline;

use derive::Deriver;

/// What the definitions may assume about keys.
#[derive(Debug, Clone, Default)]
pub struct MetricDefinitionOptions {
    /// Columns somebody declares unique, by model or source table key. Joins to a table with a
    /// proven key on the join columns are not reported as fan-out risks. Beyond these, the keys
    /// the project itself states (declaration `uniqueKey`, model assertions) and the grains the
    /// table profile derives are used.
    pub declared_grains: DeclaredGrains,
}

/// The definition of one output column. `model` is a model key or name; an unknown model or
/// column gives a definition whose `unresolved` says so. Never panics on odd input.
pub fn metric_definition(
    pipeline: &Pipeline,
    model: &str,
    column: &str,
    options: &MetricDefinitionOptions,
) -> MetricDefinition {
    let key = pipeline
        .resolve(model)
        .filter(|k| pipeline.models.contains_key(k))
        .unwrap_or_else(|| model.to_string());
    let mut deriver = Deriver::new(pipeline, options);
    deriver.describe(&key, column)
}

/// One definition of a column per branch of the `UNION` it comes from, in written order, whether
/// the branches are matched by position or `BY NAME`. The `UNION` may be the model's whole query,
/// or sit in a CTE, subquery or upstream model whose column the `SELECT`s above pass through (as
/// is, or under rounding, a constant scale or a `COALESCE` default); the filters of every
/// `SELECT` over the union, `SELECT *` included, apply to every branch (as for
/// [`metric_definition`]). Nested unions are flattened. A branch that lacks the column (`FULL` or
/// `LEFT ... BY NAME`) has the measure `NULL`. Any other column gives just [`metric_definition`],
/// as does a column of an `INTERSECT`, an `EXCEPT` or a union BigQuery rejects, or with very many
/// branches.
pub fn union_branch_metric_definitions(
    pipeline: &Pipeline,
    model: &str,
    column: &str,
    options: &MetricDefinitionOptions,
) -> Vec<MetricDefinition> {
    let key = pipeline
        .resolve(model)
        .filter(|k| pipeline.models.contains_key(k))
        .unwrap_or_else(|| model.to_string());
    Deriver::new(pipeline, options).describe_branches(&key, column)
}

/// The definition of every output column of every model, sorted by `(model, column)`.
pub fn metric_definitions(
    pipeline: &Pipeline,
    options: &MetricDefinitionOptions,
) -> Vec<MetricDefinition> {
    let mut deriver = Deriver::new(pipeline, options);
    let mut out = Vec::new();
    for (key, model) in &pipeline.models {
        if !model.is_query() {
            continue;
        }
        let mut columns = pipeline.output_columns(key);
        columns.sort();
        columns.dedup();
        for column in columns {
            out.push(deriver.describe(key, &column));
        }
    }
    out.sort_by(|a, b| (&a.model, &a.column).cmp(&(&b.model, &b.column)));
    out
}

/// The definition of every output column of one model, sorted by column. Empty when the pipeline
/// has no such model.
pub fn model_metric_definitions(
    pipeline: &Pipeline,
    model: &str,
    options: &MetricDefinitionOptions,
) -> Vec<MetricDefinition> {
    let Some(key) = pipeline
        .resolve(model)
        .filter(|k| pipeline.models.contains_key(k))
    else {
        return Vec::new();
    };
    let mut deriver = Deriver::new(pipeline, options);
    let mut columns = pipeline.output_columns(&key);
    columns.sort();
    columns.dedup();
    columns
        .into_iter()
        .map(|column| deriver.describe(&key, &column))
        .collect()
}
