//! `kumosql._native`: the Python extension module behind the `kumosql` package.
//!
//! Every function builds a [`kumosql_api::Request`] and calls [`kumosql_api::run_with_schema_text`], the
//! function the `kumosql` binary calls. It returns the exit status and the exact stdout bytes the
//! binary would print (one compact JSON document); the Python package parses that text with
//! `json.loads`, so each dict has the same keys, in the same order, with the same values as the
//! binary's document. Error documents (`kumosql/error/v1`) become `kumosql.KumoSQLError` there.
//!
//! The analysis runs without the GIL. Nothing here opens a network connection or writes a file.

mod malloy_text;

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;

use std::collections::BTreeMap;

use kumosql_api::{
    CliError, Command, ErrorKind, GroupBy, Output, Request, SqlInput, UntangleOptions,
};
use pyo3::prelude::*;

mod discovery;
mod local;
mod parity_analysis;
mod parity_core;

/// Run `request` exactly as the binary does (compact output) and return `(exit_status, stdout)`.
///
/// [`kumosql_api::run`] already turns a panic inside an analysis into an `internal` error
/// document; the extra guard covers anything else, so no panic reaches Python.
fn run(py: Python<'_>, request: Request, schema_text: Option<String>) -> (i32, String) {
    let output = py.detach(move || {
        catch_unwind(AssertUnwindSafe(|| {
            kumosql_api::run_with_schema_text(&request, false, schema_text.as_deref())
        }))
        .unwrap_or_else(|_| {
            Output::error(
                &CliError::internal("the analysis stopped unexpectedly (a bug in kumosql)"),
                false,
            )
        })
    });
    (output.exit_code, output.stdout)
}

/// [`run`] with the settings of the `kumosql.yaml` file `config` (its Malloy ignore globs and
/// `semantic:` paths, [`kumosql_api::RunOptions::from_config`]). No file is discovered: only the
/// one named is read.
pub(crate) fn run_with_config(
    py: Python<'_>,
    request: Request,
    schema_text: Option<String>,
    config: Option<&kumosql_api::LoadedConfig>,
) -> (i32, String) {
    let Some(config) = config else {
        return run(py, request, schema_text);
    };
    let options = kumosql_api::RunOptions::from_config(config);
    let output = py.detach(move || {
        catch_unwind(AssertUnwindSafe(|| {
            kumosql_api::run_with_options(&request, false, schema_text.as_deref(), &options)
        }))
        .unwrap_or_else(|_| {
            Output::error(
                &CliError::internal("the analysis stopped unexpectedly (a bug in kumosql)"),
                false,
            )
        })
    });
    (output.exit_code, output.stdout)
}

/// The `kumosql.yaml` file `path`, read and checked; an error is the error document.
pub(crate) fn load_config(
    path: Option<PathBuf>,
) -> Result<Option<kumosql_api::LoadedConfig>, (i32, String)> {
    path.map(|p| kumosql_api::LoadedConfig::load_file(&p))
        .transpose()
        .map_err(|e| error_result(&e))
}

/// The error document for an invalid argument, as `(exit_status, stdout)`.
fn error_result(error: &CliError) -> (i32, String) {
    let output = Output::error(error, false);
    (output.exit_code, output.stdout)
}

/// `kumosql actions`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (project_dir, schema=None, schema_text=None, compiled=None))]
fn actions(
    py: Python<'_>,
    project_dir: PathBuf,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::Actions {
            project_dir,
            compiled,
            schema,
        },
        schema_text,
    )
}

/// `kumosql lineage`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (compiled_graph, jobs=None, schema=None, schema_text=None))]
fn compiled_lineage(
    py: Python<'_>,
    compiled_graph: PathBuf,
    jobs: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::CompiledLineage {
            compiled_graph,
            jobs: jobs.into_iter().collect(),
            schema,
            view: Default::default(),
        },
        schema_text,
    )
}

/// `kumosql malloy`: `(exit_status, json_text)`. Without `models_dir`, `semantic.models` of
/// the `config` file is read.
#[pyfunction]
#[pyo3(signature = (models_dir=None, schema=None, schema_text=None, config=None))]
fn malloy(
    py: Python<'_>,
    models_dir: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    config: Option<PathBuf>,
) -> (i32, String) {
    let config = match load_config(config) {
        Ok(config) => config,
        Err(result) => return result,
    };
    let semantic = kumosql_api::resolve_semantic(
        config.as_ref(),
        &kumosql_api::SemanticOverrides {
            models: models_dir,
            ..Default::default()
        },
    );
    let Some(models_dir) = semantic.models else {
        return error_result(&CliError::new(
            ErrorKind::BadArguments,
            "give models_dir (or a config whose semantic.models is set)",
        ));
    };
    run_with_config(
        py,
        Request::Malloy { models_dir, schema },
        schema_text,
        config.as_ref(),
    )
}

/// `kumosql malloy resolve`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (models_dir, source, paths, schema=None, schema_text=None))]
fn malloy_resolve(
    py: Python<'_>,
    models_dir: PathBuf,
    source: String,
    paths: Vec<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::MalloyResolve {
            models_dir,
            source,
            paths,
            schema,
        },
        schema_text,
    )
}

/// `kumosql transforms`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (project_dir, table=None, schema=None, schema_text=None, compiled=None))]
fn transforms(
    py: Python<'_>,
    project_dir: PathBuf,
    table: Option<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
) -> (i32, String) {
    run(
        py,
        Request::Transforms {
            project_dir,
            table,
            compiled,
            schema,
        },
        schema_text,
    )
}

/// The cost inputs of `change_report`, `untangle` and `cube_plan` (see `docs/cost-estimates.md`).
pub(crate) fn cost_options(
    stats: Option<Vec<PathBuf>>,
    dry_run_bytes: Option<PathBuf>,
    slot_ms_per_gb: Option<f64>,
    usd_per_tb: Option<f64>,
    usd_per_slot_hour: Option<f64>,
) -> Result<kumosql_api::CostOptions, Output> {
    let rate = |v: Option<f64>| {
        v.map(kumosql_api::FloatArg::from_f64)
            .transpose()
            .map_err(|e| Output::error(&e, false))
    };
    Ok(kumosql_api::CostOptions {
        stats: stats.unwrap_or_default(),
        dry_run_bytes,
        slot_ms_per_gb: rate(slot_ms_per_gb)?,
        usd_per_tb: rate(usd_per_tb)?,
        usd_per_slot_hour: rate(usd_per_slot_hour)?,
    })
}

/// `kumosql untangle`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (project_dir, compare=None, usage=None, generated_tags=None, generated_paths=None, schema=None, schema_text=None, compiled=None, compare_compiled=None, repo=None, group_by=None, top=None, min_nodes=None, kinds=None, suppressions=None, today=None, tag_groups=None, score_weights=None, stats=None, dry_run_bytes=None, slot_ms_per_gb=None, usd_per_tb=None, usd_per_slot_hour=None))]
#[allow(clippy::too_many_arguments)]
fn untangle(
    py: Python<'_>,
    project_dir: PathBuf,
    compare: Option<PathBuf>,
    usage: Option<PathBuf>,
    generated_tags: Option<Vec<String>>,
    generated_paths: Option<Vec<String>>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    compiled: Option<PathBuf>,
    compare_compiled: Option<PathBuf>,
    repo: Option<PathBuf>,
    group_by: Option<Vec<String>>,
    top: Option<usize>,
    min_nodes: Option<usize>,
    kinds: Option<Vec<String>>,
    suppressions: Option<PathBuf>,
    today: Option<String>,
    tag_groups: Option<BTreeMap<String, Vec<String>>>,
    score_weights: Option<BTreeMap<String, f64>>,
    stats: Option<Vec<PathBuf>>,
    dry_run_bytes: Option<PathBuf>,
    slot_ms_per_gb: Option<f64>,
    usd_per_tb: Option<f64>,
    usd_per_slot_hour: Option<f64>,
) -> (i32, String) {
    let cost = match cost_options(
        stats,
        dry_run_bytes,
        slot_ms_per_gb,
        usd_per_tb,
        usd_per_slot_hour,
    ) {
        Ok(cost) => cost,
        Err(output) => return (output.exit_code, output.stdout),
    };
    let mut groupings = Vec::new();
    for name in group_by.unwrap_or_default() {
        match name.parse::<GroupBy>() {
            Ok(by) => groupings.push(by),
            Err(message) => {
                let output = Output::error(&CliError::new(ErrorKind::BadArguments, message), false);
                return (output.exit_code, output.stdout);
            }
        }
    }
    let options = UntangleOptions {
        generated_models: Vec::new(),
        endpoint_models: Vec::new(),
        group_by: groupings,
        tag_groups: tag_groups.unwrap_or_default(),
        score_weights: score_weights.unwrap_or_default(),
        top,
        min_nodes,
        kinds: kinds.unwrap_or_default(),
        suppressions,
        today,
        cost,
        gates: Default::default(),
    };
    run(
        py,
        Request::Untangle {
            project_dir,
            compiled,
            compare_compiled,
            repo,
            compare_dir: compare,
            usage: usage.into_iter().collect(),
            generated_tags: generated_tags.unwrap_or_default(),
            generated_paths: generated_paths.unwrap_or_default(),
            options,
            schema,
        },
        schema_text,
    )
}

/// `kumosql serve`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (run_file, target, project=None, equivalence=false, synthetic=false, schema=None, schema_text=None, target_sql=None))]
#[allow(clippy::too_many_arguments)]
fn serve(
    py: Python<'_>,
    run_file: PathBuf,
    target: String,
    project: Option<PathBuf>,
    equivalence: bool,
    synthetic: bool,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    target_sql: Option<String>,
) -> (i32, String) {
    if let Some(target_sql) = target_sql {
        if project.is_some() {
            let error = CliError::new(ErrorKind::BadArguments, "give either project or target_sql");
            let output = Output::error(&error, false);
            return (output.exit_code, output.stdout);
        }
        return run(
            py,
            Request::ServeSql {
                limits: Default::default(),
                run_file,
                target,
                target_sql,
                target_grain: Vec::new(),
                equivalence,
                synthetic,
                schema,
                models_root: None,
            },
            schema_text,
        );
    }
    run(
        py,
        Request::Serve {
            limits: Default::default(),
            run_file,
            target,
            target_grain: Vec::new(),
            project,
            compiled: None,
            equivalence,
            synthetic,
            schema,
            models_root: None,
        },
        schema_text,
    )
}

/// `kumosql containment`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (profiles, a, b, schema=None, schema_text=None))]
fn containment(
    py: Python<'_>,
    profiles: PathBuf,
    a: String,
    b: String,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::Containment {
            profiles,
            a,
            b,
            schema,
        },
        schema_text,
    )
}

/// Profile JSON on stdin, as in `kumosql containment - A B`.
#[pyfunction]
#[pyo3(signature = (profiles, a, b, schema=None, schema_text=None))]
fn containment_json(
    py: Python<'_>,
    profiles: String,
    a: String,
    b: String,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::ContainmentJson {
            profiles,
            a,
            b,
            schema,
        },
        schema_text,
    )
}

/// Raw value arrays, as in `kumosql containment --values`.
#[pyfunction]
#[pyo3(signature = (json, schema=None, schema_text=None))]
fn containment_values(
    py: Python<'_>,
    json: String,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(py, Request::ContainmentValues { json, schema }, schema_text)
}

#[pyfunction]
fn request_json(py: Python<'_>, request: String) -> String {
    py.detach(move || kumosql_protocol::dispatch(request.as_bytes()).to_string())
}

#[pyfunction]
#[pyo3(signature = (sql, rules, unique_keys, schema=None, schema_text=None))]
fn fix_sql(
    py: Python<'_>,
    sql: String,
    rules: Vec<String>,
    unique_keys: std::collections::BTreeMap<String, Vec<Vec<String>>>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::Fix {
            sql,
            rules,
            schema,
            unique_keys,
        },
        schema_text,
    )
}

#[pyfunction]
fn format_sql(py: Python<'_>, sql: String) -> (i32, String) {
    let request = Request::Format {
        sql,
        sqlfluff: None,
        check: false,
    };
    run(py, request, None)
}

/// `kumosql rewrite`: `(exit_status, json_text)`.
#[pyfunction]
#[allow(clippy::too_many_arguments)]
#[pyo3(signature = (sql, rules, schema=None, schema_text=None, facts_path=None, facts_json=None, contracts=None))]
fn rewrite(
    py: Python<'_>,
    sql: String,
    rules: Vec<String>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    facts_path: Option<PathBuf>,
    facts_json: Option<String>,
    contracts: Option<PathBuf>,
) -> (i32, String) {
    let facts = match parity_core::json_input(facts_path, facts_json, "table facts JSON") {
        Ok(facts) => facts,
        Err(error) => return error_result(&error),
    };
    run(
        py,
        Request::Rewrite {
            sql,
            rules,
            schema,
            facts,
            contracts,
            admit: Default::default(),
            same_tie_breaking: false,
            congruence: false,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (project_dir, schema=None, schema_text=None))]
fn facts(
    py: Python<'_>,
    project_dir: PathBuf,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::Facts {
            project_dir,
            compiled: None,
            schema,
        },
        schema_text,
    )
}

/// `kumosql assertions <project>`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (project_dir, documented_keys=None, contracts=None, schema=None, schema_text=None))]
fn assertions(
    py: Python<'_>,
    project_dir: PathBuf,
    documented_keys: Option<Vec<PathBuf>>,
    contracts: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::Assertions {
            project_dir,
            compiled: None,
            documented_keys: documented_keys.unwrap_or_default(),
            contracts,
            schema,
        },
        schema_text,
    )
}

#[pyfunction]
#[pyo3(signature = (contracts, schema=None, schema_text=None))]
fn checks(
    py: Python<'_>,
    contracts: PathBuf,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    let naming = kumosql_api::CheckNaming::default();
    run(
        py,
        Request::Checks {
            contracts,
            naming,
            schema,
        },
        schema_text,
    )
}

/// `kumosql replay <record>`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (record, contracts=None, schema=None, schema_text=None))]
fn replay(
    py: Python<'_>,
    record: PathBuf,
    contracts: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
) -> (i32, String) {
    run(
        py,
        Request::Replay {
            record,
            contracts,
            schema,
        },
        schema_text,
    )
}

/// `kumosql business-checks <request>`: `(exit_status, json_text)`.
#[pyfunction]
fn business_checks(py: Python<'_>, request: PathBuf) -> (i32, String) {
    run(py, Request::BusinessChecks { request }, None)
}

fn parse_contract_policy(
    policy: Option<String>,
) -> Result<Option<kumosql_api::ContractPolicy>, Output> {
    match policy.as_deref() {
        None => Ok(None),
        Some(s) => s
            .parse::<kumosql_api::ContractPolicy>()
            .map(Some)
            .map_err(|()| {
                Output::error(
                &CliError::new(
                    ErrorKind::BadArguments,
                    "unknown policy; expected one of strict, analysis, contractual, exploratory",
                ),
                false,
            )
            }),
    }
}

/// `kumosql cube-plan <request>`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (request, contracts=None, policy=None, stats=None, dry_run_bytes=None, slot_ms_per_gb=None, usd_per_tb=None, usd_per_slot_hour=None))]
#[allow(clippy::too_many_arguments)]
fn cube_plan(
    py: Python<'_>,
    request: PathBuf,
    contracts: Option<PathBuf>,
    policy: Option<String>,
    stats: Option<Vec<PathBuf>>,
    dry_run_bytes: Option<PathBuf>,
    slot_ms_per_gb: Option<f64>,
    usd_per_tb: Option<f64>,
    usd_per_slot_hour: Option<f64>,
) -> (i32, String) {
    let policy = match parse_contract_policy(policy) {
        Ok(p) => p,
        Err(output) => return (output.exit_code, output.stdout),
    };
    let cost = match cost_options(
        stats,
        dry_run_bytes,
        slot_ms_per_gb,
        usd_per_tb,
        usd_per_slot_hour,
    ) {
        Ok(cost) => cost,
        Err(output) => return (output.exit_code, output.stdout),
    };
    run(
        py,
        Request::CubePlan {
            request,
            contracts,
            policy,
            cost,
            existing: Default::default(),
        },
        None,
    )
}

/// `kumosql cube-plan --outputs ...`: plan output specs (files or folders) over a Malloy
/// models folder, `(exit_status, json_text)`. `outputs` and `model` default to
/// `semantic.output_specs` and `semantic.models` of the `config` file.
#[pyfunction]
#[pyo3(signature = (outputs=None, model=None, request=None, contracts=None, policy=None, schema=None, config=None, stats=None, dry_run_bytes=None, slot_ms_per_gb=None, usd_per_tb=None, usd_per_slot_hour=None))]
#[allow(clippy::too_many_arguments)]
fn cube_plan_outputs(
    py: Python<'_>,
    outputs: Option<Vec<PathBuf>>,
    model: Option<PathBuf>,
    request: Option<PathBuf>,
    contracts: Option<PathBuf>,
    policy: Option<String>,
    schema: Option<PathBuf>,
    config: Option<PathBuf>,
    stats: Option<Vec<PathBuf>>,
    dry_run_bytes: Option<PathBuf>,
    slot_ms_per_gb: Option<f64>,
    usd_per_tb: Option<f64>,
    usd_per_slot_hour: Option<f64>,
) -> (i32, String) {
    let config = match load_config(config) {
        Ok(config) => config,
        Err(result) => return result,
    };
    let policy = match parse_contract_policy(policy) {
        Ok(p) => p,
        Err(output) => return (output.exit_code, output.stdout),
    };
    let cost = match cost_options(
        stats,
        dry_run_bytes,
        slot_ms_per_gb,
        usd_per_tb,
        usd_per_slot_hour,
    ) {
        Ok(cost) => cost,
        Err(output) => return (output.exit_code, output.stdout),
    };
    let semantic = kumosql_api::resolve_semantic(
        config.as_ref(),
        &kumosql_api::SemanticOverrides {
            models: model,
            output_specs: outputs.unwrap_or_default(),
            ..Default::default()
        },
    );
    let schema = schema.or_else(|| {
        config
            .as_ref()
            .and_then(|c| c.settings.schema.as_ref().map(|s| c.resolve_path(s)))
    });
    run_with_config(
        py,
        Request::CubePlanOutputSpecs {
            request,
            outputs: semantic.output_specs,
            model: semantic.models,
            contracts,
            policy,
            cost,
            existing: kumosql_api::ExistingCubeOptions {
                schema,
                ..Default::default()
            },
        },
        None,
        config.as_ref(),
    )
}

/// `kumosql cube-plan -` with the request as JSON text: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (json, contracts=None, policy=None, stats=None, dry_run_bytes=None, slot_ms_per_gb=None, usd_per_tb=None, usd_per_slot_hour=None))]
#[allow(clippy::too_many_arguments)]
fn cube_plan_json(
    py: Python<'_>,
    json: String,
    contracts: Option<PathBuf>,
    policy: Option<String>,
    stats: Option<Vec<PathBuf>>,
    dry_run_bytes: Option<PathBuf>,
    slot_ms_per_gb: Option<f64>,
    usd_per_tb: Option<f64>,
    usd_per_slot_hour: Option<f64>,
) -> (i32, String) {
    let policy = match parse_contract_policy(policy) {
        Ok(p) => p,
        Err(output) => return (output.exit_code, output.stdout),
    };
    let cost = match cost_options(
        stats,
        dry_run_bytes,
        slot_ms_per_gb,
        usd_per_tb,
        usd_per_slot_hour,
    ) {
        Ok(cost) => cost,
        Err(output) => return (output.exit_code, output.stdout),
    };
    run(
        py,
        Request::CubePlanJson {
            json,
            contracts,
            policy,
            cost,
            existing: Default::default(),
        },
        None,
    )
}

/// `kumosql business-checks -` with the request as JSON text: `(exit_status, json_text)`.
#[pyfunction]
fn business_checks_json(py: Python<'_>, json: String) -> (i32, String) {
    run(py, Request::BusinessChecksJson { json }, None)
}

#[pyfunction]
#[pyo3(signature = (left, right, same_tie_breaking, contracts=None, schema=None, schema_text=None, admit=None, data=None, as_of=None, record=None, assume_assertions=false))]
#[allow(clippy::too_many_arguments)]
fn prove(
    py: Python<'_>,
    left: String,
    right: String,
    same_tie_breaking: bool,
    contracts: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    admit: Option<String>,
    data: Option<String>,
    as_of: Option<String>,
    record: Option<PathBuf>,
    assume_assertions: bool,
) -> (i32, String) {
    let admission = match kumosql_api::admission_policy(admit.as_deref(), data.as_deref()) {
        Ok(policy) => policy,
        Err(error) => return error_result(&error),
    };
    run(
        py,
        Request::ProveWithContracts {
            contracts,
            schema,
            left,
            right,
            same_tie_breaking,
            record,
            admission,
            as_of,
            assume_assertions,
            search: Default::default(),
            terms: Default::default(),
        },
        schema_text,
    )
}

/// `kumosql semantic-parity`: `(exit_status, json_text)`.
#[pyfunction]
#[pyo3(signature = (legacy_sql, replacement_sql=None, columns=None, star=None, workbook=None, contracts=None, schema=None, schema_text=None, same_tie_breaking=false, congruence=false, shared_choice=false, admit=None, data=None, as_of=None, reconcile_key=vec![], float_tolerance=None, known_differences=None, old_model=None, new_model=None, model=None, replaces=None, project=None, base=None, head=None, repo=None, compiled=None, inline_left=vec![], inline_right=vec![]))]
#[allow(clippy::too_many_arguments)]
fn semantic_parity(
    py: Python<'_>,
    legacy_sql: String,
    replacement_sql: Option<String>,
    columns: Option<Vec<String>>,
    star: Option<PathBuf>,
    workbook: Option<PathBuf>,
    contracts: Option<PathBuf>,
    schema: Option<PathBuf>,
    schema_text: Option<String>,
    same_tie_breaking: bool,
    congruence: bool,
    shared_choice: bool,
    admit: Option<String>,
    data: Option<String>,
    as_of: Option<String>,
    reconcile_key: Vec<String>,
    float_tolerance: Option<String>,
    known_differences: Option<PathBuf>,
    old_model: Option<String>,
    new_model: Option<String>,
    model: Option<String>,
    replaces: Option<String>,
    project: Option<PathBuf>,
    base: Option<PathBuf>,
    head: Option<PathBuf>,
    repo: Option<PathBuf>,
    compiled: Option<PathBuf>,
    inline_left: Vec<String>,
    inline_right: Vec<String>,
) -> (i32, String) {
    let admission = match kumosql_api::admission_policy(admit.as_deref(), data.as_deref()) {
        Ok(policy) => policy,
        Err(error) => return error_result(&error),
    };
    let models = model.map(|model| kumosql_api::ModelSelection {
        model,
        replaces,
        project,
        base,
        head,
        repo,
        compiled,
        inline_left,
        inline_right,
    });
    run(
        py,
        Request::SemanticParity {
            legacy_sql,
            replacement_sql,
            columns,
            star,
            workbook,
            contracts,
            schema,
            same_tie_breaking,
            congruence,
            shared_choice,
            admission,
            reconcile: kumosql_api::ReconcileFlags {
                as_of,
                key: reconcile_key,
                float_tolerance,
                known_differences,
                old_model,
                new_model,
            },
            models,
            now: None,
        },
        schema_text,
    )
}

#[pyfunction]
fn check(py: Python<'_>, sql: String) -> (i32, String) {
    run(py, Request::Check { sql }, None)
}

#[pyfunction]
fn lineage(py: Python<'_>, sql: String) -> (i32, String) {
    run(py, Request::Lineage { sql, schema: None }, None)
}

#[pyfunction]
fn query_containment(
    py: Python<'_>,
    narrow: String,
    broad: String,
    set: bool,
    same_tie_breaking: bool,
) -> (i32, String) {
    run(
        py,
        Request::QueryContainment {
            narrow,
            broad,
            set,
            same_tie_breaking,
            schema: None,
            terms: Default::default(),
        },
        None,
    )
}

/// `kumosql to-sqlx`: `(exit_status, json_text)`. Give exactly one of `path` (a SQL file) and
/// `sql` (SQL text); both or neither is a `bad_arguments` error document. Nothing is written to
/// disk: the SQLX files are in the document.
#[pyfunction]
#[pyo3(signature = (path=None, sql=None, project=None, conventions=None, documented_keys=None))]
fn to_sqlx(
    py: Python<'_>,
    path: Option<PathBuf>,
    sql: Option<String>,
    project: Option<PathBuf>,
    conventions: Option<PathBuf>,
    documented_keys: Option<Vec<PathBuf>>,
) -> (i32, String) {
    let input = match (path, sql) {
        (Some(path), None) => SqlInput::File(path),
        (None, Some(sql)) => SqlInput::Text(sql),
        _ => {
            let error = CliError::new(
                ErrorKind::BadArguments,
                "give exactly one of a SQL file path and SQL text",
            );
            let output = Output::error(&error, false);
            return (output.exit_code, output.stdout);
        }
    };
    let project = project.map(|project_dir| kumosql_api::SqlxProjectInput {
        project_dir,
        compiled: None,
        conventions,
        documented_keys: documented_keys.unwrap_or_default(),
    });
    run(py, Request::ToSqlx { input, project }, None)
}

/// `kumosql schema <command>`: `(exit_status, json_text)`. An unknown command name is a
/// `bad_arguments` error document.
#[pyfunction]
fn json_schema(py: Python<'_>, command: &str) -> (i32, String) {
    match Command::from_name(command) {
        Some(command) => run(py, Request::Schema { command }, None),
        None => {
            let error = CliError::new(ErrorKind::BadArguments, unknown_command_message());
            let output = Output::error(&error, false);
            (output.exit_code, output.stdout)
        }
    }
}

/// The message for an unknown `json_schema` command. It lists the valid names and does not repeat
/// the argument.
fn unknown_command_message() -> String {
    let names: Vec<&str> = Command::ALL.iter().map(|c| c.name()).collect();
    format!("unknown command; expected one of {}", names.join(", "))
}

/// The command names `json_schema` takes.
#[pyfunction]
fn command_names() -> Vec<&'static str> {
    Command::ALL.iter().map(|c| c.name()).collect()
}

/// Native core of the `kumosql` package: runs the `kumosql` commands and returns their JSON text.
#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    // As in the binary: a panic message could quote what was being read, so it is not printed
    // unless `KUMOSQL_DEBUG_PANIC=1` keeps the default hook. The panic itself becomes an
    // `internal` error document (see `run`). The hook belongs to this extension module's copy of
    // the Rust runtime only.
    if !kumosql_api::panic_report::debug_requested() {
        std::panic::set_hook(Box::new(|_| {}));
    }
    m.add("VERSION", kumosql_api::VERSION)?;
    m.add("MAX_SCHEMA_BYTES", kumosql_api::MAX_SCHEMA_BYTES)?;
    discovery::register(m)?;
    local::register(m)?;
    malloy_text::register(m)?;
    parity_core::register(m)?;
    parity_analysis::register(m)?;
    m.add_function(wrap_pyfunction!(actions, m)?)?;
    m.add_function(wrap_pyfunction!(compiled_lineage, m)?)?;
    m.add_function(wrap_pyfunction!(malloy, m)?)?;
    m.add_function(wrap_pyfunction!(malloy_resolve, m)?)?;
    m.add_function(wrap_pyfunction!(transforms, m)?)?;
    m.add_function(wrap_pyfunction!(untangle, m)?)?;
    m.add_function(wrap_pyfunction!(serve, m)?)?;
    m.add_function(wrap_pyfunction!(containment, m)?)?;
    m.add_function(wrap_pyfunction!(to_sqlx, m)?)?;
    m.add("MAX_CONTAINMENT_BYTES", kumosql_api::MAX_CONTAINMENT_BYTES)?;
    m.add_function(wrap_pyfunction!(containment_json, m)?)?;
    m.add_function(wrap_pyfunction!(containment_values, m)?)?;
    m.add_function(wrap_pyfunction!(request_json, m)?)?;
    m.add("MAX_REQUEST_BYTES", kumosql_protocol::MAX_REQUEST_BYTES)?;
    m.add_function(wrap_pyfunction!(fix_sql, m)?)?;
    m.add_function(wrap_pyfunction!(format_sql, m)?)?;
    m.add_function(wrap_pyfunction!(rewrite, m)?)?;
    m.add_function(wrap_pyfunction!(facts, m)?)?;
    m.add_function(wrap_pyfunction!(assertions, m)?)?;
    m.add_function(wrap_pyfunction!(checks, m)?)?;
    m.add_function(wrap_pyfunction!(replay, m)?)?;
    m.add(
        "MAX_BUSINESS_CHECKS_BYTES",
        kumosql_api::MAX_BUSINESS_CHECKS_BYTES,
    )?;
    m.add(
        "BUSINESS_CHECKS_REQUEST",
        kumosql_api::BUSINESS_CHECKS_REQUEST,
    )?;
    m.add_function(wrap_pyfunction!(business_checks, m)?)?;
    m.add_function(wrap_pyfunction!(business_checks_json, m)?)?;
    m.add("MAX_CUBE_PLAN_BYTES", kumosql_api::MAX_CUBE_PLAN_BYTES)?;
    m.add("CUBE_PLAN_REQUEST", kumosql_api::CUBE_PLAN_REQUEST)?;
    m.add_function(wrap_pyfunction!(cube_plan, m)?)?;
    m.add_function(wrap_pyfunction!(cube_plan_json, m)?)?;
    m.add_function(wrap_pyfunction!(cube_plan_outputs, m)?)?;
    m.add_function(wrap_pyfunction!(prove, m)?)?;
    m.add_function(wrap_pyfunction!(semantic_parity, m)?)?;
    m.add_function(wrap_pyfunction!(check, m)?)?;
    m.add_function(wrap_pyfunction!(lineage, m)?)?;
    m.add_function(wrap_pyfunction!(query_containment, m)?)?;
    m.add_function(wrap_pyfunction!(json_schema, m)?)?;
    m.add_function(wrap_pyfunction!(command_names, m)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Python package version (this crate's version, read by maturin) must be the version the
    /// documents carry, which is the root workspace version.
    #[test]
    fn package_version_matches_the_cli() {
        assert_eq!(env!("CARGO_PKG_VERSION"), kumosql_api::VERSION);
    }

    #[test]
    fn unknown_command_message_lists_every_name() {
        let message = unknown_command_message();
        for command in Command::ALL {
            assert!(message.contains(command.name()), "{message}");
        }
    }
}
