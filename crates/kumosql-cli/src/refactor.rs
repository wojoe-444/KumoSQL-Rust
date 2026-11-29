//! Verified refactors: `prove-tables`, `consolidate-tables`, `equivalence`, `refactor`,
//! `minimize-tables`, `reduce-project` and `shared-model`. Every move is kept only when each
//! observable output is proved equal; results are previews and patches, and only
//! `reduce-project --write` edits a project folder.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{json, Value};

use crate::common::{
    data_dir, emit, emit_json, fail, load_pipeline, project_folder, read_json, workspace, OrFail,
    Outcome, ERROR, GATE, OK,
};

/// The progress callback the searches take.
type Progress = Option<Arc<dyn Fn(&str) + Send + Sync>>;

/// Progress lines go to standard error, so standard output stays one JSON document.
fn progress() -> Progress {
    Some(Arc::new(|line: &str| eprintln!("{line}")))
}

/// The time limit of each proof attempt, shared by `prove-tables`, `consolidate-tables` and
/// `reduce-project`. It limits one prover call, not loading the project or a whole search.
#[derive(Args, Debug, Clone, Copy)]
pub struct ProofTimeout {
    /// Time limit of each proof attempt in milliseconds (1 to 4294967295). An attempt that runs out counts as not proved; results say timed_out.
    #[arg(
        long,
        value_name = "MS",
        default_value_t = 5000,
        allow_negative_numbers = true,
        value_parser = kumosql_prover::deadline::parse_timeout_ms
    )]
    pub timeout_ms: u64,
}

impl ProofTimeout {
    fn limit(self) -> Option<Duration> {
        Some(Duration::from_millis(self.timeout_ms))
    }
}

// ---------------------------------------------------------------------------------- prove-tables

#[derive(Args, Debug)]
pub struct ProveTablesArgs {
    /// The first table (name, dataset.name or full name).
    pub left: String,
    /// The second table.
    pub right: String,
    /// The Dataform or SQL folder (or compiled graph JSON) both tables belong to.
    #[arg(long, value_name = "DIR")]
    pub project: PathBuf,
    /// Do not look for facts (NOT NULL, unique keys) taken from the queries when nothing is proven outright.
    #[arg(long)]
    pub no_conditional: bool,
    #[command(flatten)]
    pub timeout: ProofTimeout,
}

pub fn prove_tables(args: &ProveTablesArgs) -> Outcome {
    let pipeline = load_pipeline(&args.project, None)?;
    let options = kumosql_refactor::pipeline_equivalence::ProveModelsOptions {
        conditional: !args.no_conditional,
        timeout: args.timeout.limit(),
        ..Default::default()
    };
    let result = kumosql_refactor::pipeline_equivalence::prove_models(
        &pipeline,
        &args.left,
        &args.right,
        &options,
    )
    .map_err(fail)?;
    emit_json(&result.to_json(), None)?;
    Ok(match result.status.as_str() {
        "equivalent" => OK,
        "conditional" => GATE,
        _ => ERROR,
    })
}

// ---------------------------------------------------------------------------------- consolidate-tables

#[derive(Args, Debug)]
pub struct ConsolidateArgs {
    /// Dataform or SQL folder (read, never modified).
    pub project: PathBuf,
    /// The table that keeps existing and absorbs the others.
    pub target: String,
    /// Intermediate tables to fold into the target.
    #[arg(required = true, value_name = "TABLE")]
    pub tables: Vec<String>,
    /// Accept proofs that assume a LIMIT picks the same rows from a stored or a recomputed table.
    #[arg(long)]
    pub stable_selection: bool,
    #[command(flatten)]
    pub timeout: ProofTimeout,
}

pub fn consolidate(args: &ConsolidateArgs) -> Outcome {
    let pipeline = load_pipeline(&args.project, None)?;
    let options = kumosql_refactor::consolidate::ConsolidateOptions {
        schema: Some(kumosql_refactor::pipeline_equivalence::prover_schema(
            &pipeline,
        )),
        stable_selection: args.stable_selection,
        timeout: args.timeout.limit(),
    };
    match kumosql_refactor::consolidate::consolidate_tables(
        &pipeline,
        &args.tables,
        &args.target,
        &options,
    ) {
        Ok(result) => {
            emit_json(&result.to_json(), None)?;
            Ok(if result.proven() { OK } else { GATE })
        }
        Err(refused) => {
            emit_json(&refused.to_json(), None)?;
            Err(fail(refused.message))
        }
    }
}

// ---------------------------------------------------------------------------------- equivalence

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum EquivalenceStatus {
    Equal,
    Differs,
    Missing,
}

impl EquivalenceStatus {
    fn as_str(self) -> &'static str {
        match self {
            EquivalenceStatus::Equal => "equal",
            EquivalenceStatus::Differs => "differs",
            EquivalenceStatus::Missing => "missing",
        }
    }
}

#[derive(Args, Debug)]
pub struct EquivalenceArgs {
    #[command(subcommand)]
    pub command: EquivalenceCommand,
}

#[derive(Subcommand, Debug)]
pub enum EquivalenceCommand {
    /// Print the saved entries as JSON.
    List {
        /// Only entries of this status.
        #[arg(long, value_enum)]
        status: Option<EquivalenceStatus>,
        /// Only entries naming this table on either side (full name or its last parts).
        #[arg(long)]
        table: Option<String>,
        /// Only entries naming this column.
        #[arg(long)]
        column: Option<String>,
    },
    /// Save LEFT == RIGHT (whole tables, or LEFTCOL=RIGHTCOL column pairs); only `equal` entries ever enter a proof.
    Add {
        /// A table; - when only RIGHT exists (with --status missing).
        left: String,
        /// A table; - when only LEFT exists (with --status missing).
        right: String,
        /// Pairs written LEFTCOL=RIGHTCOL; LEFTCOL= or =RIGHTCOL for a missing column.
        columns: Vec<String>,
        /// The two tables hold the same rows (other columns keep their names).
        #[arg(long)]
        whole: bool,
        /// equal (proofs assume it), differs (known to differ) or missing (no counterpart).
        #[arg(long, value_enum, default_value = "equal")]
        status: EquivalenceStatus,
        /// The known-difference rule behind a differs or missing entry.
        #[arg(long, value_name = "RULE")]
        explanation: Option<String>,
        /// A query or a link that shows the entry holds.
        #[arg(long, value_name = "TEXT")]
        evidence: Option<String>,
        /// The date someone checked the entry (YYYY-MM-DD).
        #[arg(long, value_name = "YYYY-MM-DD")]
        verified_at: Option<String>,
    },
    /// Remove the entries for RIGHT (for a table with no counterpart, the table itself).
    Remove {
        /// The right table.
        right: String,
        /// Only the entries from this left table.
        #[arg(long)]
        left: Option<String>,
        /// Only entries of this status (default: every status).
        #[arg(long, value_enum)]
        status: Option<EquivalenceStatus>,
    },
    /// Propose column pairs between two sets of tables from what each column means; prints ranked candidates as JSON and never saves them (save one with equivalence add).
    Suggest {
        /// Dataform or SQL folder, or compiled graph JSON.
        #[arg(long, value_name = "DIR")]
        project: PathBuf,
        /// The left tables: names, datasets, folders, prefixes or globs, comma-separated or repeated.
        #[arg(long, value_name = "SPEC", required = true)]
        left: Vec<String>,
        /// The right tables, as --left.
        #[arg(long, value_name = "SPEC", required = true)]
        right: Vec<String>,
        /// Source schema JSON, as for pipeline-report.
        #[arg(long, value_name = "FILE")]
        source_schema: Option<PathBuf>,
        /// The most suggestions to print.
        #[arg(long, default_value_t = kumosql_analysis::crosswalk::DEFAULT_TOP, value_name = "N")]
        top: usize,
        /// The lowest score to print.
        #[arg(long, default_value_t = kumosql_analysis::crosswalk::DEFAULT_MIN_SCORE, value_name = "X")]
        min_score: f64,
    },
}

pub fn equivalence(args: &EquivalenceArgs) -> Outcome {
    use kumosql_refactor::pipeline_equivalence::{
        equivalence_add, equivalence_list, equivalence_remove, equivalence_suggest,
    };
    let dir = data_dir();
    match &args.command {
        EquivalenceCommand::List {
            status,
            table,
            column,
        } => {
            let entries = equivalence_list(
                &dir,
                status.map(EquivalenceStatus::as_str),
                table.as_deref(),
                column.as_deref(),
            )
            .map_err(fail)?;
            emit_json(&entries, None)?;
        }
        EquivalenceCommand::Add {
            left,
            right,
            columns,
            whole,
            status,
            explanation,
            evidence,
            verified_at,
        } => {
            let saved = equivalence_add(
                &dir,
                left,
                right,
                columns,
                *whole,
                status.as_str(),
                explanation.as_deref(),
                evidence.as_deref(),
                verified_at.as_deref(),
            )
            .map_err(fail)?;
            println!("saved {}", saved.label());
        }
        EquivalenceCommand::Suggest {
            project,
            left,
            right,
            source_schema,
            top,
            min_score,
        } => {
            let pipeline = load_pipeline(project, source_schema.as_deref())?;
            let result = equivalence_suggest(&pipeline, left, right, &dir, Some(*top), *min_score)
                .map_err(fail)?;
            emit_json(&result, None)?;
        }
        EquivalenceCommand::Remove {
            right,
            left,
            status,
        } => {
            let removed = equivalence_remove(
                &dir,
                right,
                left.as_deref(),
                status.map(EquivalenceStatus::as_str),
            )
            .map_err(fail)?;
            println!(
                "{}",
                if removed {
                    "removed"
                } else {
                    "nothing to remove"
                }
            );
        }
    }
    Ok(OK)
}

// ---------------------------------------------------------------------------------- refactor

#[derive(Args, Debug)]
pub struct RefactorArgs {
    /// Dataform or SQL folder (read only: suggestions are printed as JSON, the folder is never edited).
    pub project: PathBuf,
    /// A table that must keep existing and stay equivalent; repeatable.
    #[arg(long, value_name = "MODEL")]
    pub protect: Vec<String>,
    /// A model that may be dropped, merged, inlined or rewritten; repeatable.
    #[arg(long, value_name = "MODEL")]
    pub editable: Vec<String>,
    /// Protect every model of a saved scope; repeatable.
    #[arg(long, value_name = "SCOPE")]
    pub protect_scope: Vec<String>,
    /// Make every model of a saved scope editable; repeatable.
    #[arg(long, value_name = "SCOPE")]
    pub editable_scope: Vec<String>,
    /// Remember the protected/editable choices in KumoSQL's own data folder (never the project folder).
    #[arg(long)]
    pub save: bool,
    /// The most search states to explore.
    #[arg(long, default_value_t = 40)]
    pub max_states: usize,
    /// Stop the search after this many seconds.
    #[arg(long, default_value_t = 300.0)]
    pub max_seconds: f64,
}

pub fn refactor(args: &RefactorArgs) -> Outcome {
    use kumosql_refactor::{refactor, scopes};
    let ws = workspace();
    let lookup = scopes::saved_lookup(&ws);
    let given = !(args.protect.is_empty()
        && args.editable.is_empty()
        && args.protect_scope.is_empty()
        && args.editable_scope.is_empty());
    let classes = if given {
        let data = json!({
            "protected": {"models": args.protect, "scopes": args.protect_scope},
            "editable": {"models": args.editable, "scopes": args.editable_scope},
        });
        if args.save {
            refactor::save_classes(&ws, &data).map_err(fail)?
        } else {
            refactor::parse_classes(&data, &lookup).map_err(fail)?
        }
    } else {
        refactor::load_classes(&ws)
    };
    let pipeline = load_pipeline(&project_folder(&args.project)?, None)?;
    let cache = kumosql_refactor::scope_queries::ScopeQueries::new();
    let values = kumosql_refactor::scope_queries::QueryValues {
        cache: &cache,
        ws: &ws,
        executor: None,
    };
    let roles = refactor::classify(&pipeline, &classes, &lookup, &values);
    let options = refactor::SearchOptions {
        schema: Some(kumosql_refactor::pipeline_equivalence::prover_schema(
            &pipeline,
        )),
        max_states: args.max_states,
        max_seconds: args.max_seconds,
        cancelled: None,
        progress: progress(),
    };
    let result = refactor::search(&pipeline, &roles, &options);
    emit_json(&result.to_json(&pipeline), None)?;
    Ok(OK)
}

// ---------------------------------------------------------------------------------- minimize-tables

#[derive(Args, Debug)]
pub struct MinimizeArgs {
    /// JSON file with tables ({name: SQL}), protected ([names]) and optionally sources, dialect and incremental; - reads standard input.
    pub case: PathBuf,
    /// Stop the search after this many seconds.
    #[arg(long, default_value_t = 120.0)]
    pub max_seconds: f64,
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn minimize(args: &MinimizeArgs) -> Outcome {
    use kumosql_refactor::table_minimizer::{minimize_tables, MinimizeOptions};
    let case = read_json(&args.case, "case")?;
    let tables: Vec<(String, String)> = case
        .get("tables")
        .and_then(Value::as_object)
        .ok_or_else(|| fail("the case needs \"tables\": an object of name to SQL"))?
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
        .collect();
    if case.get("protected").and_then(Value::as_array).is_none() {
        return Err(fail("the case needs \"protected\": a list of table names"));
    }
    let protected = strings(case.get("protected"));
    let options = MinimizeOptions {
        sources: case
            .get("sources")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        dialect: case
            .get("dialect")
            .and_then(Value::as_str)
            .map(str::to_string),
        max_seconds: Some(args.max_seconds),
        incremental: strings(case.get("incremental")),
        progress: progress(),
        ..MinimizeOptions::default()
    };
    let result = minimize_tables(&tables, &protected, &options).map_err(|e| fail(e.0))?;
    emit_json(&result.to_json(), None)?;
    Ok(OK)
}

// ---------------------------------------------------------------------------------- reduce-project

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum TableType {
    View,
    Table,
}

#[derive(Args, Debug)]
pub struct ReduceArgs {
    /// Dataform project folder (or a folder of .sql files).
    pub project: PathBuf,
    /// An output to keep: name, dataset.name or file path; repeatable.
    #[arg(long, required = true)]
    pub keep: Vec<String>,
    /// Keep every assertion over needed tables, proved unchanged.
    #[arg(long)]
    pub keep_assertions: bool,
    /// Every surviving table must stay proved equal.
    #[arg(long)]
    pub strict: bool,
    /// Only delete what the kept outputs do not need.
    #[arg(long)]
    pub drop_only: bool,
    /// Never move repeated queries into a shared table.
    #[arg(long)]
    pub no_factor: bool,
    /// Type of a new shared table.
    #[arg(long, value_enum, default_value = "view")]
    pub table_type: TableType,
    /// Stop the search after this many seconds.
    #[arg(long, default_value_t = 300.0)]
    pub max_seconds: f64,
    #[command(flatten)]
    pub timeout: ProofTimeout,
    /// Write the unified diff here (- for standard output).
    #[arg(long, value_name = "FILE")]
    pub patch: Option<PathBuf>,
    /// The only option that edits the project folder: apply the patch, and only when the reduction verified.
    #[arg(long)]
    pub write: bool,
}

pub fn reduce(args: &ReduceArgs) -> Outcome {
    use kumosql_refactor::project_reduction::{reduce_project, ReduceOptions};
    let root = project_folder(&args.project)?;
    let options = ReduceOptions {
        keep_assertions: args.keep_assertions,
        strict: args.strict,
        rewrite: !args.drop_only,
        factor: !args.no_factor,
        new_table_type: match args.table_type {
            TableType::View => "view".into(),
            TableType::Table => "table".into(),
        },
        max_seconds: args.max_seconds,
        timeout: args.timeout.limit(),
        progress: progress(),
        ..ReduceOptions::default()
    };
    let result = reduce_project(&root, &args.keep, &options).map_err(|e| fail(e.0))?;
    match args.patch.as_deref() {
        Some(path) if path.as_os_str() == "-" => emit(&result.patch(), None)?,
        patch => {
            if let Some(path) = patch {
                emit(&result.patch(), Some(path))?;
            }
            let mut payload = result.to_json();
            if let Some(map) = payload.as_object_mut() {
                map.remove("diff");
            }
            emit_json(&payload, None)?;
        }
    }
    if args.write {
        if !result.verified {
            if result.timed_out {
                eprintln!(
                    "error: the reduction did not verify (a proof attempt reached the {} ms time limit); nothing was written",
                    args.timeout.timeout_ms
                );
            } else {
                eprintln!("error: the reduction did not verify; nothing was written");
            }
            return Ok(GATE);
        }
        result.apply(&root).map_err(|e| fail(e.0))?;
        eprintln!(
            "wrote {} file change{} to {}",
            result.files.len(),
            if result.files.len() == 1 { "" } else { "s" },
            root.display()
        );
    }
    Ok(if result.verified { OK } else { GATE })
}

// ---------------------------------------------------------------------------------- shared-model

#[derive(Args, Debug)]
pub struct SharedModelArgs {
    /// Dataform project folder (read only; --patch only saves a patch file for `git apply`).
    pub project: PathBuf,
    /// Id of the repeated CTE to extract (omit to list them).
    pub group: Option<String>,
    /// Name of the new model (default: the CTE name).
    #[arg(long)]
    pub name: Option<String>,
    /// Type of the new model.
    #[arg(long, value_enum, default_value = "view")]
    pub kind: TableType,
    /// Also write the patch to this file (apply it with git apply).
    #[arg(long, value_name = "FILE")]
    pub patch: Option<PathBuf>,
    /// Smallest SELECT subtree (in syntax nodes) that counts as a repeated CTE.
    #[arg(long, default_value_t = 12)]
    pub min_nodes: usize,
}

pub fn shared_model(args: &SharedModelArgs) -> Outcome {
    use kumosql_refactor::shared_models::{
        extract_shared_model, read_project_files, repeated_ctes, ExtractOptions, PROVEN,
        PROVEN_WITH_ASSUMPTIONS,
    };
    let root = project_folder(&args.project)?;
    let files = read_project_files(&root);
    if files.is_empty() {
        return Err(fail(format!("no Dataform files in {}", root.display())));
    }
    let pipeline = kumosql_pipeline::load_from_files(&files, None).or_fail("")?;
    let Some(group) = &args.group else {
        // extractable groups first, then the most copies, then the largest (as the UI lists them)
        let mut groups = repeated_ctes(&pipeline, &files, args.min_nodes);
        groups.sort_by(|a, b| {
            (!a.extractable())
                .cmp(&!b.extractable())
                .then(b.sites.len().cmp(&a.sites.len()))
                .then(b.node_count.cmp(&a.node_count))
        });
        let groups: Vec<Value> = groups.iter().map(|g| g.to_json()).collect();
        emit_json(&json!({ "groups": groups }), None)?;
        return Ok(OK);
    };
    let options = ExtractOptions {
        name: args.name.clone(),
        kind: Some(
            match args.kind {
                TableType::View => "view",
                TableType::Table => "table",
            }
            .into(),
        ),
        pipeline: Some(&pipeline),
        min_nodes: Some(args.min_nodes),
        ..ExtractOptions::default()
    };
    let patch = extract_shared_model(&files, group, &options).map_err(|e| fail(e.0))?;
    if let Some(path) = &args.patch {
        emit(&patch.diff, Some(path))?;
    }
    emit_json(&patch.to_json(), None)?;
    let verdict = patch.verdict();
    Ok(if verdict == PROVEN || verdict == PROVEN_WITH_ASSUMPTIONS {
        OK
    } else {
        GATE
    })
}
