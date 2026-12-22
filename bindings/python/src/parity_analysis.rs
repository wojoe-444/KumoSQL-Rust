//! PyO3 bindings for the 17 offline `kumosql-analysis` and `kumosql-refactor` commands.

use std::collections::BTreeMap;
use std::path::PathBuf;

use kumosql_api::{CliError, FloatArg, Output, Request};
use pyo3::prelude::*;

use super::{load_config, run, run_with_config};

fn err_doc(err: CliError) -> (i32, String) {
    let out = Output::error(&err, false);
    (out.exit_code, out.stdout)
}

fn float_arg(value: f64) -> Result<FloatArg, (i32, String)> {
    FloatArg::from_f64(value).map_err(err_doc)
}

fn opt_float_arg(value: Option<f64>) -> Result<Option<FloatArg>, (i32, String)> {
    value.map(float_arg).transpose()
}

/// `admit` of the commands that edit or re-prove a project (see
/// [`kumosql_api::project_edit_admission`]).
fn edit_admission(admit: Option<&str>) -> Result<kumosql_api::CategorySet, (i32, String)> {
    kumosql_api::project_edit_admission(admit).map_err(err_doc)
}

/// What a refactor may rest its proofs on: by default, enabled assertions assumed to pass.
fn refactor_admission(
    assume_assertions: bool,
    admit: Option<String>,
    data: Option<String>,
    contracts: Option<PathBuf>,
) -> kumosql_api::RefactorAdmission {
    kumosql_api::RefactorAdmission {
        assume_assertions,
        admit,
        data,
        contracts,
    }
}

#[pyfunction]
#[pyo3(signature = (project_dir=None, sql=None, assume_grain=vec![], role_declared=vec![], schema=None, schema_text=None, compiled=None))]
#[allow(clippy::too_many_arguments)]
fn table_profile(
    py: Python<'_>,
    project_dir: Option<PathBuf>,
    sql: Option<String>,
    assume_grain: Vec<String>,
    role_declared: Vec<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::TableProfile {
            project_dir,
            compiled,
            sql,
            assume_grain,
            role_declared,
            sizes: None,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, min_nodes=12, threshold=0.7, schema=None, schema_text=None))]
fn duplicates(
    py: Python<'_>,
    project_dir: PathBuf,
    min_nodes: usize,
    threshold: f64,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    let threshold = match float_arg(threshold) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::Duplicates {
            project_dir,
            compiled: None,
            min_nodes,
            threshold,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, model=None, sql=None, assume_grain=vec![], min_coverage=None, schema=None, schema_text=None, compiled=None))]
#[allow(clippy::too_many_arguments)]
fn overlap(
    py: Python<'_>,
    project_dir: PathBuf,
    model: Option<String>,
    sql: Option<String>,
    assume_grain: Vec<String>,
    min_coverage: Option<f64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    let min_coverage = match opt_float_arg(min_coverage) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::Overlap {
            project_dir,
            compiled,
            model,
            sql,
            assume_grain,
            min_coverage,
            scope: Default::default(),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, model=None, sql=None, mappings=vec![], assume_grain=vec![], min_coverage=None, schema=None, schema_text=None, compiled=None))]
#[allow(clippy::too_many_arguments)]
fn rollups(
    py: Python<'_>,
    project_dir: PathBuf,
    model: Option<String>,
    sql: Option<String>,
    mappings: Vec<String>,
    assume_grain: Vec<String>,
    min_coverage: Option<f64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    let min_coverage = match opt_float_arg(min_coverage) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::Rollups {
            project_dir,
            compiled,
            model,
            sql,
            mappings,
            assume_grain,
            min_coverage,
            scope: Default::default(),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (query, model, model_name="mv0".to_string(), identity=false, unique_keys=BTreeMap::new(), not_null=BTreeMap::new(), schema=None, schema_text=None, admit=None, data=None, contracts=None, assume_assertions=true))]
#[allow(clippy::too_many_arguments)]
fn model_reuse(
    py: Python<'_>,
    query: String,
    model: String,
    model_name: String,
    identity: bool,
    unique_keys: BTreeMap<String, Vec<Vec<String>>>,
    not_null: BTreeMap<String, Vec<String>>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    admit: Option<String>,
    data: Option<String>,
    contracts: Option<PathBuf>,
    assume_assertions: bool,
) -> (i32, String) {
    run(
        py,
        Request::ModelReuse {
            query,
            model,
            model_name,
            identity,
            unique_keys,
            not_null,
            admission: refactor_admission(assume_assertions, admit, data, contracts),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir=None, workload=None, workload_json=None, min_support=2, max_tables=4, budget=None, schema=None, schema_text=None, compiled=None))]
#[allow(clippy::too_many_arguments)]
fn view_candidates(
    py: Python<'_>,
    project_dir: Option<PathBuf>,
    workload: Option<PathBuf>,
    workload_json: Option<String>,
    min_support: usize,
    max_tables: usize,
    budget: Option<usize>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::ViewCandidates {
            project_dir,
            compiled,
            workload,
            workload_json,
            min_support,
            max_tables,
            budget,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (left, right, keys, ignore=vec![], include_samples=false, sample_limit=5, standalone=false, float_tolerance=1e-12, float_relative=1e-9, tolerance=None, schema=None, schema_text=None, as_of=None, known_differences=None, old_model=None, new_model=None))]
#[allow(clippy::too_many_arguments)]
fn reconcile_sql(
    py: Python<'_>,
    left: String,
    right: String,
    keys: Vec<String>,
    ignore: Vec<String>,
    include_samples: bool,
    sample_limit: usize,
    standalone: bool,
    float_tolerance: f64,
    float_relative: f64,
    tolerance: Option<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    as_of: Option<String>,
    known_differences: Option<PathBuf>,
    old_model: Option<String>,
    new_model: Option<String>,
) -> (i32, String) {
    let float_tolerance = match float_arg(float_tolerance) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let float_relative = match float_arg(float_relative) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::ReconcileSql {
            left,
            right,
            keys,
            ignore,
            include_samples,
            sample_limit,
            standalone,
            float_tolerance,
            float_relative,
            tolerance,
            mapping: Default::default(),
            schema,
            as_of,
            known_differences,
            old_model,
            new_model,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir=None, before=None, after=None, before_dataset=None, after_dataset=None, columns=vec![], label=None, where_clause=None, normalize=BTreeMap::new(), keys=vec![], limit=None, schema=None, schema_text=None))]
#[allow(clippy::too_many_arguments)]
fn fingerprint_sql(
    py: Python<'_>,
    project_dir: Option<PathBuf>,
    before: Option<String>,
    after: Option<String>,
    before_dataset: Option<String>,
    after_dataset: Option<String>,
    columns: Vec<String>,
    label: Option<String>,
    where_clause: Option<String>,
    normalize: BTreeMap<String, String>,
    keys: Vec<String>,
    limit: Option<usize>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::FingerprintSql {
            project_dir,
            compiled: None,
            before,
            after,
            before_dataset,
            after_dataset,
            columns,
            label,
            where_clause,
            normalize,
            keys,
            limit,
            scope: Default::default(),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (table, keys, join=None, on=vec![], split=None, include_samples=false, top=5, schema=None, schema_text=None))]
#[allow(clippy::too_many_arguments)]
fn key_check_sql(
    py: Python<'_>,
    table: String,
    keys: Vec<String>,
    join: Option<String>,
    on: Vec<String>,
    split: Option<String>,
    include_samples: bool,
    top: usize,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::KeyCheckSql {
            table,
            keys,
            join,
            on,
            split,
            include_samples,
            top,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (sql, stats=None, stats_json=None, model="cout".to_string(), greedy=false))]
fn join_order(
    py: Python<'_>,
    sql: String,
    stats: Option<PathBuf>,
    stats_json: Option<String>,
    model: String,
    greedy: bool,
) -> (i32, String) {
    run(
        py,
        Request::JoinOrder {
            sql,
            stats,
            stats_json,
            model,
            greedy,
            data: Default::default(),
        },
        None,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir=None, sqlx=None, seeds=20, batches=4, seed=0, change_kinds=vec![], schema=None, schema_text=None, compiled=None))]
#[allow(clippy::too_many_arguments)]
fn incremental(
    py: Python<'_>,
    project_dir: Option<PathBuf>,
    sqlx: Option<String>,
    seeds: u64,
    batches: usize,
    seed: u64,
    change_kinds: Vec<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::Incremental {
            changing_tables: Vec::new(),
            timeout_seconds: None,
            facts: Default::default(),
            project_dir,
            compiled,
            sqlx,
            seeds,
            batches,
            seed,
            change_kinds,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (base, head, fail_on_unproven=false, schema=None, schema_text=None))]
fn ci_check(
    py: Python<'_>,
    base: PathBuf,
    head: PathBuf,
    fail_on_unproven: bool,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::CiCheck {
            base,
            head,
            base_compiled: None,
            head_compiled: None,
            repo: None,
            fail_on_unproven,
            details: Default::default(),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, tables, target, stable_selection=false, timeout_seconds=None, schema=None, schema_text=None, include_generated=false, compiled=None, admit=None, data=None, contracts=None, assume_assertions=true, migrate_assertions=false, usage=vec![], allow_delete=vec![]))]
#[allow(clippy::too_many_arguments)]
fn consolidate(
    py: Python<'_>,
    project_dir: PathBuf,
    tables: Vec<String>,
    target: String,
    stable_selection: bool,
    timeout_seconds: Option<f64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    include_generated: bool,
    compiled: Option<PathBuf>,
    admit: Option<String>,
    data: Option<String>,
    contracts: Option<PathBuf>,
    assume_assertions: bool,
    migrate_assertions: bool,
    usage: Vec<PathBuf>,
    allow_delete: Vec<String>,
) -> (i32, String) {
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::Consolidate {
            same_tie_breaking: false,
            project_dir,
            compiled,
            tables,
            target,
            stable_selection,
            include_generated,
            timeout_seconds,
            admission: refactor_admission(assume_assertions, admit, data, contracts),
            migrate_assertions,
            usage,
            allow_delete,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, group_id=None, name=None, kind=None, min_nodes=12, conventions=None, schema=None, schema_text=None, compiled=None, tiers=false, near_duplicates=false))]
#[allow(clippy::too_many_arguments)]
fn shared_models(
    py: Python<'_>,
    project_dir: PathBuf,
    group_id: Option<String>,
    name: Option<String>,
    kind: Option<String>,
    min_nodes: usize,
    conventions: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
    tiers: bool,
    near_duplicates: bool,
) -> (i32, String) {
    run(
        py,
        Request::SharedModels {
            project_dir,
            compiled,
            group_id,
            name,
            kind,
            min_nodes,
            conventions,
            tiers,
            near_duplicates,
            proofs: Default::default(),
            schedules: None,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (protect, tables=None, tables_json=None, factor=false, lower_score_only=false, max_seconds=None, max_steps=None, timeout_seconds=None, schema=None, schema_text=None, work_budget=None, proof_cache=None, max_sql_bytes=None, compiled=None, admit=None))]
#[allow(clippy::too_many_arguments)]
fn minimize(
    py: Python<'_>,
    protect: Vec<String>,
    tables: Option<PathBuf>,
    tables_json: Option<String>,
    factor: bool,
    lower_score_only: bool,
    max_seconds: Option<f64>,
    max_steps: Option<usize>,
    timeout_seconds: Option<f64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    work_budget: Option<u64>,
    proof_cache: Option<PathBuf>,
    max_sql_bytes: Option<usize>,
    compiled: Option<PathBuf>,
    admit: Option<String>,
) -> (i32, String) {
    let admit = match edit_admission(admit.as_deref()) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let max_seconds = match opt_float_arg(max_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::Minimize {
            tables,
            tables_json,
            compiled,
            protect,
            factor,
            lower_score_only,
            max_seconds,
            max_steps,
            timeout_seconds,
            work_budget,
            resume: None,
            proof_cache,
            max_sql_bytes,
            admit,
            same_tie_breaking: false,
            congruence: Default::default(),
            rules: Default::default(),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, keep=None, keep_assertions=false, strict=false, no_rewrite=false, no_factor=false, new_table_type="view".to_string(), max_seconds=None, timeout_seconds=None, schema=None, schema_text=None, compiled=None, include_generated=false, keep_file=None, usage=None, allow_delete=None, protect_schemas=None, protect_names=None, preview=false, strict_assertions=false, exclude_moves=None, pin=None, work_budget=None, max_attempts=None, resume=None, proof_cache=None, max_sql_bytes=None, admit=None, migrate_assertions=false, data=None, contracts=None, assume_assertions=true, stand_ins=None))]
#[allow(clippy::too_many_arguments)]
fn reduce(
    py: Python<'_>,
    project_dir: PathBuf,
    keep: Option<Vec<String>>,
    keep_assertions: bool,
    strict: bool,
    no_rewrite: bool,
    no_factor: bool,
    new_table_type: String,
    max_seconds: Option<f64>,
    timeout_seconds: Option<f64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
    include_generated: bool,
    keep_file: Option<PathBuf>,
    usage: Option<Vec<PathBuf>>,
    allow_delete: Option<Vec<String>>,
    protect_schemas: Option<Vec<String>>,
    protect_names: Option<Vec<String>>,
    preview: bool,
    strict_assertions: bool,
    exclude_moves: Option<Vec<String>>,
    pin: Option<Vec<String>>,
    work_budget: Option<u64>,
    max_attempts: Option<u64>,
    resume: Option<PathBuf>,
    proof_cache: Option<PathBuf>,
    max_sql_bytes: Option<usize>,
    admit: Option<String>,
    migrate_assertions: bool,
    data: Option<String>,
    contracts: Option<PathBuf>,
    assume_assertions: bool,
    stand_ins: Option<Vec<PathBuf>>,
) -> (i32, String) {
    let admit = match edit_admission(admit.as_deref()) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let max_seconds = match opt_float_arg(max_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::Reduce {
            project_dir,
            compiled,
            keep: keep.unwrap_or_default(),
            keep_assertions,
            strict,
            no_rewrite,
            no_factor,
            new_table_type,
            max_seconds,
            timeout_seconds,
            work_budget,
            max_attempts,
            max_sql_bytes,
            resume,
            proof_cache,
            include_generated,
            keep_args: kumosql_api::ReduceKeepArgs {
                usage: usage.unwrap_or_default(),
                keep_file,
                allow_delete: allow_delete.unwrap_or_default(),
                protect_schemas: protect_schemas.unwrap_or_default(),
                protect_names: protect_names.unwrap_or_default(),
                preview,
                strict_assertions,
                migrate_assertions,
                exclude_moves: exclude_moves.unwrap_or_default(),
                pin: pin.unwrap_or_default(),
                admit,
                stand_ins: stand_ins.unwrap_or_default(),
                ..Default::default()
            },
            admission: refactor_admission(assume_assertions, None, data, contracts),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, jobs=None, sizes=None, refresh_per_day=None, days=None, budget_bytes=None, limit=None, schema=None, schema_text=None, compiled=None))]
#[allow(clippy::too_many_arguments)]
fn advisor(
    py: Python<'_>,
    project_dir: PathBuf,
    jobs: Option<PathBuf>,
    sizes: Option<PathBuf>,
    refresh_per_day: Option<f64>,
    days: Option<f64>,
    budget_bytes: Option<f64>,
    limit: Option<usize>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    let refresh_per_day = match opt_float_arg(refresh_per_day) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let days = match opt_float_arg(days) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let budget_bytes = match opt_float_arg(budget_bytes) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::Advisor {
            project_dir,
            compiled,
            jobs: jobs.map(Into::into),
            sizes,
            refresh_per_day,
            days,
            budget_bytes,
            limit,
            static_limits: Default::default(),
            inputs: Default::default(),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, model=None, column=None, assume_grain=Vec::new(), schema=None, schema_text=None))]
fn metric_definition(
    py: Python<'_>,
    project_dir: PathBuf,
    model: Option<String>,
    column: Option<String>,
    assume_grain: Vec<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::MetricDefinition {
            project_dir,
            compiled: None,
            model,
            column,
            branches: false,
            assume_grain,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, left, right, assume_grain=Vec::new(), schema=None, schema_text=None, compiled=None))]
#[allow(clippy::too_many_arguments)]
fn metric_diff(
    py: Python<'_>,
    project_dir: PathBuf,
    left: String,
    right: String,
    assume_grain: Vec<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::MetricDiff {
            project_dir,
            compiled,
            left,
            right,
            assume_grain,
            markdown: false,
            facts: Default::default(),
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, select=Vec::new(), tags=Vec::new(), folders=Vec::new(), candidate_threshold=None, split_threshold=None, abbreviations=Vec::new(), compare_within_model=false, assume_grain=Vec::new(), assets=Vec::new(), schema=None, schema_text=None, compiled=None))]
#[allow(clippy::too_many_arguments)]
fn metric_candidates(
    py: Python<'_>,
    project_dir: PathBuf,
    select: Vec<String>,
    tags: Vec<String>,
    folders: Vec<String>,
    candidate_threshold: Option<f64>,
    split_threshold: Option<f64>,
    abbreviations: Vec<String>,
    compare_within_model: bool,
    assume_grain: Vec<String>,
    assets: Vec<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    let candidate_threshold = match opt_float_arg(candidate_threshold) {
        Ok(v) => v,
        Err(e) => return e,
    };
    let split_threshold = match opt_float_arg(split_threshold) {
        Ok(v) => v,
        Err(e) => return e,
    };
    run(
        py,
        Request::MetricCandidates {
            project_dir,
            compiled,
            select,
            tags,
            folders,
            candidate_threshold,
            split_threshold,
            abbreviations,
            compare_within_model,
            assume_grain,
            assets,
            malloy: Vec::new(),
            usage: Vec::new(),
            config: None,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, left, right, assume_grain=Vec::new(), top=None, tolerance=None, snapshot=None, schema=None, schema_text=None))]
#[allow(clippy::too_many_arguments)]
fn metric_proof(
    py: Python<'_>,
    project_dir: PathBuf,
    left: String,
    right: String,
    assume_grain: Vec<String>,
    top: Option<usize>,
    tolerance: Option<String>,
    snapshot: Option<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::MetricProof {
            project_dir,
            compiled: None,
            left,
            right,
            assume_grain,
            top,
            tolerance,
            snapshot,
            timeout_seconds: None,
            schema,
            search: Default::default(),
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, select=Vec::new(), tags=Vec::new(), folders=Vec::new(), candidate_threshold=None, split_threshold=None, abbreviations=Vec::new(), compare_within_model=false, assume_grain=Vec::new(), assets=Vec::new(), top=None, min_score=None, prove=false, max_proofs=None, max_age_days=None, as_of=None, baseline=None, fail_on=Vec::new(), data_dir=None, schema=None, schema_text=None))]
#[allow(clippy::too_many_arguments)]
fn metric_consistency(
    py: Python<'_>,
    project_dir: PathBuf,
    select: Vec<String>,
    tags: Vec<String>,
    folders: Vec<String>,
    candidate_threshold: Option<f64>,
    split_threshold: Option<f64>,
    abbreviations: Vec<String>,
    compare_within_model: bool,
    assume_grain: Vec<String>,
    assets: Vec<PathBuf>,
    top: Option<usize>,
    min_score: Option<f64>,
    prove: bool,
    max_proofs: Option<usize>,
    max_age_days: Option<u32>,
    as_of: Option<String>,
    baseline: Option<PathBuf>,
    fail_on: Vec<String>,
    data_dir: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    for value in [candidate_threshold, split_threshold, min_score]
        .into_iter()
        .flatten()
    {
        if let Err(e) = float_arg(value) {
            return e;
        }
    }
    run(
        py,
        Request::MetricConsistency {
            project_dir,
            compiled: None,
            params: kumosql_api::MetricConsistencyParams {
                candidates: kumosql_api::MetricCandidateParams {
                    select,
                    tags,
                    folders,
                    candidate_threshold,
                    split_threshold,
                    abbreviations,
                    compare_within_model,
                    assume_grain,
                    config: None,
                    assets,
                    malloy: Vec::new(),
                    usage: Vec::new(),
                },
                top,
                min_score,
                prove,
                max_proofs,
                search: kumosql_api::SearchBounds::default(),
                max_age_days,
                as_of,
                baseline,
                fail_on,
                data_dir,
            },
            format: kumosql_api::ConsistencyFormat::Json,
            json_link: None,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, left, right, explanation, evidence=None, renew=false, as_of=None, data_dir=None, schema=None, schema_text=None))]
#[allow(clippy::too_many_arguments)]
fn metric_acknowledge(
    py: Python<'_>,
    project_dir: PathBuf,
    left: String,
    right: String,
    explanation: String,
    evidence: Option<String>,
    renew: bool,
    as_of: Option<String>,
    data_dir: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::MetricAcknowledge {
            project_dir,
            compiled: None,
            params: kumosql_api::MetricAcknowledgeParams {
                left,
                right,
                explanation,
                evidence,
                renew,
                as_of,
                data_dir,
            },
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, timeout_seconds=None, schema=None, schema_text=None, compiled=None))]
fn duplicate_drift(
    py: Python<'_>,
    project_dir: PathBuf,
    timeout_seconds: Option<f64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::DuplicateDrift {
            project_dir,
            compiled,
            timeout_seconds,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (base, head, keep=None, keep_file=None, usage=None, strict_assertions=false, repo=None, compiled=None, timeout_seconds=None, schema=None, schema_text=None, admit=None, data=None, contracts=None, assume_assertions=true, stand_ins=None, logical_tables=None, protect_schemas=None, protect_names=None, head_compiled=None))]
#[allow(clippy::too_many_arguments)]
fn verify(
    py: Python<'_>,
    base: PathBuf,
    head: PathBuf,
    keep: Option<Vec<String>>,
    keep_file: Option<PathBuf>,
    usage: Option<Vec<PathBuf>>,
    strict_assertions: bool,
    repo: Option<PathBuf>,
    compiled: Option<PathBuf>,
    timeout_seconds: Option<f64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    admit: Option<String>,
    data: Option<String>,
    contracts: Option<PathBuf>,
    assume_assertions: bool,
    stand_ins: Option<Vec<PathBuf>>,
    logical_tables: Option<Vec<PathBuf>>,
    protect_schemas: Option<Vec<String>>,
    protect_names: Option<Vec<String>>,
    head_compiled: Option<PathBuf>,
) -> (i32, String) {
    let admit = match edit_admission(admit.as_deref()) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::Verify {
            base,
            head,
            args: kumosql_api::StackArgs {
                keep: keep.unwrap_or_default(),
                repo,
                compiled,
                head_compiled,
                keep_args: kumosql_api::ReduceKeepArgs {
                    usage: usage.unwrap_or_default(),
                    keep_file,
                    protect_schemas: protect_schemas.unwrap_or_default(),
                    protect_names: protect_names.unwrap_or_default(),
                    strict_assertions,
                    admit,
                    ..Default::default()
                },
                admission: refactor_admission(assume_assertions, None, data, contracts),
                timeout_seconds,
                stand_ins: stand_ins.unwrap_or_default(),
                logical_tables: logical_tables.unwrap_or_default(),
                limits: Default::default(),
            },
            max_seconds: None,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project, plan, keep=None, keep_file=None, usage=None, strict_assertions=false, repo=None, compiled=None, timeout_seconds=None, max_seconds=None, write=false, schema=None, schema_text=None, admit=None, stand_ins=None, data=None, contracts=None, assume_assertions=true, logical_tables=None, protect_schemas=None, protect_names=None))]
#[allow(clippy::too_many_arguments)]
fn apply_plan(
    py: Python<'_>,
    project: PathBuf,
    plan: String,
    keep: Option<Vec<String>>,
    keep_file: Option<PathBuf>,
    usage: Option<Vec<PathBuf>>,
    strict_assertions: bool,
    repo: Option<PathBuf>,
    compiled: Option<PathBuf>,
    timeout_seconds: Option<f64>,
    max_seconds: Option<f64>,
    write: bool,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    admit: Option<String>,
    stand_ins: Option<Vec<PathBuf>>,
    data: Option<String>,
    contracts: Option<PathBuf>,
    assume_assertions: bool,
    logical_tables: Option<Vec<PathBuf>>,
    protect_schemas: Option<Vec<String>>,
    protect_names: Option<Vec<String>>,
) -> (i32, String) {
    let admit = match edit_admission(admit.as_deref()) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let max_seconds = match opt_float_arg(max_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::ApplyPlan {
            project,
            plan: kumosql_api::PlanInput::Text(plan),
            args: kumosql_api::StackArgs {
                keep: keep.unwrap_or_default(),
                repo,
                compiled,
                head_compiled: None,
                keep_args: kumosql_api::ReduceKeepArgs {
                    usage: usage.unwrap_or_default(),
                    keep_file,
                    protect_schemas: protect_schemas.unwrap_or_default(),
                    protect_names: protect_names.unwrap_or_default(),
                    strict_assertions,
                    admit,
                    ..Default::default()
                },
                admission: refactor_admission(assume_assertions, None, data, contracts),
                timeout_seconds,
                stand_ins: stand_ins.unwrap_or_default(),
                logical_tables: logical_tables.unwrap_or_default(),
                limits: Default::default(),
            },
            max_seconds,
            write,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project, keep=None, keep_file=None, usage=None, strict_assertions=false, repo=None, compiled=None, timeout_seconds=None, max_seconds=None, schema=None, schema_text=None, admit=None, stand_ins=None, cube_request=None, existing_schemas=None, existing_names=None, existing_tags=None, conventions=None, schedules=None, logical_tables=None, suggest_tests=false, suggest_tests_top=None, protect_schemas=None, protect_names=None))]
#[allow(clippy::too_many_arguments)]
fn plan_refactor(
    py: Python<'_>,
    project: PathBuf,
    keep: Option<Vec<String>>,
    keep_file: Option<PathBuf>,
    usage: Option<Vec<PathBuf>>,
    strict_assertions: bool,
    repo: Option<PathBuf>,
    compiled: Option<PathBuf>,
    timeout_seconds: Option<f64>,
    max_seconds: Option<f64>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    admit: Option<String>,
    stand_ins: Option<Vec<PathBuf>>,
    cube_request: Option<PathBuf>,
    existing_schemas: Option<Vec<String>>,
    existing_names: Option<Vec<String>>,
    existing_tags: Option<Vec<String>>,
    conventions: Option<PathBuf>,
    schedules: Option<std::collections::BTreeMap<String, String>>,
    logical_tables: Option<Vec<PathBuf>>,
    suggest_tests: bool,
    suggest_tests_top: Option<usize>,
    protect_schemas: Option<Vec<String>>,
    protect_names: Option<Vec<String>>,
) -> (i32, String) {
    let admit = match edit_admission(admit.as_deref()) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let max_seconds = match opt_float_arg(max_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::PlanRefactor {
            project,
            args: kumosql_api::PlanRefactorArgs {
                stack: kumosql_api::StackArgs {
                    keep: keep.unwrap_or_default(),
                    repo,
                    compiled,
                    head_compiled: None,
                    keep_args: kumosql_api::ReduceKeepArgs {
                        usage: usage.unwrap_or_default(),
                        keep_file,
                        protect_schemas: protect_schemas.unwrap_or_default(),
                        protect_names: protect_names.unwrap_or_default(),
                        strict_assertions,
                        admit,
                        ..Default::default()
                    },
                    timeout_seconds,
                    stand_ins: stand_ins.unwrap_or_default(),
                    logical_tables: logical_tables.unwrap_or_default(),
                    // plan-refactor keeps only stages proved without assumed assertions
                    admission: kumosql_api::RefactorAdmission::without_assumed_assertions(
                        admit.data,
                    ),
                    limits: Default::default(),
                },
                cube_request,
                existing_schemas: existing_schemas.unwrap_or_default(),
                existing_names: existing_names.unwrap_or_default(),
                existing_tags: existing_tags.unwrap_or_default(),
                conventions,
                schedules: schedules.unwrap_or_default(),
                max_seconds,
                suggest_tests: suggest_tests.then(|| kumosql_api::SuggestTestsArgs {
                    top: Some(suggest_tests_top.unwrap_or(10)),
                    ..Default::default()
                }),
            },
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project, schema=None, schema_text=None, repo=None, compiled=None, usage=None, stats=None, dry_run_bytes=None, slot_ms_per_gb=None, usd_per_tb=None, usd_per_slot_hour=None, stand_ins=None, request=None, top=None, kinds=None, min_confidence=None, discover_stand_ins=None, max_seconds=None, timeout_seconds=None, min_nodes=None, collectors=None))]
#[allow(clippy::too_many_arguments)]
fn suggest_tests(
    py: Python<'_>,
    project: PathBuf,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    repo: Option<PathBuf>,
    compiled: Option<PathBuf>,
    usage: Option<Vec<PathBuf>>,
    stats: Option<Vec<PathBuf>>,
    dry_run_bytes: Option<PathBuf>,
    slot_ms_per_gb: Option<f64>,
    usd_per_tb: Option<f64>,
    usd_per_slot_hour: Option<f64>,
    stand_ins: Option<Vec<PathBuf>>,
    request: Option<PathBuf>,
    top: Option<usize>,
    kinds: Option<Vec<String>>,
    min_confidence: Option<f64>,
    discover_stand_ins: Option<bool>,
    max_seconds: Option<f64>,
    timeout_seconds: Option<f64>,
    min_nodes: Option<usize>,
    collectors: Option<Vec<String>>,
) -> (i32, String) {
    let slot_ms_per_gb = match opt_float_arg(slot_ms_per_gb) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let usd_per_tb = match opt_float_arg(usd_per_tb) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let usd_per_slot_hour = match opt_float_arg(usd_per_slot_hour) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let min_confidence = match opt_float_arg(min_confidence) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let max_seconds = match opt_float_arg(max_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::SuggestTests {
            project,
            args: kumosql_api::SuggestTestsArgs {
                repo,
                compiled,
                usage: usage.unwrap_or_default(),
                cost: kumosql_api::CostOptions {
                    stats: stats.unwrap_or_default(),
                    dry_run_bytes,
                    slot_ms_per_gb,
                    usd_per_tb,
                    usd_per_slot_hour,
                },
                stand_ins: stand_ins.unwrap_or_default(),
                request,
                top,
                kinds: kinds.unwrap_or_default(),
                min_confidence,
                discover_stand_ins,
                max_seconds,
                timeout_seconds,
                min_nodes,
                collectors: collectors.unwrap_or_default(),
            },
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project, report, models=None, schema=None, schema_text=None, compiled=None, top=None, config=None))]
#[allow(clippy::too_many_arguments)]
fn report_map(
    py: Python<'_>,
    project: PathBuf,
    report: String,
    models: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
    top: Option<usize>,
    config: Option<PathBuf>,
) -> (i32, String) {
    let config = match load_config(config) {
        Ok(config) => config,
        Err(doc) => return doc,
    };
    // As the binary: the run reads `semantic.models` of the named kumosql.yaml when `models`
    // is not given.
    run_with_config(
        py,
        Request::ProjectReport(kumosql_api::ProjectReportRequest {
            project_dir: project,
            compiled,
            schema,
            report: kumosql_api::ProjectReport::ReportMap {
                report,
                models,
                top: top.unwrap_or(3),
            },
        }),
        schema_text,
        config.as_ref(),
    )
}

#[pyfunction]
#[pyo3(signature = (project, schema=None, schema_text=None, repo=None, compiled=None, stand_ins=None, top=None, min_models=None, discover_stand_ins=None, max_seconds=None, timeout_seconds=None))]
#[allow(clippy::too_many_arguments)]
fn shared_core(
    py: Python<'_>,
    project: PathBuf,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    repo: Option<PathBuf>,
    compiled: Option<PathBuf>,
    stand_ins: Option<Vec<PathBuf>>,
    top: Option<usize>,
    min_models: Option<usize>,
    discover_stand_ins: Option<bool>,
    max_seconds: Option<f64>,
    timeout_seconds: Option<f64>,
) -> (i32, String) {
    let max_seconds = match opt_float_arg(max_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    let timeout_seconds = match opt_float_arg(timeout_seconds) {
        Ok(v) => v,
        Err(doc) => return doc,
    };
    run(
        py,
        Request::SharedCore {
            project,
            args: kumosql_api::SharedCoreArgs {
                repo,
                compiled,
                stand_ins: stand_ins.unwrap_or_default(),
                top,
                min_models,
                discover_stand_ins,
                max_seconds,
                timeout_seconds,
            },
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, job_lineage, mapping=Vec::new(), window_start=None, window_end=None, examples=None, schema=None, schema_text=None))]
#[allow(clippy::too_many_arguments)]
fn job_lineage_compare(
    py: Python<'_>,
    project_dir: PathBuf,
    job_lineage: Vec<PathBuf>,
    mapping: Vec<String>,
    window_start: Option<String>,
    window_end: Option<String>,
    examples: Option<usize>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::JobLineageCompare {
            project_dir,
            compiled: None,
            job_lineage,
            mapping,
            window_start,
            window_end,
            examples,
            schema,
        },
        schema_text,
    )
}

pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add(
        "MAX_PARITY_INPUT_BYTES",
        kumosql_api::MAX_PARITY_INPUT_BYTES,
    )?;
    m.add_function(wrap_pyfunction!(table_profile, m)?)?;
    m.add_function(wrap_pyfunction!(duplicates, m)?)?;
    m.add_function(wrap_pyfunction!(overlap, m)?)?;
    m.add_function(wrap_pyfunction!(rollups, m)?)?;
    m.add_function(wrap_pyfunction!(model_reuse, m)?)?;
    m.add_function(wrap_pyfunction!(view_candidates, m)?)?;
    m.add_function(wrap_pyfunction!(reconcile_sql, m)?)?;
    m.add_function(wrap_pyfunction!(fingerprint_sql, m)?)?;
    m.add_function(wrap_pyfunction!(key_check_sql, m)?)?;
    m.add_function(wrap_pyfunction!(join_order, m)?)?;
    m.add_function(wrap_pyfunction!(incremental, m)?)?;
    m.add_function(wrap_pyfunction!(ci_check, m)?)?;
    m.add_function(wrap_pyfunction!(consolidate, m)?)?;
    m.add_function(wrap_pyfunction!(shared_models, m)?)?;
    m.add_function(wrap_pyfunction!(minimize, m)?)?;
    m.add_function(wrap_pyfunction!(reduce, m)?)?;
    m.add_function(wrap_pyfunction!(advisor, m)?)?;
    m.add_function(wrap_pyfunction!(metric_definition, m)?)?;
    m.add_function(wrap_pyfunction!(metric_diff, m)?)?;
    m.add_function(wrap_pyfunction!(metric_candidates, m)?)?;
    m.add_function(wrap_pyfunction!(metric_proof, m)?)?;
    m.add_function(wrap_pyfunction!(metric_consistency, m)?)?;
    m.add_function(wrap_pyfunction!(metric_acknowledge, m)?)?;
    m.add_function(wrap_pyfunction!(duplicate_drift, m)?)?;
    m.add_function(wrap_pyfunction!(job_lineage_compare, m)?)?;
    m.add_function(wrap_pyfunction!(verify, m)?)?;
    m.add_function(wrap_pyfunction!(apply_plan, m)?)?;
    m.add_function(wrap_pyfunction!(plan_refactor, m)?)?;
    m.add_function(wrap_pyfunction!(suggest_tests, m)?)?;
    m.add_function(wrap_pyfunction!(shared_core, m)?)?;
    m.add_function(wrap_pyfunction!(report_map, m)?)?;
    Ok(())
}
