//! Prove two metrics equal, or show where and by how much they differ.
//!
//! A [`MetricDiff`](kumosql_analysis::metrics::MetricDiff) says how two metric definitions
//! differ. This module says whether the difference matters on the project's data, in four
//! parts, for a pair of output columns at a grain both can be compared at:
//!
//! 1. **Prove.** Each metric becomes a query at the shared grain over the model with every
//!    upstream model inlined (see [`crate::pipeline_equivalence::inlined`]; incremental, scripted
//!    and nondeterministic models are never read as their query), and the prover decides whether
//!    the two queries return the same rows under the project's declared facts. `equivalent` is
//!    reported only when the prover proves it, and lists the facts it used. A prover that cannot
//!    decide gives `unknown`, never `equivalent`.
//! 2. **Counterexample.** If the pair is not proven, a bounded search looks for source rows,
//!    within the declared constraints, on which the two queries evaluate and differ. A found
//!    database is checked again outside the search before it is reported as `different`.
//! 3. **Size the gap.** Read-only SQL over the models' real tables computes both metrics side by
//!    side at the shared grain: absolute and relative differences, the share of keys that
//!    differ, and the top keys. Snapshot pinning and tolerance are the options of `reconcile-sql`.
//! 4. **Attribute.** For each difference of the diff, one query turns that difference off alone
//!    and compares the adjusted metric with the other side.
//!
//! One output column of one model, named on both sides, is `equivalent` to itself: there is
//! nothing to prove or search for, whether or not a grain is known.
//!
//! Differences the facts make vacuous (a condition that holds for every row, a `COALESCE` on a
//! column that is never `NULL`) are marked, each with the facts used.
//!
//! Nothing here runs SQL, reads data or contacts a service; the SQL it writes is text, and every
//! string is checked with `validate_readonly_query`.
//!
//! See `docs/metric-consistency.md`.

#![allow(clippy::result_large_err, clippy::large_enum_variant)]

mod attribution;
mod counterexample;
mod facts;
mod grain;
mod sqlgen;
mod types;
mod vacuity;

use kumosql_analysis::metrics::{
    diff_metrics, metric_definition, ColumnRef, MetricDefinition, MetricDiff,
};
use kumosql_contracts::prove_equivalent_with_bridge;
use kumosql_pipeline::table_profile::profile_pipeline;
use kumosql_pipeline::Pipeline;
use kumosql_prover::{
    EquivalenceStatus, ProveOptions, ResolutionKind, UnknownReasonCode, VerdictReason,
};

use crate::pipeline_equivalence::{inlined, opaque, stored_rows_differ};
use crate::sqltools::{physical_reads, run_dependent, single_query};
use facts::ProofFacts;
use grain::{typed, GrainPlan};
use sqlgen::SideSelect;

pub use types::*;

/// Whether two output columns hold the same metric, proven or refuted where possible, with the
/// SQL that sizes the gap over the real tables and one query per difference. `a` and `b` name
/// the model (by name or key) and the output column.
pub fn prove_metric_pair(
    pipeline: &Pipeline,
    a: &ColumnRef,
    b: &ColumnRef,
    options: &MetricProofOptions,
) -> MetricProof {
    let (left_key, left_column) = resolve(pipeline, a);
    let (right_key, right_column) = resolve(pipeline, b);
    let left_def = metric_definition(pipeline, &left_key, &left_column, &options.definition);
    let right_def = metric_definition(pipeline, &right_key, &right_column, &options.definition);
    let diff: MetricDiff = diff_metrics(&left_def, &right_def);
    let facts = ProofFacts::of(pipeline);

    let profiles = profile_pipeline(pipeline, &options.definition.declared_grains);
    let plan = grain::plan(
        &left_def,
        &right_def,
        &grain::outputs(profiles.get(&left_key)),
        &grain::outputs(profiles.get(&right_key)),
    );
    let vacuous = vacuity::vacuous_differences(&diff, &left_def, &right_def, &facts);

    let mut proof = MetricProof {
        left: ColumnRef {
            model: left_key.clone(),
            column: left_column.clone(),
        },
        right: ColumnRef {
            model: right_key.clone(),
            column: right_column.clone(),
        },
        grain: plan.shared(),
        verdict: MetricVerdict::Unknown {
            reason: not_started(),
            detail: String::new(),
            no_counterexample: None,
        },
        diff,
        vacuous,
        counterexample: None,
        gap_sql: None,
        gap_sql_unavailable: None,
        attribution: Vec::new(),
        withheld_facts: facts.withheld.clone(),
    };
    // One column of one model is the same metric as itself, known grain or not. Both sides
    // read one project under one set of options, so nothing else can tell them apart.
    let itself = (&left_key, &left_column) == (&right_key, &right_column)
        && is_output_column(pipeline, &left_key, &left_column);
    if itself {
        proof.verdict = MetricVerdict::Equivalent {
            facts: Vec::new(),
            assumptions: vec![SAME_COLUMN_PREMISE.into()],
            method: Some("identical".into()),
        };
    }

    let GrainPlan::Comparable {
        keys,
        left_roll,
        right_roll,
        ..
    } = &plan
    else {
        if let GrainPlan::Not { reason, .. } = &plan {
            if !itself {
                proof.verdict = MetricVerdict::Unknown {
                    reason: reason.clone(),
                    detail: "the two metrics have no grain both can be compared at".into(),
                    no_counterexample: None,
                };
            }
            proof.gap_sql_unavailable = Some(reason.clone());
        }
        proof.attribution = attribution::queries(&attribution::Inputs {
            diff: &proof.diff,
            left: &left_def,
            right: &right_def,
            plan: &plan,
            options: &options.gap,
        });
        return proof;
    };

    // the metric queries at the shared grain, over the inlined models
    let key_names: Vec<String> = (0..keys.len()).map(grain::key_name).collect();
    let side = |columns: Vec<&String>, value: &str| SideSelect {
        keys: columns
            .into_iter()
            .zip(key_names.iter())
            .map(|(c, n)| (c.clone(), n.clone()))
            .collect(),
        value: value.to_string(),
    };
    let left_side = side(keys.iter().map(|k| &k.left).collect(), &left_column);
    let right_side = side(keys.iter().map(|k| &k.right).collect(), &right_column);

    if !itself {
        let queries = (|| -> Result<(String, String), VerdictReason> {
            let l = inline_side(pipeline, &left_key)?;
            let r = inline_side(pipeline, &right_key)?;
            Ok((
                sqlgen::metric_select(&format!("({l}) AS kumo_model"), &left_side, *left_roll),
                sqlgen::metric_select(&format!("({r}) AS kumo_model"), &right_side, *right_roll),
            ))
        })();
        match queries {
            Err(reason) => {
                proof.verdict = MetricVerdict::Unknown {
                    detail: reason.resolution.detail.clone(),
                    reason,
                    no_counterexample: None,
                };
            }
            Ok((left_sql, right_sql)) => decide(
                &mut proof,
                &facts,
                &left_sql,
                &right_sql,
                keys.len(),
                options,
            ),
        }
    }

    // the gap over the real tables
    match real_gap(
        pipeline,
        &left_key,
        &right_key,
        &left_side,
        &right_side,
        (*left_roll, *right_roll),
        options,
    ) {
        Ok(gap) => proof.gap_sql = Some(gap),
        Err(reason) => proof.gap_sql_unavailable = Some(reason),
    }
    proof.attribution = attribution::queries(&attribution::Inputs {
        diff: &proof.diff,
        left: &left_def,
        right: &right_def,
        plan: &plan,
        options: &options.gap,
    });
    proof
}

const SAME_COLUMN_PREMISE: &str = "both sides name the same output column of the same model, so the metric is compared with itself; this says nothing about two builds of the model";

/// Whether `key` is a model of the project that writes exactly one column called `column`.
fn is_output_column(pipeline: &Pipeline, key: &str, column: &str) -> bool {
    pipeline.models.contains_key(key)
        && pipeline
            .output_columns(key)
            .iter()
            .filter(|c| c.eq_ignore_ascii_case(column))
            .count()
            == 1
}

fn not_started() -> VerdictReason {
    typed(
        UnknownReasonCode::InvalidRequest,
        ResolutionKind::ReviseInput,
        "metric proof",
        "no proof was attempted",
    )
}

/// The model key and the output column as the model writes it.
fn resolve(pipeline: &Pipeline, column: &ColumnRef) -> (String, String) {
    let key = pipeline
        .resolve(&column.model)
        .filter(|k| pipeline.models.contains_key(k))
        .unwrap_or_else(|| column.model.clone());
    let written = pipeline
        .output_columns(&key)
        .into_iter()
        .find(|c| c.eq_ignore_ascii_case(&column.column))
        .unwrap_or_else(|| column.column.clone());
    (key, written)
}

/// The model's query with every upstream model inlined, or why that cannot be.
fn inline_side(pipeline: &Pipeline, key: &str) -> Result<String, VerdictReason> {
    let Some(model) = pipeline.models.get(key) else {
        return Err(typed(
            UnknownReasonCode::MissingSchema,
            ResolutionKind::SchemaColumn,
            "metric proof: model",
            format!("{key} is not a model of the loaded project"),
        ));
    };
    let blocker = |code: UnknownReasonCode, detail: String| {
        typed(
            code,
            ResolutionKind::ReviseInput,
            &format!("metric proof: {key}"),
            detail,
        )
    };
    if opaque(model) {
        return Err(blocker(
            if model.sql.contains("__sqlx_token_") || model.sql.contains("${") {
                UnknownReasonCode::MaskedTemplate
            } else {
                UnknownReasonCode::UnsupportedSyntax
            },
            format!("{key} could not be read as a plain query"),
        ));
    }
    let why = stored_rows_differ(model);
    if !why.is_empty() {
        return Err(blocker(
            UnknownReasonCode::StatementMismatch,
            format!("{key} {why}, so its table is not the result of its query"),
        ));
    }
    if let Some((sql, _)) = inlined(pipeline, key, &[]) {
        return Ok(sql);
    }
    // find the upstream model that cannot be read as its query
    let mut seen = std::collections::BTreeSet::new();
    let mut stack = vec![key.to_string()];
    while let Some(current) = stack.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        let Some(m) = pipeline.models.get(&current) else {
            continue;
        };
        if current != key {
            if opaque(m) {
                return Err(blocker(
                    UnknownReasonCode::MaskedTemplate,
                    format!("the upstream model {current} could not be read as a plain query"),
                ));
            }
            let why = stored_rows_differ(m);
            if !why.is_empty() {
                return Err(blocker(
                    UnknownReasonCode::StatementMismatch,
                    format!("the upstream model {current} {why}, so it is not read as its query"),
                ));
            }
        }
        if let Some(q) = single_query(&m.sql) {
            let volatile = run_dependent(&q);
            if !volatile.is_empty() {
                return Err(blocker(
                    UnknownReasonCode::Nondeterministic,
                    format!("{current} {volatile}"),
                ));
            }
            for read in physical_reads(&q) {
                if let Some(next) = pipeline.resolve(&read) {
                    if pipeline.models.contains_key(&next) {
                        stack.push(next);
                    }
                }
            }
        }
    }
    Err(blocker(
        UnknownReasonCode::SizeLimit,
        "the models cannot be inlined into one query (a cycle, or the query is too large)".into(),
    ))
}

/// Prove, search and set the verdict.
fn decide(
    proof: &mut MetricProof,
    facts: &ProofFacts,
    left_sql: &str,
    right_sql: &str,
    key_count: usize,
    options: &MetricProofOptions,
) {
    let prove_options = ProveOptions {
        schema: Some(facts.schema.clone()),
        counterexamples: false,
        timeout: options.timeout,
        ..ProveOptions::default()
    };
    let bridged = prove_equivalent_with_bridge(left_sql, right_sql, &facts.bridge, &prove_options);
    let result = &bridged.result;
    if result.status == EquivalenceStatus::Proven {
        let mut assumptions = result.assumptions.clone();
        assumptions.sort();
        assumptions.dedup();
        proof.verdict = MetricVerdict::Equivalent {
            facts: facts.used(&assumptions),
            assumptions,
            method: result.proof_method.clone(),
        };
        return;
    }
    // not proven: look for rows on which the two differ
    let no_counterexample = match counterexample::search(
        left_sql,
        right_sql,
        &facts.applied_schema,
        &options.search,
        key_count,
    ) {
        counterexample::Search::Found(found) => {
            proof.verdict = MetricVerdict::Different {
                summary: format!(
                    "on {} source row(s) the two metrics return different values",
                    found.tables.values().map(|t| t.rows.len()).sum::<usize>()
                ),
            };
            proof.counterexample = Some(found);
            return;
        }
        counterexample::Search::NotFound => {
            Some(typed(
                UnknownReasonCode::Budget,
                ResolutionKind::RaiseLimit,
                "metric proof: counterexample search",
                format!(
                    "{} databases of up to {} rows per table were tried and none separates the two metrics (this does not show they are equal); raise the search bound",
                    options.search.trials, options.search.max_rows
                ),
            ))
        }
        counterexample::Search::Unsearchable(why) => {
            Some(typed(
                UnknownReasonCode::UnsupportedSyntax,
                ResolutionKind::ReviseInput,
                "metric proof: counterexample search",
                why,
            ))
        }
    };
    let reason = result
        .unknown_reason
        .clone()
        .unwrap_or_else(|| VerdictReason::from_text(&result.reason, "metric proof"));
    proof.verdict = MetricVerdict::Unknown {
        reason,
        detail: result.reason.clone(),
        no_counterexample,
    };
}

/// The gap SQL over the models' tables.
fn real_gap(
    pipeline: &Pipeline,
    left_key: &str,
    right_key: &str,
    left: &SideSelect,
    right: &SideSelect,
    rolls: (Option<grain::Roll>, Option<grain::Roll>),
    options: &MetricProofOptions,
) -> Result<GapSql, VerdictReason> {
    let unavailable = |detail: String| {
        typed(
            UnknownReasonCode::InvalidRequest,
            ResolutionKind::ReviseInput,
            "metric proof: gap SQL",
            detail,
        )
    };
    let mut notes = Vec::new();
    for key in [left_key, right_key] {
        let Some(model) = pipeline.models.get(key) else {
            return Err(unavailable(format!("{key} is not a model of the project")));
        };
        if !model.is_query() {
            return Err(unavailable(format!("{key} does not write a table")));
        }
        if model.disabled {
            notes.push(format!("{key} is disabled, so its table may not exist"));
        }
    }
    let pin = options.gap.snapshot.as_ref();
    let select = |key: &str, side: &SideSelect, roll| -> Result<String, VerdictReason> {
        let sql = sqlgen::metric_select(&sqlgen::table(key), side, roll);
        sqlgen::pinned(&sql, pin)
            .map_err(|e| unavailable(format!("the snapshot could not be pinned: {e}")))
    };
    let l = select(left_key, left, rolls.0)?;
    let r = select(right_key, right, rolls.1)?;
    notes.push(format!(
        "reads the tables {left_key} and {right_key}; the keys are joined with a FULL OUTER JOIN, and a NULL key equals a NULL key"
    ));
    if let Some(pin) = pin {
        notes.push(format!(
            "every base-table read uses {} (one shared value; a view cannot be time-travelled and is read as it is)",
            pin.clause()
        ));
    }
    match &options.gap.tolerance {
        Some(t) => notes.push(format!(
            "two finite numbers agree when ABS(a - b) is within the tolerance (value {:e}, {})",
            t.value,
            match t.mode {
                kumosql_prover::ToleranceMode::Absolute => "absolute",
                kumosql_prover::ToleranceMode::Relative => "relative to the larger value",
            }
        )),
        None => notes.push("two values agree only when they are equal".into()),
    }
    notes.push("the SQL is never executed by KumoSQL".into());
    let gap = sqlgen::gap(
        &l,
        &r,
        left.keys.len(),
        options.gap.tolerance.as_ref(),
        options.gap.top,
        notes,
    );
    for sql in [&gap.summary, &gap.top_keys] {
        sqlgen::check_read_only(sql).map_err(|e| {
            unavailable(format!(
                "the generated SQL is not accepted as one read-only query: {e}"
            ))
        })?;
    }
    Ok(gap)
}

/// The definition of a column, for callers that print it next to the proof.
pub fn definition_of(
    pipeline: &Pipeline,
    column: &ColumnRef,
    options: &MetricProofOptions,
) -> MetricDefinition {
    let (key, written) = resolve(pipeline, column);
    metric_definition(pipeline, &key, &written, &options.definition)
}
