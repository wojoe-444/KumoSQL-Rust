//! Scalar SQL UDFs in pipeline lineage: which definitions a model's calls resolve to.
//!
//! Column lineage reads each model's query with the calls of known scalar SQL functions replaced
//! by their bodies ([`kumosql_sql::udf`]), so `norm(state)` traces as the `CASE` its body
//! computes and an argument the body ignores is not a source. A model sees:
//!
//! * the persistent functions (`CREATE [OR REPLACE] FUNCTION ds.f ...`) any model, operation or
//!   pre/post operation of the project defines;
//! * the definitions the caller supplied with [`crate::Pipeline::add_function_definitions`]
//!   (temporary ones included: the caller vouches for them);
//! * the temporary functions (`CREATE TEMP FUNCTION f ...`) its own SQL, pre/post operations and
//!   incremental query define. Another model's temporary functions are never visible.
//!
//! A call that cannot be modeled safely stays as written and its arguments remain its sources;
//! each such call is an `udf_not_modeled` diagnostic naming the function and the reason, or an
//! `udf_reads_tables` one when the body reads tables, which are then reads of the caller. The
//! query [`crate::Pipeline::model_query`] returns is the query as written: tools that compare or
//! edit SQL see the calls, not the bodies. [`crate::Pipeline::modeled_functions`] lists what was
//! modeled per model.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};

use kumosql_sql::ast::{walk_expr, Expr, TableName, Visitor};
use kumosql_sql::scripts::{analyse_script, column_words};
use kumosql_sql::udf::{UdfExpansion, UdfRegistry};

use crate::pipeline::Pipeline;
use crate::types::{ColumnLineage, ColumnRef, Model, PipelineDiagnostic};

/// Persistent definitions found in `texts` and every definition the caller supplied.
pub(crate) fn project_registry(pipeline: &Pipeline, texts: &[&str]) -> UdfRegistry {
    let mut registry = UdfRegistry::new();
    for text in texts {
        registry.add_sql(text, false);
    }
    for text in &pipeline.function_definitions {
        registry.add_sql(text, true);
    }
    registry
}

/// The project's definitions and the temporary functions `model`'s own SQL defines.
pub(crate) fn model_registry<'a>(project: &'a UdfRegistry, model: &Model) -> Cow<'a, UdfRegistry> {
    let mut own = UdfRegistry::new();
    for text in std::iter::once(&model.sql)
        .chain(model.scripts())
        .chain(model.incremental_query.iter())
    {
        own.add_sql(text, true);
    }
    if own.is_empty() {
        return Cow::Borrowed(project);
    }
    let mut registry = project.clone();
    registry.extend(&own);
    Cow::Owned(registry)
}

/// What the bodies of one function read: the tables, and the words that may be their columns
/// (`None` when a body selects `*`).
#[derive(Debug, Default)]
pub(crate) struct BodyReads {
    pub tables: Vec<TableName>,
    pub words: Option<HashSet<String>>,
}

/// The tables that calls left as written read through their bodies, by function. A body whose
/// subqueries only read its own arguments (`UNNEST(arr)`) reads none.
pub(crate) fn body_reads(
    registry: &UdfRegistry,
    expansion: &UdfExpansion,
) -> BTreeMap<String, BodyReads> {
    let mut out = BTreeMap::new();
    for gap in &expansion.gaps {
        if out.contains_key(&gap.function) {
            continue;
        }
        let mut found = BodyReads {
            tables: Vec::new(),
            words: Some(HashSet::new()),
        };
        for body in registry.subqueries_of(&gap.function) {
            let tables = analyse_script(&body).all_reads();
            if tables.is_empty() {
                continue;
            }
            found.tables.extend(tables);
            match (column_words(&body), found.words.as_mut()) {
                (Some(more), Some(words)) => words.extend(more),
                _ => found.words = None,
            }
        }
        if !found.tables.is_empty() {
            out.insert(gap.function.clone(), found);
        }
    }
    out
}

/// The columns whose value calls one of the `functions` of their model that read tables.
pub(crate) fn body_columns(
    records: &BTreeMap<ColumnRef, ColumnLineage>,
    functions: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeSet<ColumnRef> {
    struct Calls<'a> {
        functions: &'a BTreeSet<String>,
        found: bool,
    }
    impl Visitor for Calls<'_> {
        fn visit_expr(&mut self, expr: &Expr) {
            let Expr::Function(call) = expr else { return };
            let written = call.name.parts();
            // either name may leave the project or the dataset out
            self.found |= self.functions.iter().any(|name| {
                let same = |(a, b): (&String, &str)| a.eq_ignore_ascii_case(b);
                written.iter().rev().zip(name.rsplit('.')).all(same)
            });
        }
    }
    if functions.is_empty() {
        return BTreeSet::new();
    }
    let calls = |record: &ColumnLineage| {
        let functions = functions.get(&record.column.table)?;
        let expr = kumosql_sql::parse_expr(record.expression.as_deref()?).ok()?;
        let mut calls = Calls {
            functions,
            found: false,
        };
        walk_expr(&expr, &mut calls);
        calls.found.then(|| record.column.clone())
    };
    records.values().filter_map(calls).collect()
}

/// One diagnostic per function and reason left as written: `udf_reads_tables` when `reads` has
/// the function, `udf_not_modeled` otherwise.
pub(crate) fn gap_diagnostics(
    model: &str,
    expansion: &UdfExpansion,
    reads: &BTreeMap<String, BodyReads>,
) -> Vec<PipelineDiagnostic> {
    expansion
        .gaps
        .iter()
        .map(|gap| {
            if let Some(found) = reads.get(&gap.function) {
                return PipelineDiagnostic::new(
                    model,
                    "udf_reads_tables",
                    format!(
                        "calls of `{}` read {} table(s) through its body; their columns are not among the sources of the values it returns",
                        gap.function,
                        found.tables.len()
                    ),
                );
            }
            PipelineDiagnostic::new(
                model,
                "udf_not_modeled",
                format!(
                    "calls of `{}` are not modeled ({}): {}; their value is traced to their arguments only",
                    gap.function,
                    gap.reason.code(),
                    gap.reason
                ),
            )
        })
        .collect()
}
