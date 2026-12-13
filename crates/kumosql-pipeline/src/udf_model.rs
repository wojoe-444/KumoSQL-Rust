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
//! each such call is an `udf_not_modeled` diagnostic naming the function and the reason. The
//! query [`crate::Pipeline::model_query`] returns is the query as written: tools that compare or
//! edit SQL see the calls, not the bodies. [`crate::Pipeline::modeled_functions`] lists what was
//! modeled per model.

use std::borrow::Cow;

use kumosql_sql::udf::{UdfExpansion, UdfRegistry};

use crate::pipeline::Pipeline;
use crate::types::{Model, PipelineDiagnostic};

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

/// One `udf_not_modeled` diagnostic per function and reason left as written.
pub(crate) fn gap_diagnostics(model: &str, expansion: &UdfExpansion) -> Vec<PipelineDiagnostic> {
    expansion
        .gaps
        .iter()
        .map(|gap| {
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
