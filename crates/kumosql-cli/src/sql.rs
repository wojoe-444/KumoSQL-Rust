//! Commands over SQL text: `lift-subqueries`, `prove-sql-equivalent`, `prove-sql-smt`,
//! `rewrite-sql`, `evidence-summary`, `dry-run` and `eval`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Args;
use indexmap::IndexMap;
use serde_json::{json, Value};

use crate::common::{
    emit, emit_json, explicit_project, fail, pairs, prover_schema, read_sql, read_text, sql_text,
    warehouse, Failure, OrFail, Outcome, ERROR, GATE, NOT_IDEMPOTENT, OK,
};

/// The snake_case name serde gives a status enum.
fn status_name<T: serde::Serialize>(status: &T) -> String {
    match serde_json::to_value(status) {
        Ok(Value::String(s)) => s,
        _ => "unknown".into(),
    }
}

// ---------------------------------------------------------------------------------- lift-subqueries

#[derive(Args, Debug)]
pub struct LiftArgs {
    /// Input SQL or SQLX: a file, - for standard input, or the SQL text.
    pub input: String,
    /// Write the lifted SQL here (default: standard output).
    #[arg(short, long)]
    pub output: Option<PathBuf>,
    /// Print the transformation summary and every diagnostic to standard error.
    #[arg(long)]
    pub report: bool,
    /// Print the whole result as JSON instead of the SQL.
    #[arg(long)]
    pub json: bool,
}

pub fn lift(args: &LiftArgs) -> Outcome {
    let sql = read_sql(&args.input)?;
    let result = kumosql_prover::lift_subqueries(&sql);
    if args.report {
        eprintln!(
            "statements={} transformed={} lifted={} remaining={} diagnostics={}",
            result.statements,
            result.transformed_statements,
            result.lifted_subqueries,
            result.remaining_inline_subqueries,
            result.diagnostics.len()
        );
    }
    if args.report || !result.success() {
        for d in &result.diagnostics {
            eprintln!("diagnostic: {}: {}", d.code, d.message);
        }
    }
    if args.json {
        let mut value = serde_json::to_value(&result).unwrap_or(Value::Null);
        value["success"] = json!(result.success());
        emit_json(&value, None)?;
        if result.success() {
            if let Some(path) = &args.output {
                emit(&sql_text(&result.sql), Some(path))?;
            }
        }
        return Ok(if result.success() { OK } else { ERROR });
    }
    if !result.success() {
        return Ok(ERROR);
    }
    emit(&sql_text(&result.sql), args.output.as_deref())?;
    Ok(OK)
}

// ---------------------------------------------------------------------------------- prove-sql-equivalent

#[derive(Args, Debug)]
pub struct ProveArgs {
    /// Left SQL: a file, - for standard input, or the SQL text.
    pub left: String,
    /// Right SQL: a file, - for standard input, or the SQL text.
    pub right: String,
    /// Also require the same ORDER BY on both queries (rows tied on its keys may still come back in either order).
    #[arg(long)]
    pub respect_row_order: bool,
    /// Read supported Spark and Calcite syntax as equivalent BigQuery constructs.
    #[arg(long)]
    pub extended_syntax: bool,
    /// Write generated BigQuery SQL that compares the two result bags (not their order).
    #[arg(long, value_name = "FILE")]
    pub verifier_sql: Option<PathBuf>,
    /// When the pair is not proven, look for facts (NOT NULL, unique keys, foreign keys) that would make it equivalent; exit 3 when found.
    #[arg(long)]
    pub conditional: bool,
    /// JSON of declared table facts: {"t": ["col", ...]}, {"t": {"col": "TYPE"}} or {"tables": {...}}.
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,
    /// When the pair is not proven, print a verified predicate P such that the queries are equivalent except when P holds.
    #[arg(long)]
    pub explain_difference: bool,
    /// With the predicate P, also print it as a known-difference rule (YAML) for `kumosql reconcile --rules`; implies --explain-difference.
    #[arg(long)]
    pub emit_rule: bool,
    /// Name of the emitted rule; implies --emit-rule.
    #[arg(long)]
    pub rule_name: Option<String>,
    /// Write the emitted rule to this .yml, .yaml or .json file instead of printing it; implies --emit-rule.
    #[arg(long, value_name = "FILE")]
    pub rule_output: Option<PathBuf>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

fn surface_json(surface: &kumosql_prover::DifferenceSurface) -> Value {
    serde_json::to_value(surface).unwrap_or(Value::Null)
}

pub fn prove(args: &ProveArgs) -> Outcome {
    let emit_rule = args.emit_rule || args.rule_name.is_some() || args.rule_output.is_some();
    if let Some(path) = &args.rule_output {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        if !matches!(ext.as_str(), "yml" | "yaml" | "json") {
            return Err(fail("--rule-output must end in .yml, .yaml or .json"));
        }
    }
    let left = read_sql(&args.left)?;
    let right = read_sql(&args.right)?;
    let mut options = kumosql_prover::ProveOptions {
        ignore_row_order: !args.respect_row_order,
        conditional: args.conditional,
        extended_syntax: args.extended_syntax,
        ..kumosql_prover::ProveOptions::default()
    };
    if let Some(path) = &args.schema {
        options.schema = Some(prover_schema(path)?);
    }
    let result = kumosql_prover::prove_statements(&left, &right, &options);
    if let Some(path) = &args.verifier_sql {
        if let Some(sql) = &result.verifier_sql {
            emit(&sql_text(sql), Some(path))?;
        }
    }
    let conditional = args.conditional
        && !result.proven()
        && !args.respect_row_order
        && !result.conditions.is_empty();
    let search = (args.explain_difference || emit_rule)
        && !result.proven()
        && !args.respect_row_order
        && !conditional;
    let surface = if search {
        kumosql_prover::find_difference_surface(&left, &right, &options)
    } else {
        None
    };
    let status = if conditional {
        "proven_conditionally".to_string()
    } else {
        status_name(&result.status)
    };
    if args.json {
        let mut value = serde_json::to_value(&result).unwrap_or(Value::Null);
        value["status"] = json!(status);
        if search {
            value["except_when"] = surface.as_ref().map(surface_json).unwrap_or(Value::Null);
        }
        emit_json(&value, None)?;
    } else {
        println!("{status}");
        if conditional {
            println!(
                "equivalent on every database meeting the conditions below; without them: {}",
                result.reason
            );
        } else {
            println!("{}", result.reason);
        }
        if conditional {
            for c in &result.conditions {
                println!("condition: {}", c.text);
                if !c.check_sql.is_empty() {
                    println!("check: {}", c.check_sql);
                }
            }
            for a in &result.assumptions {
                println!("diagnostic: assumption: {a}");
            }
        } else {
            for d in &result.diagnostics {
                println!("diagnostic: {d}");
            }
        }
        if let Some(surface) = &surface {
            println!("{}", surface.describe());
        } else if search {
            println!("equivalent except when: no verified difference predicate was found");
        }
    }
    if emit_rule {
        emit_difference_rule(
            surface.as_ref(),
            search,
            result.proven(),
            args.rule_name.as_deref(),
            args.rule_output.as_deref(),
        )?;
    }
    if conditional {
        return Ok(GATE);
    }
    Ok(if result.proven() { OK } else { ERROR })
}

fn emit_difference_rule(
    surface: Option<&kumosql_prover::DifferenceSurface>,
    searched: bool,
    proven: bool,
    name: Option<&str>,
    output: Option<&Path>,
) -> Result<(), Failure> {
    use kumosql_analysis::reconcile_rules::{dump_rules, rule_from_difference_surface, save_rules};
    let Some(surface) = surface else {
        let why = if proven {
            "the queries were proven equivalent"
        } else if !searched {
            "--respect-row-order or a conditional proof turns the difference search off"
        } else {
            "the search found no verified difference predicate"
        };
        eprintln!("rule: none emitted: {why}");
        return Ok(());
    };
    let rule = match rule_from_difference_surface(surface, name, None) {
        Ok(rule) => rule,
        Err(e) => {
            eprintln!("rule: none emitted: {e}");
            return Ok(());
        }
    };
    match output {
        Some(path) => {
            save_rules(std::slice::from_ref(&rule), path).or_fail("--rule-output")?;
            println!("rule: {} written to {}", rule.name, path.display());
        }
        None => emit(&dump_rules(std::slice::from_ref(&rule), "yaml"), None)?,
    }
    Ok(())
}

// ---------------------------------------------------------------------------------- prove-sql-smt

#[derive(Args, Debug)]
pub struct SmtArgs {
    /// Left query: a file, - for standard input, or the SQL text.
    pub left: String,
    /// Right query: a file, - for standard input, or the SQL text.
    pub right: String,
    /// JSON of declared table facts: {"t": ["col", ...]}, {"t": {"col": "TYPE"}} or {"tables": {...}}.
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,
    /// When the pair is not proven, look for facts (NOT NULL, unique keys, foreign keys) that would make it equivalent; exit 3 when found.
    #[arg(long)]
    pub conditional: bool,
    /// When the pair is refuted, add except_when: a verified predicate P such that the queries are equivalent except when P holds.
    #[arg(long)]
    pub explain_difference: bool,
    /// Compare rows in order (both queries need an equivalent ORDER BY).
    #[arg(long)]
    pub respect_row_order: bool,
    /// Read supported Spark and Calcite syntax as equivalent BigQuery constructs.
    #[arg(long)]
    pub extended_syntax: bool,
    /// Normalize sums and products under exact arithmetic assumptions listed in the result.
    #[arg(long)]
    pub exact_arithmetic: bool,
    /// Proof deadline in milliseconds (1 to 4294967295). An undecided result reports timed_out.
    #[arg(
        long,
        value_name = "MS",
        default_value_t = 5000,
        allow_negative_numbers = true,
        value_parser = kumosql_prover::deadline::parse_timeout_ms
    )]
    pub timeout_ms: u64,
}

pub fn smt(args: &SmtArgs) -> Outcome {
    let left = read_sql(&args.left)?;
    let right = read_sql(&args.right)?;
    let schema = match &args.schema {
        Some(path) => Some(prover_schema(path)?),
        None => None,
    };
    let started = std::time::Instant::now();
    let limit = std::time::Duration::from_millis(args.timeout_ms);
    let options = kumosql_prover::SmtOptions {
        schema: schema.as_ref(),
        ignore_row_order: !args.respect_row_order,
        conditional: args.conditional,
        exact_arithmetic: args.exact_arithmetic,
        timeout: Some(limit),
        ..kumosql_prover::SmtOptions::default()
    };
    let result = if args.extended_syntax {
        kumosql_prover::prove_equivalent_smt_extended(&left, &right, &options)
    } else {
        kumosql_prover::prove_equivalent_smt(&left, &right, &options)
    };
    // with --conditional, facts under which an unproven pair is equivalent make it conditional
    let conditional = result.conditionally_proven()
        || (args.conditional && !result.proven() && !result.conditions.is_empty());
    let mut payload = json!({
        "status": if conditional { "proven_conditionally".to_string() } else { status_name(&result.status) },
        "reason": result.reason,
        "method": result.method,
        "assumptions": result.assumptions,
    });
    if conditional {
        payload["unconditional_status"] = json!(status_name(&result.status));
    }
    if !result.conditions.is_empty() {
        payload["conditions"] = serde_json::to_value(&result.conditions).unwrap_or(Value::Null);
    }
    if let Some(c) = &result.counterexample {
        payload["counterexample"] = serde_json::to_value(c).unwrap_or(Value::Null);
    }
    if result.timed_out {
        payload["timed_out"] = json!(true);
    }
    if !result.diagnostics.is_empty() {
        payload["diagnostics"] = json!(result.diagnostics);
    }
    if args.explain_difference && result.status == kumosql_prover::SmtStatus::NotEquivalent {
        let prove = kumosql_prover::ProveOptions {
            schema: schema.clone(),
            ignore_row_order: !args.respect_row_order,
            ..kumosql_prover::ProveOptions::default()
        };
        // the same limit covers this search: what is left of it after the proof
        let _limit = kumosql_prover::deadline::scope(Some(limit.saturating_sub(started.elapsed())));
        let surface = kumosql_prover::find_difference_surface(&left, &right, &prove);
        if kumosql_prover::deadline::expired() {
            payload["diagnostics"] = json!(result
                .diagnostics
                .iter()
                .cloned()
                .chain(["except_when was not computed: the time limit was reached".to_string()])
                .collect::<Vec<_>>());
        } else if let Some(surface) = surface {
            payload["except_when"] = surface_json(&surface);
        }
    }
    emit_json(&payload, None)?;
    Ok(if result.proven() {
        OK
    } else if conditional {
        GATE
    } else {
        ERROR
    })
}

// ---------------------------------------------------------------------------------- rewrite-sql

#[derive(Args, Debug)]
pub struct RewriteArgs {
    /// Input SQL or SQLX: a file, - for standard input, or the SQL text.
    #[arg(required_unless_present = "list_rules")]
    pub input: Option<String>,
    /// Rule to apply; repeat to apply several in order (see --list-rules). `canonical` is every rule that can run together, in a fixed-point order.
    #[arg(
        short,
        long = "rule",
        value_name = "RULE",
        required_unless_present = "list_rules"
    )]
    pub rules: Vec<String>,
    /// Print the available rules and exit.
    #[arg(long)]
    pub list_rules: bool,
    /// Write the rewritten SQL here (default: standard output).
    #[arg(short, long)]
    pub output: Option<PathBuf>,
    /// Exit 0 after writing output that is unproven or only planner checked.
    #[arg(long)]
    pub allow_unproven: bool,
    /// Also run the rules on their own output and exit 4 if it changes again.
    #[arg(long)]
    pub check_idempotence: bool,
    /// Opt in to a BigQuery planning and output-schema check in this project (credentials required; never compares rows).
    #[arg(long, value_name = "PROJECT")]
    pub planner_project: Option<String>,
    /// BigQuery job location for the opt-in planner check.
    #[arg(long, requires = "planner_project")]
    pub planner_location: Option<String>,
    /// Compiled SQL for the original SQLX input.
    #[arg(long, value_name = "FILE", requires = "planner_project")]
    pub planner_compiled_original: Option<PathBuf>,
    /// Compiled SQL for the rewritten SQLX output.
    #[arg(long, value_name = "FILE", requires = "planner_project")]
    pub planner_compiled_rewritten: Option<PathBuf>,
    /// Opt in to a local comparison on synthetic data with the pure-Rust evaluator (needs --synthetic-schema); agreement is evidence, not proof.
    #[arg(long, requires = "synthetic_schema")]
    pub synthetic_check: bool,
    /// JSON mapping of source tables to columns, e.g. {"p.d.t": {"id": "INT64"}}.
    #[arg(long, value_name = "FILE", requires = "synthetic_check")]
    pub synthetic_schema: Option<PathBuf>,
    /// Number of synthetic datasets (seeds 0..N-1) for --synthetic-check.
    #[arg(long, default_value_t = 8, value_name = "N")]
    pub synthetic_seeds: u64,
    /// Print a JSON report (SQL, every step, the verification and checks) on standard output instead of the SQL.
    #[arg(long)]
    pub json: bool,
}

fn rule_names(requested: &[String]) -> Result<Vec<String>, Failure> {
    let known = kumosql_rewrite::available_rules();
    let mut names = Vec::new();
    for name in requested {
        if name == "canonical" {
            names.extend(kumosql_rewrite::canonical_rule_order());
        } else if known.contains(name) {
            names.push(name.clone());
        } else {
            return Err(fail(format!(
                "unknown rule {name:?}; choose from: canonical, {}",
                known.join(", ")
            )));
        }
    }
    Ok(names)
}

fn synthetic_schema(path: &Path) -> Result<kumosql_prover::SyntheticSchema, Failure> {
    let value: Value = serde_json::from_str(&read_text(path)?)
        .map_err(|e| fail(format!("cannot read --synthetic-schema: {e}")))?;
    let Some(tables) = value.as_object() else {
        return Err(fail(
            "--synthetic-schema must map tables to {column: type} objects",
        ));
    };
    let mut schema = kumosql_prover::SyntheticSchema::new();
    for (table, columns) in tables {
        let Some(columns) = columns.as_object() else {
            return Err(fail(format!(
                "--synthetic-schema: {table} must map columns to types"
            )));
        };
        let mut out = IndexMap::new();
        for (column, ty) in columns {
            out.insert(column.clone(), ty.as_str().unwrap_or("STRING").to_string());
        }
        schema.insert(table.clone(), out);
    }
    Ok(schema)
}

fn print_check_evidence(check: &kumosql_rewrite::VerificationCheck) {
    for (key, value) in &check.evidence {
        match key.as_str() {
            "scope" => {}
            "estimated_bytes_delta" => {
                if !value.is_null() {
                    eprintln!("    estimated bytes delta: {value} bytes (estimate)");
                }
            }
            "schema_differences" => {
                for d in value.as_array().into_iter().flatten() {
                    eprintln!("    schema difference: {}", d.as_str().unwrap_or(""));
                }
            }
            _ => eprintln!("    {key}={value}"),
        }
    }
}

pub fn rewrite(args: &RewriteArgs) -> Outcome {
    if args.list_rules {
        for name in kumosql_rewrite::available_rules() {
            let summary = kumosql_rewrite::get_rule(&name)
                .map(|r| r.summary().to_string())
                .unwrap_or_default();
            println!("{name}\t{summary}");
        }
        println!("canonical\tevery rule that can run together, in a fixed-point order");
        return Ok(OK);
    }
    if args.synthetic_seeds < 1 {
        return Err(fail("--synthetic-seeds must be at least 1"));
    }
    if args.synthetic_seeds != 8 && !args.synthetic_check {
        return Err(fail("--synthetic-seeds requires --synthetic-check"));
    }
    if args.planner_compiled_original.is_some() != args.planner_compiled_rewritten.is_some() {
        return Err(fail(
            "provide both --planner-compiled-original and --planner-compiled-rewritten",
        ));
    }
    let rules = rule_names(&args.rules)?;
    let input = read_sql(args.input.as_deref().unwrap_or("-"))?;
    let mut result = kumosql_rewrite::apply_rules(&rules, &input).or_fail("")?;
    if let Some(project) = &args.planner_project {
        let project = explicit_project(Some(project), "--planner-project")?;
        let compiled = |p: &Option<PathBuf>| -> Result<Option<String>, Failure> {
            p.as_deref().map(read_text).transpose()
        };
        let options = kumosql_rewrite::PlannerOptions {
            location: args.planner_location.clone(),
            compiled_original_sql: compiled(&args.planner_compiled_original)?,
            compiled_rewritten_sql: compiled(&args.planner_compiled_rewritten)?,
        };
        let w = warehouse(None)?;
        result = kumosql_rewrite::attach_planner_check(
            &result,
            &project,
            w.transport.as_ref(),
            w.token.as_ref(),
            &options,
        )
        .map_err(fail)?;
    }
    if args.synthetic_check {
        let path = args
            .synthetic_schema
            .as_deref()
            .ok_or_else(|| fail("--synthetic-check requires --synthetic-schema"))?;
        let schema = synthetic_schema(path)?;
        let options =
            kumosql_rewrite::SyntheticCheckOptions::default().with_seeds(0..args.synthetic_seeds);
        result =
            kumosql_rewrite::attach_synthetic_check(&result, &schema, &options).map_err(fail)?;
    }
    for step in &result.steps {
        eprintln!(
            "{}: changes={} verification={}",
            step.rule, step.changes, step.verification.status
        );
        for d in &step.diagnostics {
            eprintln!("  diagnostic: {}: {}", d.code, d.message);
        }
        for detail in &step.verification.details {
            eprintln!("  detail: {detail}");
        }
    }
    eprintln!("verification={}", result.verification.status);
    for check in &result.verification.checks {
        eprintln!("  check {}={}: {}", check.kind, check.outcome, check.detail);
        print_check_evidence(check);
    }
    let rules_ok = result.steps.iter().all(|s| s.rule_success);
    let idempotence = if args.check_idempotence && rules_ok {
        Some(kumosql_rewrite::check_idempotence(&rules, &input).or_fail("")?)
    } else {
        None
    };
    if args.json {
        let mut report = json!({
            "rules": rules,
            "sql": if rules_ok { Value::String(result.sql.clone()) } else { Value::Null },
            "changed": result.sql != result.input_sql,
            "rules_succeeded": rules_ok,
            "trusted": result.verification.trusted(),
            "verification": result.verification.to_json(),
            "steps": result.steps.iter().map(|s| json!({
                "rule": s.rule,
                "changes": s.changes,
                "rule_success": s.rule_success,
                "diagnostics": s.diagnostics,
                "verification": s.verification.to_json(),
            })).collect::<Vec<_>>(),
        });
        if let Some(check) = &idempotence {
            report["idempotence"] = check.to_json();
        }
        emit_json(&report, None)?;
    }
    if !rules_ok {
        return Ok(ERROR);
    }
    if args.json {
        if let Some(path) = &args.output {
            emit(&sql_text(&result.sql), Some(path))?;
        }
    } else {
        emit(&sql_text(&result.sql), args.output.as_deref())?;
    }
    if let Some(check) = &idempotence {
        if check.idempotent {
            eprintln!("idempotence=passed");
        } else {
            let which = if check.rules_that_changed.is_empty() {
                String::new()
            } else {
                format!(" ({})", check.rules_that_changed.join(", "))
            };
            eprintln!(
                "idempotence=failed: running the rules on their own output changed it again{which}"
            );
            return Ok(NOT_IDEMPOTENT);
        }
    }
    if !result.verification.trusted() {
        if args.allow_unproven {
            eprintln!("warning: output is not proven equivalent; accepted by --allow-unproven");
            return Ok(OK);
        }
        return Ok(GATE);
    }
    Ok(OK)
}

// ---------------------------------------------------------------------------------- evidence-summary

#[derive(Args, Debug)]
pub struct EvidenceArgs {
    /// .sql or .sqlx files, or directories searched recursively.
    #[arg(required = true)]
    pub paths: Vec<PathBuf>,
    /// Rule to apply to every file; repeat to apply several in order.
    #[arg(short, long = "rule", value_name = "RULE", required = true)]
    pub rules: Vec<String>,
    /// Withhold percentages below this many changed outputs.
    #[arg(long, default_value_t = kumosql_rewrite::DEFAULT_MIN_CHANGED)]
    pub min_changed: usize,
}

fn sql_files(path: &Path, out: &mut Vec<PathBuf>) {
    if path.is_dir() {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        let mut entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for entry in entries {
            sql_files(&entry, out);
        }
    } else if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e == "sql" || e == "sqlx")
    {
        out.push(path.to_path_buf());
    }
}

pub fn evidence(args: &EvidenceArgs) -> Outcome {
    let rules = rule_names(&args.rules)?;
    let mut files = Vec::new();
    for path in &args.paths {
        if path.is_dir() {
            sql_files(path, &mut files);
        } else if path.is_file() {
            files.push(path.clone());
        } else {
            return Err(fail(format!("no such file or folder: {}", path.display())));
        }
    }
    if files.is_empty() {
        return Err(fail("no .sql or .sqlx files found"));
    }
    let mut results = Vec::new();
    for file in &files {
        results.push(kumosql_rewrite::apply_rules(&rules, &read_text(file)?).or_fail("")?);
    }
    // only the aggregate is printed: no file names, SQL text or reasons
    let summary =
        kumosql_rewrite::summarize_evidence(results.iter(), args.min_changed).or_fail("")?;
    emit_json(&summary.to_json(), None)?;
    Ok(OK)
}

// ---------------------------------------------------------------------------------- dry-run

#[derive(Args, Debug)]
pub struct DryRunArgs {
    /// SQL (the original, when --rewritten is given): a file, - for standard input, or the SQL text.
    pub sql: String,
    /// Rewritten SQL to compare against: plans both and compares their output schemas.
    #[arg(long)]
    pub rewritten: Option<String>,
    /// The BigQuery project to run the free dry run in: the explicit opt-in to contact BigQuery.
    #[arg(long, required = true)]
    pub project: String,
    /// Job location, e.g. US or EU.
    #[arg(long)]
    pub location: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn dry_run(args: &DryRunArgs) -> Outcome {
    let sql = read_sql(&args.sql)?;
    let rewritten = args.rewritten.as_deref().map(read_sql).transpose()?;
    // SQLX must be compiled first: refuse before anything reaches the network
    if let Some(rewritten) = &rewritten {
        if kumosql_sql::looks_like_sqlx(&sql) || kumosql_sql::looks_like_sqlx(rewritten) {
            println!("planner_check=not_run: compile both SQLX inputs before planning");
            println!("scope=planning and output-schema comparison only; results were not compared");
            return Ok(ERROR);
        }
    } else if kumosql_sql::looks_like_sqlx(&sql) {
        println!("query_plan=not_run: compile SQLX before planning");
        return Ok(ERROR);
    }
    let project = explicit_project(Some(&args.project), "dry-run")?;
    let w = warehouse(None)?;
    let location = args.location.as_deref().or(w.location.as_deref());
    if let Some(rewritten) = &rewritten {
        let check = kumosql_bq::check_rewrite(
            &sql,
            rewritten,
            &project,
            location,
            w.transport.as_ref(),
            w.token.as_ref(),
        )
        .or_fail("dry run")?;
        if args.json {
            emit_json(&serde_json::to_value(&check).unwrap_or(Value::Null), None)?;
        } else {
            let opt = |v: Option<bool>| v.map(|b| b.to_string()).unwrap_or("unknown".into());
            println!("planner_check={}", check.outcome());
            println!("{}", check.reason);
            println!("original_planned={}", opt(check.original_planned()));
            println!("rewritten_planned={}", opt(check.rewritten_planned()));
            println!("schema_matches={}", opt(check.schema_matches()));
            println!("scope=planning and output-schema comparison only; results were not compared");
            for d in &check.schema_differences {
                println!("schema: {d}");
            }
            if let Some(delta) = check.estimated_bytes_delta() {
                println!("estimated_bytes_delta={delta} (estimate)");
            }
        }
        return Ok(if check.planned_same_schema == Some(true) {
            OK
        } else {
            ERROR
        });
    }
    let result = kumosql_bq::dry_run(
        &sql,
        &project,
        location,
        w.transport.as_ref(),
        w.token.as_ref(),
    )
    .or_fail("dry run")?;
    if args.json {
        emit_json(&serde_json::to_value(&result).unwrap_or(Value::Null), None)?;
        return Ok(if result.ok { OK } else { ERROR });
    }
    if !result.ok {
        println!(
            "query_plan=failed: {}",
            result
                .error_message
                .as_deref()
                .unwrap_or("BigQuery refused the query")
        );
        return Ok(ERROR);
    }
    println!("query_plan=passed");
    println!("scope=planning only; query results were not compared");
    match result.total_bytes_processed {
        Some(bytes) => println!("estimated_bytes={bytes} (estimate)"),
        None => println!("estimated_bytes=unknown"),
    }
    if !result.schema_observed {
        println!("schema=unknown: the dry run returned no output schema");
    }
    for field in &result.schema {
        println!("{}", field.describe());
    }
    Ok(OK)
}

// ---------------------------------------------------------------------------------- eval

#[derive(Args, Debug)]
pub struct EvalArgs {
    /// The GoogleSQL query: a file, - for standard input, or the SQL text.
    pub sql: String,
    /// A table read from a .csv, .tsv, .json (array of objects) or .jsonl file; types are inferred. Repeatable.
    #[arg(long = "table", value_name = "NAME=FILE")]
    pub tables: Vec<String>,
    /// A JSON file of tables: {"dataset.table": [{"col": value, ...}, ...], ...}.
    #[arg(long = "tables", value_name = "FILE")]
    pub tables_file: Option<PathBuf>,
    /// The session time zone (UTC, or a fixed offset such as +05:30).
    #[arg(long, default_value = "UTC")]
    pub time_zone: String,
    /// Print the result as JSON (columns with types, rows, and whether the order and values are reliable).
    #[arg(long)]
    pub json: bool,
}

type Record = kumosql_analysis::data_profile::Record;

fn scalar(text: &str) -> Value {
    if text.is_empty() {
        return Value::Null;
    }
    if let Ok(i) = text.parse::<i64>() {
        return json!(i);
    }
    if text.contains(['.', 'e', 'E']) {
        if let Ok(f) = text.parse::<f64>() {
            if f.is_finite() {
                return json!(f);
            }
        }
    }
    match text.to_ascii_lowercase().as_str() {
        "true" => json!(true),
        "false" => json!(false),
        _ => json!(text),
    }
}

/// The rows of a local .csv, .tsv, .json (array of objects) or .jsonl file, types inferred.
pub(crate) fn records_from_file(path: &Path) -> Result<Vec<Record>, Failure> {
    let text = read_text(path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let bad = |e: &dyn std::fmt::Display| fail(format!("{}: {e}", path.display()));
    match ext.as_str() {
        "csv" | "tsv" => {
            let mut reader = csv::ReaderBuilder::new()
                .delimiter(if ext == "tsv" { b'\t' } else { b',' })
                .from_reader(text.as_bytes());
            let headers: Vec<String> = reader
                .headers()
                .map_err(|e| bad(&e))?
                .iter()
                .map(str::to_string)
                .collect();
            let mut out = Vec::new();
            for row in reader.records() {
                let row = row.map_err(|e| bad(&e))?;
                out.push(
                    headers
                        .iter()
                        .zip(row.iter())
                        .map(|(h, v)| (h.clone(), scalar(v)))
                        .collect(),
                );
            }
            Ok(out)
        }
        "json" => records_from_value(&serde_json::from_str(&text).map_err(|e| bad(&e))?)
            .map_err(|e| bad(&e)),
        "jsonl" | "ndjson" => text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Record>(l).map_err(|e| bad(&e)))
            .collect(),
        other => Err(fail(format!(
            "{}: unknown file type .{other}; use .csv, .tsv, .json or .jsonl",
            path.display()
        ))),
    }
}

fn records_from_value(value: &Value) -> Result<Vec<Record>, String> {
    let rows = value
        .as_array()
        .ok_or_else(|| "a table must be a JSON array of objects".to_string())?;
    rows.iter()
        .map(|row| {
            row.as_object()
                .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .ok_or_else(|| "every row must be a JSON object".to_string())
        })
        .collect()
}

/// A value as JSON: numbers stay numbers when exact, NUMERIC and temporal values are text.
pub fn value_json(value: &kumosql_eval::Value) -> Value {
    use kumosql_eval::Value as V;
    match value {
        V::Null => Value::Null,
        V::Bool(b) => json!(b),
        V::Int64(i) => json!(i),
        V::Float64(f) if f.is_finite() => json!(f),
        V::Float64(f) => json!(kumosql_eval::format_double(*f)),
        V::String(s) => json!(s),
        V::Json(j) => j.clone(),
        V::Array(items) => Value::Array(items.iter().map(value_json).collect()),
        V::Struct(fields) => Value::Object(
            fields
                .iter()
                .enumerate()
                .map(|(i, (n, v))| (n.clone().unwrap_or_else(|| format!("_{i}")), value_json(v)))
                .collect(),
        ),
        other => json!(other.display()),
    }
}

fn cell(value: &kumosql_eval::Value) -> String {
    match value {
        kumosql_eval::Value::String(s) => s.clone(),
        other => other.display(),
    }
}

pub fn eval(args: &EvalArgs) -> Outcome {
    let sql = read_sql(&args.sql)?;
    let mut tables: BTreeMap<String, Vec<Record>> = BTreeMap::new();
    if let Some(path) = &args.tables_file {
        let value = crate::common::read_json(path, "--tables")?;
        let Some(map) = value.as_object() else {
            return Err(fail("--tables must map table names to arrays of rows"));
        };
        for (name, rows) in map {
            let records =
                records_from_value(rows).map_err(|e| fail(format!("--tables {name}: {e}")))?;
            tables.insert(name.clone(), records);
        }
    }
    for (name, file) in pairs(&args.tables, "--table")? {
        tables.insert(name, records_from_file(Path::new(&file))?);
    }
    let mut db = kumosql_eval::Database::new();
    for (name, records) in &tables {
        let (_, table) = kumosql_analysis::data_profile::table_from_records(records);
        db.add(name, table);
    }
    let options = kumosql_eval::EvalOptions::default().with_time_zone(&args.time_zone);
    let result = match kumosql_eval::evaluate(&sql, &db, &options) {
        Ok(result) => result,
        Err(failure) => {
            let (kind, code) = match &failure {
                kumosql_eval::EvalFailure::Unsupported(_) => ("unsupported", GATE),
                kumosql_eval::EvalFailure::AnalysisError(_) => ("analysis_error", ERROR),
                kumosql_eval::EvalFailure::RuntimeError(_) => ("runtime_error", ERROR),
            };
            if args.json {
                emit_json(&json!({"status": kind, "message": failure.message()}), None)?;
            }
            eprintln!("eval: {kind}: {}", failure.message());
            return Ok(code);
        }
    };
    if args.json {
        let value = json!({
            "status": "ok",
            "columns": result.columns.iter().map(|(n, t)| json!({"name": n, "type": t.to_string()})).collect::<Vec<_>>(),
            "rows": result.rows.iter().map(|r| r.iter().map(value_json).collect::<Vec<_>>()).collect::<Vec<_>>(),
            "ordered": result.ordered,
            "deterministic": result.deterministic,
            "inexact": result.inexact,
            "reasons": result.reasons,
        });
        emit_json(&value, None)?;
        return Ok(OK);
    }
    let header: Vec<String> = result
        .columns
        .iter()
        .enumerate()
        .map(|(i, (n, _))| n.clone().unwrap_or_else(|| format!("f{i}_")))
        .collect();
    let mut text = header.join("\t");
    text.push('\n');
    for row in &result.rows {
        text.push_str(&row.iter().map(cell).collect::<Vec<_>>().join("\t"));
        text.push('\n');
    }
    emit(&text, None)?;
    let rows = result.rows.len();
    eprintln!(
        "({rows} row{}{}{})",
        if rows == 1 { "" } else { "s" },
        if result.ordered { ", ordered" } else { "" },
        if result.deterministic {
            String::new()
        } else {
            format!("; not deterministic: {}", result.reasons.join("; "))
        }
    );
    Ok(OK)
}
