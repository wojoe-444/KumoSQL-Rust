//! Commands over whole projects: `pipeline-report`, `compare-outputs`, `incremental-report`,
//! `change-report`, `ci-check` and `scopes`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{json, Map, Value};

use crate::common::{
    emit, emit_json, fail, json_text, load_pipeline, pairs, read_json, read_text, source_schema,
    split_list, workspace, Failure, OrFail, Outcome, GATE, OK,
};

// ---------------------------------------------------------------------------------- scopes (shared)

/// The model keys a saved scope matches. `in_query` conditions are answered from the saved query
/// cache only: nothing runs.
pub fn scope_keys(
    pipeline: &kumosql_pipeline::Pipeline,
    name: &str,
) -> Result<BTreeSet<String>, Failure> {
    use kumosql_refactor::scopes;
    let ws = workspace();
    let scope = scopes::get_scope(&ws, name).ok_or_else(|| {
        fail(format!(
            "no saved scope named {name:?} (see kumosql scopes list)"
        ))
    })?;
    let cache = kumosql_refactor::scope_queries::ScopeQueries::new();
    let values = kumosql_refactor::scope_queries::QueryValues {
        cache: &cache,
        ws: &ws,
        executor: None,
    };
    scopes::scope_keys(
        pipeline,
        &scope,
        &scopes::saved_lookup(&ws),
        None,
        &scopes::RecordContext::default(),
        &[],
        &values,
    )
    .map_err(|e| fail(format!("scope {name:?}: {e}")))
}

fn read_observed(path: Option<&Path>) -> Result<Vec<kumosql_pipeline::ObservedRead>, Failure> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let value = read_json(path, "--observed-reads")?;
    let items = value
        .as_array()
        .ok_or_else(|| fail("could not read --observed-reads: expected a JSON list"))?;
    items
        .iter()
        .map(|item| kumosql_pipeline::ObservedRead::from_json(item).or_fail("--observed-reads"))
        .collect()
}

// ---------------------------------------------------------------------------------- pipeline-report

#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum Assess {
    DropColumn,
    RenameColumn,
    ChangeExpression,
    DropTable,
}

#[derive(Args, Debug)]
pub struct PipelineArgs {
    /// Dataform project root, folder of .sql files, or compiled graph JSON (dataform compile --json).
    pub root: Option<PathBuf>,
    /// Instead of a folder: clone this repository with the local git CLI (https://, ssh://, git@host:path).
    #[arg(long, value_name = "URL", conflicts_with = "root")]
    pub git: Option<String>,
    /// With --git: the branch to load.
    #[arg(long, requires = "git")]
    pub branch: Option<String>,
    /// With --git: fetch the latest commit instead of reusing the cached clone.
    #[arg(long, requires = "git")]
    pub refresh: bool,
    /// JSON or YAML mapping of source tables to columns, e.g. {"p.d.t": {"id": "INT64"}}.
    #[arg(long, value_name = "FILE")]
    pub source_schema: Option<PathBuf>,
    /// A job folder (one SQL script per scheduled job plus a jobs.yaml manifest) or a BigQuery job-history export (JSON, JSON lines or CSV): its statements are loaded as models beside the project, so lineage continues from a declaration into the job step that writes its table. Repeatable. Nothing is contacted.
    #[arg(long = "job-sql", value_name = "PATH")]
    pub job_sql: Vec<PathBuf>,
    /// Read the definitions of the views the project reads from BigQuery (the free tables.get call), so lineage continues through them; needs BigQuery credentials. Off by default: nothing reaches the network otherwise.
    #[arg(long)]
    pub fetch_schema: bool,
    /// With --fetch-schema: also ask INFORMATION_SCHEMA.VIEWS (a billed query, dry-run first and under the byte cap in Settings) for the views tables.get could not define.
    #[arg(long, requires = "fetch_schema")]
    pub fetch_views_billed: bool,
    /// YAML or JSON file naming the jobs outside the repository that build sources (producers) and the semantic models and dashboards that read outputs (consumers). Adds a boundary section to the report (or to the --assess result). Nothing it names is contacted.
    #[arg(long, value_name = "FILE")]
    pub boundary: Option<PathBuf>,
    /// Smallest SELECT subtree to report as a duplicate.
    #[arg(long, default_value_t = 12)]
    pub min_nodes: usize,
    /// Smallest tree similarity (0-1) to report as a near-duplicate.
    #[arg(long, default_value_t = 0.7)]
    pub similarity: f64,
    /// Limit the report to the models of a saved scope (see `kumosql scopes`).
    #[arg(long, value_name = "NAME")]
    pub scope: Option<String>,
    /// Instead of the report, list the models a change would affect (needs --target).
    #[arg(long, value_enum, requires = "target")]
    pub assess: Option<Assess>,
    /// Table for drop_table, or table.column for the column changes, e.g. proj.dataset.table.column.
    #[arg(long)]
    pub target: Option<String>,
    /// JSON list of job-history records (job_id, creation_time, destination, referenced_tables): observed edges and readers.
    #[arg(long, value_name = "FILE")]
    pub observed_reads: Option<PathBuf>,
    /// JSON of reviewer verdicts by sample id, e.g. {"ab12": {"correct": 4, "false_positive": 1, "missed": 0}}.
    #[arg(long, value_name = "FILE")]
    pub verdicts: Option<PathBuf>,
    /// Write a review sheet of N sampled impact reports and exit.
    #[arg(long, value_name = "N")]
    pub sample_impact: Option<usize>,
    /// Seed for --sample-impact.
    #[arg(long, default_value = "kumosql")]
    pub seed: String,
    /// Exit 3 if assets analyzed or statements matched fall below this ratio (0-1), or analysis is incomplete.
    #[arg(long, value_name = "RATIO")]
    pub min_coverage: Option<f64>,
    /// Release gate: minimum ratio (0-1) of output columns traced; exit 3 below it.
    #[arg(long, value_name = "RATIO")]
    pub min_columns_traced: Option<f64>,
    /// Release gate: minimum sampled impact accuracy (0-1); exit 3 below it.
    #[arg(long, value_name = "RATIO")]
    pub min_accuracy: Option<f64>,
    /// Release gate: minimum sampled precision (0-1); exit 3 below it.
    #[arg(long, value_name = "RATIO")]
    pub min_precision: Option<f64>,
    /// Release gate: minimum sampled recall (0-1); exit 3 below it.
    #[arg(long, value_name = "RATIO")]
    pub min_recall: Option<f64>,
    /// Release gate: minimum number of reviewed impact reports.
    #[arg(long, value_name = "N")]
    pub min_sample_size: Option<usize>,
    /// Release gate: fail while any blocking gap exists.
    #[arg(long)]
    pub require_complete: bool,
    /// JSON of release thresholds, e.g. {"min_columns_traced": 0.95, "require_complete": true}; flags override it.
    #[arg(long, value_name = "FILE")]
    pub thresholds: Option<PathBuf>,
    /// Write the JSON report here (default: standard output).
    #[arg(short, long)]
    pub output: Option<PathBuf>,
}

fn thresholds(args: &PipelineArgs) -> Result<Option<kumosql_pipeline::Thresholds>, Failure> {
    let mut values = Map::new();
    if let Some(path) = &args.thresholds {
        let loaded = kumosql_pipeline::Thresholds::from_json(&read_json(path, "thresholds file")?)
            .map_err(|e| fail(format!("unreadable thresholds file: {e}")))?;
        if let Value::Object(map) = serde_json::to_value(&loaded).unwrap_or(Value::Null) {
            for (k, v) in map {
                if !v.is_null() && v != Value::Bool(false) {
                    values.insert(k, v);
                }
            }
        }
    }
    if let Some(r) = args.min_coverage {
        values.insert("min_assets_analyzed".into(), json!(r));
        values.insert("min_statements_matched".into(), json!(r));
        values.insert("require_complete".into(), json!(true));
    }
    for (key, value) in [
        ("min_columns_traced", args.min_columns_traced),
        ("min_accuracy", args.min_accuracy),
        ("min_precision", args.min_precision),
        ("min_recall", args.min_recall),
    ] {
        if let Some(v) = value {
            values.insert(key.into(), json!(v));
        }
    }
    if let Some(n) = args.min_sample_size {
        values.insert("min_sample_size".into(), json!(n));
    }
    if args.require_complete {
        values.insert("require_complete".into(), json!(true));
    }
    if values.is_empty() {
        return Ok(None);
    }
    kumosql_pipeline::Thresholds::from_json(&Value::Object(values))
        .map(Some)
        .or_fail("")
}

/// The view types the saved BigQuery catalog of the data folder knows (read without a call), so a
/// trace stops at a view as `opaque_view`; with `fetch` (`--fetch-schema`) the definitions of the
/// views the project reads, from BigQuery, become models first.
fn with_views(
    mut pipeline: kumosql_pipeline::Pipeline,
    fetch: bool,
    billed: bool,
) -> Result<kumosql_pipeline::Pipeline, Failure> {
    use kumosql_pipeline::view_definitions::{attach, remember_catalog_types, AttachOptions};
    let dir = crate::common::data_dir();
    if fetch {
        let w = crate::common::warehouse(None)?;
        let catalog = kumosql_bq::Catalog::new(
            w.transport.clone(),
            w.token.clone(),
            kumosql_bq::StateStore::at(dir.join("state.json")),
            kumosql_bq::CatalogOptions::default()
                .with_cache_path(dir.join(kumosql_bq::catalog::CACHE_FILE_NAME)),
        );
        pipeline = attach(
            &pipeline,
            &catalog,
            AttachOptions {
                fetch: true,
                billed,
            },
        );
    }
    let inputs = kumosql_mcp::Inputs {
        data_dir: Some(dir),
        ..kumosql_mcp::Inputs::default()
    };
    remember_catalog_types(&mut pipeline, &kumosql_mcp::context::saved_catalog(&inputs));
    Ok(pipeline)
}

/// Keep only the scope's models in the report's per-model maps and lists.
fn apply_scope(report: &mut Value, name: &str, keys: &BTreeSet<String>) {
    for section in ["upstream", "table_reads", "table_writes", "dead_columns"] {
        if let Some(map) = report.get_mut(section).and_then(Value::as_object_mut) {
            map.retain(|k, _| keys.contains(k));
        }
    }
    if let Some(order) = report.get_mut("order").and_then(Value::as_array_mut) {
        order.retain(|k| k.as_str().is_some_and(|k| keys.contains(k)));
    }
    if let Some(rows) = report
        .get_mut("column_lineage")
        .and_then(Value::as_array_mut)
    {
        rows.retain(|row| {
            row.get("node")
                .and_then(Value::as_str)
                .map_or(true, |m| keys.contains(m))
        });
    }
    report["scope"] = json!({"name": name, "models": keys});
}

pub fn pipeline_report(args: &PipelineArgs) -> Outcome {
    if !(0.0..=1.0).contains(&args.similarity) {
        return Err(fail("--similarity must be between 0 and 1"));
    }
    // the same checks, and messages, as the agent server: a bad file fails before any work
    let boundary_spec = match &args.boundary {
        Some(path) => Some(
            kumosql_pipeline::read_boundary_file(path)
                .map_err(|e| fail(format!("--boundary: {e}")))?,
        ),
        None => None,
    };
    let mut pipeline = match (&args.root, &args.git) {
        (Some(root), None) => load_pipeline(root, args.source_schema.as_deref())?,
        (None, Some(url)) => {
            use kumosql_pipeline::{git_repo, LoadOptions};
            let branch = git_repo::parse_branch(args.branch.as_deref()).or_fail("--branch")?;
            let options = LoadOptions::with_schema(source_schema(args.source_schema.as_deref())?);
            let (pipeline, _) =
                git_repo::load_from_git(url, branch.as_deref(), args.refresh, &options)
                    .or_fail("--git")?;
            pipeline
        }
        _ => return Err(fail("give either a project folder or --git URL")),
    };
    if !args.job_sql.is_empty() {
        pipeline = kumosql_pipeline::job_sql::load_into(&pipeline, &args.job_sql)
            .map_err(|e| fail(format!("--job-sql: {e}")))?;
    }
    pipeline = with_views(pipeline, args.fetch_schema, args.fetch_views_billed)?;
    let boundary = match boundary_spec {
        Some(spec) => Some(
            kumosql_pipeline::boundary::build_boundary(spec, &pipeline)
                .map_err(|e| fail(format!("--boundary: {e}")))?,
        ),
        None => None,
    };
    let scope = match &args.scope {
        Some(name) => Some((name.clone(), scope_keys(&pipeline, name)?)),
        None => None,
    };
    let observed = read_observed(args.observed_reads.as_deref())?;
    if let Some(kind) = args.assess {
        let target = args.target.as_deref().unwrap_or("");
        let kind = match kind {
            Assess::DropColumn => kumosql_pipeline::ChangeKind::DropColumn,
            Assess::RenameColumn => kumosql_pipeline::ChangeKind::RenameColumn,
            Assess::ChangeExpression => kumosql_pipeline::ChangeKind::ChangeExpression,
            Assess::DropTable => kumosql_pipeline::ChangeKind::DropTable,
        };
        let (table, column) = if kind.needs_column() {
            match target.rsplit_once('.') {
                Some((t, c)) if !t.is_empty() && !c.is_empty() => (t, Some(c)),
                _ => return Err(fail("--target must be table.column for column changes")),
            }
        } else {
            (target, None)
        };
        let options = kumosql_pipeline::ImpactOptions {
            scope: scope.as_ref().map(|(_, keys)| keys.clone()),
            owned: None,
        };
        let impact = kumosql_pipeline::assess_change_with(
            &pipeline, kind, table, column, &observed, &options,
        )
        .or_fail("--assess")?;
        let mut data = serde_json::to_value(&impact).unwrap_or(Value::Null);
        if let Some(boundary) = &boundary {
            data["boundary"] = boundary.assess_section(&pipeline, kind, table, column);
        }
        emit_json(&data, args.output.as_deref())?;
        return Ok(OK);
    }
    let verdicts = match &args.verdicts {
        Some(path) => {
            kumosql_pipeline::coverage::verdicts_from_json(&read_json(path, "verdicts file")?)
                .map_err(|e| fail(format!("unreadable verdicts file: {e}")))?
        }
        None => BTreeMap::new(),
    };
    let thresholds = thresholds(args)?;
    let options = kumosql_pipeline::ReportOptions {
        observed_reads: observed,
        verdicts,
        thresholds: thresholds.clone(),
    };
    let mut report = pipeline.report(&options);
    if let Some(n) = args.sample_impact {
        let sheet = kumosql_pipeline::sample_impact_reports(&report, n, &args.seed);
        emit_json(
            &serde_json::to_value(&sheet).unwrap_or(Value::Null),
            args.output.as_deref(),
        )?;
        return Ok(OK);
    }
    if let Some(boundary) = &boundary {
        report["boundary"] = boundary.report_section(&pipeline);
    }
    if let Some((name, keys)) = &scope {
        if keys.is_empty() {
            eprintln!("warning: scope {name:?} matches no models");
        }
        apply_scope(&mut report, name, keys);
    }
    add_duplicate_sections(
        &mut report,
        &pipeline,
        args,
        scope.as_ref().map(|(_, keys)| keys),
    );
    if let Some(count) = report["diagnostic_summary"]["assets_not_analyzed"].as_u64() {
        if count > 0 {
            eprintln!(
                "warning: {count} asset{} could not be analyzed; see diagnostics in the report",
                if count == 1 { "" } else { "s" }
            );
        }
    }
    emit_json(&report, args.output.as_deref())?;
    if thresholds.is_some() {
        let gate = &report["coverage"]["gate"];
        if gate["passed"] != Value::Bool(true) {
            let failed: Vec<&str> = gate["failed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let why = if gate.is_null() {
                "coverage could not be computed".to_string()
            } else {
                failed.join(", ")
            };
            eprintln!("error: release gate failed ({why})");
            return Ok(GATE);
        }
    }
    Ok(OK)
}

fn add_duplicate_sections(
    report: &mut Value,
    pipeline: &kumosql_pipeline::Pipeline,
    args: &PipelineArgs,
    scope: Option<&BTreeSet<String>>,
) {
    use kumosql_analysis::duplicates::{duplicate_selects, near_duplicate_selects};

    let in_scope = |model: &str| scope.map_or(true, |keys| keys.contains(model));
    let duplicates: Vec<Value> = duplicate_selects(pipeline, args.min_nodes)
        .into_iter()
        .filter(|group| group.occurrences.iter().any(|o| in_scope(&o.model)))
        .map(|group| {
            json!({
                "fingerprint": group.fingerprint,
                "node_count": group.node_count,
                "sql": group.sql,
                "occurrences": group.occurrences.iter().map(|o| format!("{} ({})", o.model, o.location)).collect::<Vec<_>>(),
            })
        })
        .collect();
    let near_duplicates: Vec<Value> =
        near_duplicate_selects(pipeline, args.min_nodes, args.similarity)
            .into_iter()
            .filter(|cluster| {
                cluster
                    .variants
                    .iter()
                    .flat_map(|variant| &variant.occurrences)
                    .any(|(model, _)| in_scope(model))
            })
            .map(|cluster| cluster.to_json())
            .collect();
    report["duplicates"] = json!(duplicates);
    report["near_duplicates"] = json!(near_duplicates);
}

// ---------------------------------------------------------------------------------- compare-outputs

#[derive(Args, Debug)]
pub struct CompareArgs {
    #[command(subcommand)]
    pub command: CompareCommand,
}

#[derive(Subcommand, Debug)]
pub enum CompareCommand {
    /// One query comparing every model's fingerprints before and after.
    Compare(PlanArgs),
    /// One query fingerprinting one side, to save and compare later.
    Fingerprint {
        #[command(flatten)]
        plan: PlanArgs,
        /// The side to fingerprint.
        #[arg(long, value_parser = ["before", "after"], default_value = "before")]
        side: String,
    },
    /// The rows that differ for one model.
    Drilldown {
        #[command(flatten)]
        plan: PlanArgs,
        /// The model to drill into.
        #[arg(long)]
        model: String,
        /// Comma-separated key columns.
        #[arg(long)]
        keys: Option<String>,
        /// Comma-separated columns to compare (default: all).
        #[arg(long)]
        columns: Option<String>,
        /// The most differing rows to return.
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Summarise query results exported as JSON (e.g. bq query --format=json), then suggest audit columns (load timestamps) to skip; exit 3 when a model differs.
    Summarize {
        /// Results of the compare query, or the before fingerprints.
        results: PathBuf,
        /// The after fingerprints, when comparing two saved snapshots.
        after: Option<PathBuf>,
        /// An earlier run, to confirm audit-column suggestions: the earlier compare results, or, with two fingerprint files, the snapshot taken before the first one.
        #[arg(long, value_name = "FILE")]
        previous: Option<PathBuf>,
    },
}

#[derive(Args, Debug)]
pub struct PlanArgs {
    /// Pipeline before the refactor (project, folder or compiled graph JSON).
    pub root: PathBuf,
    /// Pipeline after the refactor, if its code differs.
    #[arg(long)]
    pub after_root: Option<PathBuf>,
    /// JSON or YAML mapping of source tables to columns.
    #[arg(long, value_name = "FILE")]
    pub source_schema: Option<PathBuf>,
    /// Project of the before tables.
    #[arg(long)]
    pub before_project: Option<String>,
    /// Dataset of the before tables.
    #[arg(long)]
    pub before_dataset: Option<String>,
    /// Appended to each before dataset.
    #[arg(long, default_value = "")]
    pub before_dataset_suffix: String,
    /// Prepended to each before table name.
    #[arg(long, default_value = "")]
    pub before_table_prefix: String,
    /// Appended to each before table name.
    #[arg(long, default_value = "")]
    pub before_table_suffix: String,
    /// Project of the after tables.
    #[arg(long)]
    pub after_project: Option<String>,
    /// Dataset of the after tables.
    #[arg(long)]
    pub after_dataset: Option<String>,
    /// Appended to each after dataset.
    #[arg(long, default_value = "")]
    pub after_dataset_suffix: String,
    /// Prepended to each after table name.
    #[arg(long, default_value = "")]
    pub after_table_prefix: String,
    /// Appended to each after table name.
    #[arg(long, default_value = "")]
    pub after_table_suffix: String,
    /// Only these models.
    #[arg(long, num_args = 1..)]
    pub models: Vec<String>,
    /// Skip this column everywhere; repeatable.
    #[arg(long = "ignore-column")]
    pub ignore_columns: Vec<String>,
    /// SQL applied to a column on both sides, e.g. "amount=ROUND({col}, 6)"; repeatable.
    #[arg(long, value_name = "COLUMN=TEMPLATE")]
    pub normalize: Vec<String>,
    /// Filter a model's scans, e.g. "orders=day >= '2026-01-01'"; repeatable.
    #[arg(long = "where", value_name = "MODEL=PREDICATE")]
    pub filters: Vec<String>,
}

fn plan(args: &PlanArgs) -> Result<kumosql_analysis::fingerprint::ComparisonPlan, Failure> {
    use kumosql_analysis::fingerprint::{plan_output_comparison, Location, Locator, PlanOptions};
    let before = load_pipeline(&args.root, args.source_schema.as_deref())?;
    let after = match &args.after_root {
        Some(root) => Some(load_pipeline(root, args.source_schema.as_deref())?),
        None => None,
    };
    let location = |project: &Option<String>,
                    dataset: &Option<String>,
                    dataset_suffix: &str,
                    prefix: &str,
                    suffix: &str| Location {
        project: project.clone(),
        dataset: dataset.clone(),
        dataset_suffix: dataset_suffix.to_string(),
        table_prefix: prefix.to_string(),
        table_suffix: suffix.to_string(),
    };
    let options = PlanOptions {
        before_location: Some(Locator::At(location(
            &args.before_project,
            &args.before_dataset,
            &args.before_dataset_suffix,
            &args.before_table_prefix,
            &args.before_table_suffix,
        ))),
        after_location: Some(Locator::At(location(
            &args.after_project,
            &args.after_dataset,
            &args.after_dataset_suffix,
            &args.after_table_prefix,
            &args.after_table_suffix,
        ))),
        models: (!args.models.is_empty()).then(|| args.models.iter().cloned().collect()),
        normalize: pairs(&args.normalize, "--normalize")?.into_iter().collect(),
        ignore_columns: args.ignore_columns.clone(),
        r#where: pairs(&args.filters, "--where")?.into_iter().collect(),
    };
    plan_output_comparison(&before, after.as_ref(), options).map_err(fail)
}

fn print_plan_diagnostics(plan: &kumosql_analysis::fingerprint::ComparisonPlan) {
    for d in &plan.diagnostics {
        eprintln!("diagnostic: {}: {}: {}", d.model, d.code, d.message);
    }
}

fn result_rows(path: &Path) -> Result<Vec<BTreeMap<String, Value>>, Failure> {
    let value = read_json(path, "results")?;
    let rows = value
        .as_array()
        .ok_or_else(|| fail(format!("{} must hold a JSON list of rows", path.display())))?;
    Ok(rows
        .iter()
        .filter_map(Value::as_object)
        .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .collect())
}

pub fn compare_outputs(args: &CompareArgs) -> Outcome {
    let sql = match &args.command {
        CompareCommand::Summarize {
            results,
            after,
            previous,
        } => {
            use kumosql_analysis::fingerprint::{
                audit_column_suggestions, audit_suggestion_lines, compare_snapshots,
                summarize_comparison,
            };
            let first = result_rows(results)?;
            let after_rows = after.as_deref().map(result_rows).transpose()?;
            let earlier = previous.as_deref().map(result_rows).transpose()?;
            let diffs = match &after_rows {
                Some(after) => compare_snapshots(&first, after),
                None => summarize_comparison(&first),
            };
            if diffs.is_empty() {
                return Err(fail(
                    "the results hold no comparison rows, so nothing was compared",
                ));
            }
            for d in &diffs {
                if d.note.is_empty() {
                    println!("{}: {}", d.model, d.status);
                } else {
                    println!("{}: {} ({})", d.model, d.status, d.note);
                }
            }
            // suggestions only: the comparison above is unchanged
            let found = audit_column_suggestions(&first, after_rows.as_deref(), earlier.as_deref());
            for line in audit_suggestion_lines(&found) {
                println!("{line}");
            }
            return Ok(if diffs.iter().all(|d| d.matches()) {
                OK
            } else {
                GATE
            });
        }
        CompareCommand::Compare(p) => {
            let plan = plan(p)?;
            print_plan_diagnostics(&plan);
            plan.compare_sql().map_err(fail)?
        }
        CompareCommand::Fingerprint { plan: p, side } => {
            let plan = plan(p)?;
            print_plan_diagnostics(&plan);
            plan.fingerprint_sql(side).map_err(fail)?
        }
        CompareCommand::Drilldown {
            plan: p,
            model,
            keys,
            columns,
            limit,
        } => {
            let plan = plan(p)?;
            print_plan_diagnostics(&plan);
            let keys = split_list(keys.as_deref());
            let columns = columns.as_deref().map(|c| split_list(Some(c)));
            plan.drilldown_sql(model, &keys, columns.as_deref(), *limit)
                .map_err(fail)?
        }
    };
    emit(&format!("{sql}\n"), None)?;
    Ok(OK)
}

// ---------------------------------------------------------------------------------- incremental-report

#[derive(Args, Debug)]
pub struct IncrementalArgs {
    /// Dataform project root.
    pub root: PathBuf,
    /// JSON of source table columns, e.g. {"events": {"id": "INT64", "ts": "TIMESTAMP"}} (replaces the inferred sources).
    #[arg(long, value_name = "FILE")]
    pub source_schema: Option<PathBuf>,
    /// Random change sequences tried per model and contract.
    #[arg(long, default_value_t = 20)]
    pub seeds: u64,
    /// Only the first N incremental models.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
    /// Machine-readable output.
    #[arg(long)]
    pub json: bool,
    /// Instead: for each full-refresh table, which incremental pattern it could use and what blocks it (suggestions only; read-only, nothing runs).
    #[arg(long)]
    pub advise: bool,
    /// With --advise: JSON of table sizes in bytes, e.g. {"orders": 5e11}, for per-run cost figures.
    #[arg(long, value_name = "FILE")]
    pub table_bytes: Option<PathBuf>,
    /// With --advise: share of a table's partitions that change per run, for the cost estimate (default 1/365).
    #[arg(long, value_name = "FRACTION")]
    pub changed_fraction: Option<f64>,
}

/// `--advise`: the incremental-fit advisor's suggestions for every full-refresh table.
fn incremental_advice(
    args: &IncrementalArgs,
    overrides: BTreeMap<String, Vec<(String, String)>>,
) -> Outcome {
    use kumosql_refactor::incremental_fit::{
        advise_project, report_json, report_text, AdviseOptions, CostAssumptions,
    };
    let sizes = match &args.table_bytes {
        Some(path) => {
            let value = read_json(path, "--table-bytes")?;
            let bad = || {
                fail("incremental-report: --table-bytes must be a JSON object of table name to bytes")
            };
            let map = value.as_object().ok_or_else(bad)?;
            let mut sizes = BTreeMap::new();
            for (name, bytes) in map {
                let bytes = bytes.as_f64().filter(|b| *b >= 0.0).ok_or_else(bad)?;
                sizes.insert(name.clone(), bytes);
            }
            Some(sizes)
        }
        None => None,
    };
    let assumptions = match args.changed_fraction {
        Some(fraction) => CostAssumptions::with_changed_fraction(fraction)
            .map_err(|e| fail(format!("incremental-report: {e}")))?,
        None => CostAssumptions::default(),
    };
    let options = AdviseOptions {
        source_schema: args.source_schema.is_some().then_some(overrides),
        table_bytes: sizes,
        assumptions,
        limit: args.limit,
    };
    let advice = advise_project(&args.root, &options);
    if args.json {
        emit_json(&report_json(&advice), None)?;
    } else {
        let text = report_text(&advice);
        emit(
            &if text.ends_with('\n') {
                text
            } else {
                format!("{text}\n")
            },
            None,
        )?;
    }
    Ok(OK)
}

pub fn incremental_report(args: &IncrementalArgs) -> Outcome {
    use kumosql_analysis::incremental::{
        check_incremental, infer_sources, parse_incremental_sqlx, summarise, IncrementalModel,
        ScanRow, SearchOptions, CONTRACTS,
    };
    if !args.root.is_dir() {
        return Err(fail("incremental-report: project folder not found"));
    }
    let mut overrides: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    if let Some(path) = &args.source_schema {
        let value = read_json(path, "--source-schema")?;
        let Some(tables) = value.as_object() else {
            return Err(fail("--source-schema must map tables to {column: type}"));
        };
        for (table, columns) in tables {
            let columns = columns.as_object().ok_or_else(|| {
                fail(format!(
                    "--source-schema: {table} must map columns to types"
                ))
            })?;
            overrides.insert(
                table.clone(),
                columns
                    .iter()
                    .map(|(c, t)| (c.clone(), t.as_str().unwrap_or("STRING").to_string()))
                    .collect(),
            );
        }
    }
    if args.advise {
        return incremental_advice(args, overrides);
    }
    if args.table_bytes.is_some() || args.changed_fraction.is_some() {
        return Err(fail(
            "--table-bytes and --changed-fraction go with --advise",
        ));
    }
    let pipeline = load_pipeline(&args.root, None)?;
    let search = SearchOptions {
        seeds: args.seeds.max(1),
        ..SearchOptions::default()
    };
    let mut rows: Vec<ScanRow> = Vec::new();
    let mut statements: BTreeMap<String, usize> = BTreeMap::new();
    for (key, m) in &pipeline.models {
        if m.kind != kumosql_pipeline::ModelKind::Incremental {
            continue;
        }
        if args.limit.is_some_and(|n| rows.len() >= n) {
            break;
        }
        let model = match parse_incremental_sqlx(&m.raw_text, key) {
            Ok(model) => model,
            Err(_) => IncrementalModel {
                target: key.clone(),
                full_sql: m.sql.clone(),
                incremental_sql: m.incremental_query.clone().unwrap_or_else(|| m.sql.clone()),
                unique_key: m.unique_keys.first().cloned().unwrap_or_default(),
                ..IncrementalModel::default()
            },
        };
        statements.insert(
            key.clone(),
            kumosql_analysis::incremental::split_statements(&model.full_sql).len(),
        );
        let sources = infer_sources(&model, &overrides);
        let verdicts = CONTRACTS
            .iter()
            .map(|(name, kinds)| {
                (
                    name.to_string(),
                    check_incremental(&model, &sources, kinds, &search),
                )
            })
            .collect();
        rows.push(ScanRow {
            model: key.clone(),
            verdicts,
        });
    }
    let summary = summarise(&rows);
    if args.json {
        emit_json(
            &json!({"summary": summary, "rows": serde_json::to_value(&rows).unwrap_or(Value::Null)}),
            None,
        )?;
        return Ok(OK);
    }
    println!(
        "{} incremental models; source columns and keys are inferred, so read each answer as 'on those assumed sources'.",
        rows.len()
    );
    for (name, counts) in &summary {
        let parts: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
        println!("  {name}: {}", parts.join(", "));
    }
    for row in &rows {
        for (contract, verdict) in &row.verdicts {
            if verdict.outcome == "diverges" {
                println!(
                    "  diverges [{contract}] {}: {} ({} source statements)",
                    row.model,
                    verdict.detail,
                    statements.get(&row.model).copied().unwrap_or(0)
                );
            }
        }
    }
    Ok(OK)
}

// ---------------------------------------------------------------------------------- change-report

#[derive(Args, Debug)]
pub struct ChangeReportArgs {
    /// Base project root or compiled graph JSON.
    pub base: PathBuf,
    /// Head project root or compiled graph JSON.
    pub head: PathBuf,
    /// JSON mapping "schema.name" to {"basis", "before", "after"}; omitted means unknown.
    #[arg(long, value_name = "FILE")]
    pub cost: Option<PathBuf>,
    /// Source schema JSON for the base snapshot (changes under SELECT * are reported).
    #[arg(long, value_name = "FILE")]
    pub base_source_schema: Option<PathBuf>,
    /// Source schema JSON for the head snapshot.
    #[arg(long, value_name = "FILE")]
    pub head_source_schema: Option<PathBuf>,
    /// Saved scope that limits which existing tables are compared.
    #[arg(long, value_name = "NAME")]
    pub scope: Option<String>,
    /// Skip the already-done-elsewhere section.
    #[arg(long)]
    pub no_overlaps: bool,
    /// For each unproven query rewrite, add the verified predicate P when the versions are "equivalent except when P".
    #[arg(long)]
    pub explain_differences: bool,
    /// The report title.
    #[arg(long, default_value = "Change report")]
    pub title: String,
    /// Write JSON here (default: standard output).
    #[arg(short, long)]
    pub output: Option<PathBuf>,
}

pub fn change_report(args: &ChangeReportArgs) -> Outcome {
    use kumosql_refactor::change_report::{
        build_change_report, load_snapshot, normalize_cost, ReportOptions,
    };
    let mut costs = BTreeMap::new();
    if let Some(path) = &args.cost {
        let value = read_json(path, "--cost")?;
        let Some(map) = value.as_object() else {
            return Err(fail("--cost must map \"schema.name\" to cost entries"));
        };
        for (name, entry) in map {
            costs.insert(
                name.clone(),
                normalize_cost(Some(entry)).map_err(|e| fail(format!("--cost {name}: {e}")))?,
            );
        }
    }
    let base_schema = crate::common::source_schema(args.base_source_schema.as_deref())?;
    let head_schema = crate::common::source_schema(args.head_source_schema.as_deref())?;
    for root in [&args.base, &args.head] {
        if !root.exists() {
            return Err(fail(format!("no such project: {}", root.display())));
        }
    }
    let (base, base_root) = load_snapshot(&args.base, base_schema).map_err(fail)?;
    let (head, head_root) = load_snapshot(&args.head, head_schema).map_err(fail)?;
    let scope = match &args.scope {
        Some(name) => {
            let mut keys = scope_keys(&base, name)?;
            keys.extend(scope_keys(&head, name)?);
            Some(keys)
        }
        None => None,
    };
    let options = ReportOptions {
        base_root: base_root.as_deref(),
        head_root: head_root.as_deref(),
        costs,
        title: Some(args.title.clone()),
        base_label: Some(args.base.display().to_string()),
        head_label: Some(args.head.display().to_string()),
        generated_at: None,
        scope,
        owned: None,
        skip_overlaps: args.no_overlaps,
        explain_differences: args.explain_differences,
    };
    let report = build_change_report(&base, &head, &options);
    emit_json(&json!({"report": report}), args.output.as_deref())?;
    Ok(OK)
}

// ---------------------------------------------------------------------------------- ci-check

#[derive(Args, Debug)]
pub struct CiCheckArgs {
    /// Change report JSON file (- for standard input): the report, or {"report": ...}.
    pub report: PathBuf,
    /// Write the Markdown review comment here.
    #[arg(long, value_name = "FILE")]
    pub comment_out: Option<PathBuf>,
    /// Write the check JSON here (default: standard output).
    #[arg(long, value_name = "FILE")]
    pub check_out: Option<PathBuf>,
    /// Conclude failure when any change is unproven.
    #[arg(long)]
    pub fail_on_unproven: bool,
    /// Exit 3 when the conclusion is failure.
    #[arg(long)]
    pub exit_code: bool,
}

pub fn ci_check(args: &CiCheckArgs) -> Outcome {
    use kumosql_refactor::ci_check::{build_check, render_comment, report_of};
    let data = match read_text(&args.report)
        .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|e| fail(e.to_string())))
    {
        Ok(value) => Some(value),
        Err(e) => {
            eprintln!("could not read report: {}", e.message);
            None
        }
    };
    let report = data.as_ref().and_then(report_of);
    let check = build_check(report, args.fail_on_unproven);
    if let Some(path) = &args.comment_out {
        emit(&render_comment(report, args.fail_on_unproven), Some(path))?;
    }
    emit(&json_text(&check), args.check_out.as_deref())?;
    Ok(if args.exit_code && check["conclusion"] == "failure" {
        GATE
    } else {
        OK
    })
}

// ---------------------------------------------------------------------------------- scopes

#[derive(Args, Debug)]
pub struct ScopesArgs {
    #[command(subcommand)]
    pub command: ScopesCommand,
}

#[derive(Subcommand, Debug)]
pub enum ScopesCommand {
    /// Show saved scopes, one JSON object per line.
    List,
    /// Create or replace a scope: a rule (--rule / --rule-file, nested AND/OR/NOT) or a simple 'field in values' filter (--field).
    Add {
        /// Scope name, e.g. "My Team".
        name: String,
        /// A field and its values, e.g. --field author=ana@co.com,bo@co.com (end a value with * for a prefix); repeatable.
        #[arg(long, value_name = "FIELD=VALUE[,VALUE...]")]
        field: Vec<String>,
        /// Rule as JSON, e.g. '{"field": "dataset", "op": "in", "value": ["sales"]}'; groups are {"all": [...]}, {"any": [...]} and {"not": rule}.
        #[arg(long)]
        rule: Option<String>,
        /// Read the rule JSON from a file.
        #[arg(long, value_name = "FILE")]
        rule_file: Option<PathBuf>,
        /// Data domains the scope applies to: models, jobs, bigquery (default: the ones its fields fit).
        #[arg(long, num_args = 1.., value_name = "DOMAIN")]
        applies_to: Vec<String>,
    },
    /// Delete a scope.
    Remove {
        /// The scope to delete.
        name: String,
    },
    /// List the fields a rule can use, found in your data.
    Fields {
        /// Dataform project (or compiled graph) to read model and profile fields from.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Source schema JSON, as for pipeline-report.
        #[arg(long, value_name = "FILE")]
        source_schema: Option<PathBuf>,
        /// Job-history JSON list to read job fields from.
        #[arg(long, value_name = "FILE")]
        observed_reads: Option<PathBuf>,
        /// Print JSON instead of tab-separated lines.
        #[arg(long)]
        json: bool,
    },
}

pub fn scopes(args: &ScopesArgs) -> Outcome {
    use kumosql_refactor::scopes;
    let ws = workspace();
    match &args.command {
        ScopesCommand::List => {
            for scope in scopes::list_scopes(&ws) {
                println!("{}", scope.to_json());
            }
        }
        ScopesCommand::Add {
            name,
            field,
            rule,
            rule_file,
            applies_to,
        } => {
            let given = [!field.is_empty(), rule.is_some(), rule_file.is_some()];
            if given.iter().filter(|g| **g).count() != 1 {
                return Err(fail("give exactly one of --field, --rule or --rule-file"));
            }
            let mut data = json!({"name": name});
            if !field.is_empty() {
                let mut filters: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for (f, values) in pairs(field, "--field")? {
                    let values = split_list(Some(&values));
                    if f.is_empty() || values.is_empty() {
                        return Err(fail("--field expects FIELD=VALUE[,VALUE...]"));
                    }
                    filters.entry(f).or_default().extend(values);
                }
                data["fields"] = json!(filters);
            } else {
                let text = match (rule, rule_file) {
                    (Some(text), _) => text.clone(),
                    (None, Some(path)) => read_text(path)?,
                    _ => unreachable!(),
                };
                data["rule"] = serde_json::from_str(&text)
                    .map_err(|e| fail(format!("could not read the rule: {e}")))?;
            }
            if !applies_to.is_empty() {
                data["applies_to"] = json!(applies_to);
            }
            let scope = scopes::parse_scope_with(&data, &scopes::all_domains(&ws)).or_fail("")?;
            scopes::save_scope(&ws, scope).or_fail("")?;
            eprintln!("saved scope {name:?}");
        }
        ScopesCommand::Remove { name } => {
            if !scopes::delete_scope(&ws, name).or_fail("")? {
                return Err(fail(format!("no saved scope named {name:?}")));
            }
            eprintln!("removed scope {name:?}");
        }
        ScopesCommand::Fields {
            root,
            source_schema,
            observed_reads,
            json,
        } => {
            let pipeline = match root {
                Some(root) => Some(load_pipeline(root, source_schema.as_deref())?),
                None => None,
            };
            let records: Vec<Map<String, Value>> = match observed_reads {
                Some(path) => {
                    let value = read_json(path, "--observed-reads")?;
                    value
                        .as_array()
                        .ok_or_else(|| {
                            fail("could not read --observed-reads: expected a JSON list")
                        })?
                        .iter()
                        .map(scopes::job_record)
                        .collect()
                }
                None => Vec::new(),
            };
            let profiles = pipeline
                .as_ref()
                .map(|p| kumosql_analysis::profile_pipeline(p, &Default::default()));
            let fields = scopes::discover_fields(
                pipeline.as_ref(),
                &records,
                profiles.as_ref(),
                &scopes::RecordContext::default(),
                5,
                5000,
            );
            if *json {
                emit_json(
                    &Value::Array(fields.iter().map(|f| f.to_json()).collect()),
                    None,
                )?;
            } else {
                for info in &fields {
                    let examples = if info.examples.is_empty() {
                        String::new()
                    } else {
                        let shown: Vec<&str> =
                            info.examples.iter().take(3).map(String::as_str).collect();
                        format!("  e.g. {}", shown.join(", "))
                    };
                    println!("{}\t{}\t{}{examples}", info.name, info.source, info.kind);
                }
            }
        }
    }
    Ok(OK)
}
