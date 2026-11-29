//! `kumosql`: every KumoSQL-Rust tool behind one binary.
//!
//! Each subcommand is a thin layer over the library crates: it reads its inputs (a file, `-` for
//! standard input, or inline SQL), calls the real implementation and prints the result, with one
//! set of exit codes for all of them (see [`common`]), except `q run`, whose exit codes say which
//! class of failure stopped it ([`query_runner::EXIT_CODES`]). Nothing reaches BigQuery, Dataform
//! or GitHub unless a flag asks for it, and nothing edits a project folder except
//! `reduce-project --write`, `sqlx-config edit --apply`, `rename-asset --apply` and
//! `workbook patch --apply`.

mod assets;
mod common;
mod data;
mod pipeline;
mod project_tools;
mod query_runner;
mod refactor;
mod servers;
mod sql;
mod sqlsolver;
mod workflow;

use clap::{Parser, Subcommand};

const EXIT_CODES: &str = "\
Exit codes:
  0  success: proven, verified, unchanged, every row explained, the gate passed
  1  nothing matches (workbook find, assets questions), old names are left (rename-asset),
     or prove-sql-sqlsolver found no proof or optional runtime
  2  error (bad arguments, unreadable input, parse error) or not proven (disproven, counterexample, unknown)
  3  a check did not pass: release gate failed, rewrite or refactor unproven, conditional proof,
     unexplained differences, stale rules, not a key, a contradicted Malloy key, a refused patch,
     edit or rename, byte cap exceeded
  4  idempotence failed (rewrite-sql --check-idempotence)
`kumosql q run` has its own codes (0 ok, 1 other, 2 SQL, 3 auth, 4 network, 5 byte cap,
64 usage): see `kumosql q run --help`.

Nothing reaches BigQuery, Dataform or GitHub unless a flag asks for it (--project,
--planner-project, --fetch-schema, --git, --repo) or the command is a query run (q run uses
--project, else the billing project chosen in Settings). Nothing edits a project folder except
reduce-project --write, sqlx-config edit --apply, rename-asset --apply and workbook patch --apply.
Run `kumosql <COMMAND> --help` for a command's options; --help only prints text.";

#[derive(Parser, Debug)]
#[command(
    name = "kumosql",
    version,
    about = "Deterministic, test-verified BigQuery SQL and Dataform analysis: equivalence proofs, verified rewrites, lineage and change reports, refactors, profiling, reconciliation, one-query runs, BI workbooks, notebooks, an asset index, an MCP server and a local UI",
    after_help = EXIT_CODES,
    propagate_version = true,
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Lift BigQuery FROM/JOIN subqueries into CTEs (scripts and SQLX included).
    LiftSubqueries(sql::LiftArgs),
    /// Conservatively prove two BigQuery queries (or scripts, or SQLX files) equivalent: exit 0 proven, 2 not proven, 3 conditional.
    ProveSqlEquivalent(sql::ProveArgs),
    /// Prove two queries equivalent with the constraint-based prover and print JSON: exit 0 proven, 2 not proven, 3 conditional.
    ProveSqlSmt(sql::SmtArgs),
    /// Prove two queries equivalent with the constraint prover or the optional external SQLSolver (Java + sqlsolver.jar from KUMOSQL_SQLSOLVER_HOME): exit 0 proven, 1 not proven or unavailable, 2 invalid input.
    #[command(name = "prove-sql-sqlsolver")]
    ProveSqlSolver(sqlsolver::SqlSolverArgs),
    /// Apply registered rewrite rules and verify each output for equivalence: exit 0 proven, 2 rule failure, 3 unproven, 4 not idempotent.
    RewriteSql(sql::RewriteArgs),
    /// Analyse a whole Dataform or SQL pipeline (graph, lineage, dead columns, coverage), assess a change, or gate a release.
    PipelineReport(pipeline::PipelineArgs),
    /// Check BigQuery query planning and output schemas with a free dry run (needs --project; rows are never compared).
    DryRun(sql::DryRunArgs),
    /// Generate BigQuery SQL comparing every model's output before and after a refactor, and summarise its results.
    CompareOutputs(pipeline::CompareArgs),
    /// Open the local KumoSQL browser UI (127.0.0.1 only).
    Ui(servers::UiArgs),
    /// Manage saved scopes: named rules over models, job history and table profiles.
    Scopes(pipeline::ScopesArgs),
    /// Report behavior, cost and consumer changes between two project snapshots, as JSON.
    ChangeReport(pipeline::ChangeReportArgs),
    /// Render a change report as a review check (JSON) and a Markdown comment.
    CiCheck(pipeline::CiCheckArgs),
    /// Print the anonymized share of changed outputs with useful evidence.
    EvidenceSummary(sql::EvidenceArgs),
    /// List the Dataform workflow configurations (production schedules) of the repository linked to a git remote.
    WorkflowConfigs(workflow::WorkflowArgs),
    /// End-to-end smoke test of the local UI server over a fixture project (offline), or a repository you name.
    Smoke(servers::SmokeArgs),
    /// Check each Dataform incremental model against its full refresh under three change contracts, or advise which full-refresh tables could become incremental.
    IncrementalReport(pipeline::IncrementalArgs),
    /// Prove two models of a project return the same rows: exit 0 equivalent, 2 not proven, 3 conditional.
    ProveTables(refactor::ProveTablesArgs),
    /// Fold intermediate tables into a target and prove the target unchanged (a preview; nothing is written).
    ConsolidateTables(refactor::ConsolidateArgs),
    /// Saved column equivalences between tables, the crosswalk records (differs, missing) beside them, and suggested pairs.
    Equivalence(refactor::EquivalenceArgs),
    /// Search proved-safe refactors of a project (read only: prints suggestions as JSON).
    Refactor(refactor::RefactorArgs),
    /// Find the lowest-complexity set of tables that keeps every protected table, with proofs (read only).
    MinimizeTables(refactor::MinimizeArgs),
    /// Reduce a project to what its kept outputs need, as a proved patch (preview unless --write).
    ReduceProject(refactor::ReduceArgs),
    /// List CTEs repeated across models, or the proved patch that moves one into a shared model.
    SharedModel(refactor::SharedModelArgs),
    /// Profile a table (local file offline, or BigQuery with --project) and save the profile for agents.
    ProfileTable(data::ProfileArgs),
    /// Serve saved data profiles as read-only MCP resources over stdio.
    ProfileMcp(servers::ProfileMcpArgs),
    /// Answer questions about a project over stdio as a read-only MCP server (24 tools, bounded answers).
    Mcp(servers::McpArgs),
    /// Compare two tables joined on a key in one read-only query: exit 0 all rows match or are explained, 3 some are not.
    Reconcile(data::ReconcileArgs),
    /// Known-difference rules for reconcile: list them, or check them against current data.
    Rules(data::RulesArgs),
    /// Run a GoogleSQL query on local tables with the pure-Rust evaluator.
    Eval(sql::EvalArgs),
    /// Run one read-only query from a file or stdin the same way in every shell: one ASCII JSON summary line, the result in a file.
    #[command(name = "q", alias = "query")]
    Q(query_runner::QArgs),
    /// Tableau workbooks (.twb, .twbx) as compact text, questions about fields and tables, and patches checked by parsing again.
    Workbook(assets::WorkbookArgs),
    /// A Jupyter notebook (.ipynb) as a compact timeline of cells, outputs and errors, under a hard size cap.
    Notebook(assets::NotebookArgs),
    /// The local asset index: who writes and reads each table, how fresh it is, who owns it, where a column is defined and where a name is used.
    Assets(assets::AssetsArgs),
    /// Rename tables in code, docs, YAML, Markdown, notebooks and workbooks from the asset index: plan (default), apply, check.
    RenameAsset(assets::RenameArgs),
    /// Read and edit the config {} blocks of a Dataform project's .sqlx files, keeping every byte an edit does not change.
    SqlxConfig(project_tools::SqlxConfigArgs),
    /// Check a Malloy model's keys, joins and columns against the project's grain and saved profiles: exit 3 when something is contradicted.
    CheckMalloy(project_tools::CheckMalloyArgs),
    /// List business terms (column names) that models, or Malloy measures of the same name, define differently (offline, read only).
    DefinitionConflicts(project_tools::DefinitionConflictsArgs),
    /// Is this a key? Duplicate groups, NULLs per key column and a join's fan-out in one read-only query: exit 0 a key, 3 not.
    KeyCheck(data::KeyCheckArgs),
}

fn run(command: &Command) -> common::Outcome {
    match command {
        Command::LiftSubqueries(a) => sql::lift(a),
        Command::ProveSqlEquivalent(a) => sql::prove(a),
        Command::ProveSqlSmt(a) => sql::smt(a),
        Command::ProveSqlSolver(a) => sqlsolver::prove_sql_sqlsolver(a),
        Command::RewriteSql(a) => sql::rewrite(a),
        Command::PipelineReport(a) => pipeline::pipeline_report(a),
        Command::DryRun(a) => sql::dry_run(a),
        Command::CompareOutputs(a) => pipeline::compare_outputs(a),
        Command::Ui(a) => servers::ui(a),
        Command::Scopes(a) => pipeline::scopes(a),
        Command::ChangeReport(a) => pipeline::change_report(a),
        Command::CiCheck(a) => pipeline::ci_check(a),
        Command::EvidenceSummary(a) => sql::evidence(a),
        Command::WorkflowConfigs(a) => workflow::workflow_configs(a),
        Command::Smoke(a) => servers::smoke(a),
        Command::IncrementalReport(a) => pipeline::incremental_report(a),
        Command::ProveTables(a) => refactor::prove_tables(a),
        Command::ConsolidateTables(a) => refactor::consolidate(a),
        Command::Equivalence(a) => refactor::equivalence(a),
        Command::Refactor(a) => refactor::refactor(a),
        Command::MinimizeTables(a) => refactor::minimize(a),
        Command::ReduceProject(a) => refactor::reduce(a),
        Command::SharedModel(a) => refactor::shared_model(a),
        Command::ProfileTable(a) => data::profile_table(a),
        Command::ProfileMcp(a) => servers::profile_mcp(a),
        Command::Mcp(a) => servers::mcp(a),
        Command::Reconcile(a) => data::reconcile_cmd(a),
        Command::Rules(a) => data::rules(a),
        Command::Eval(a) => sql::eval(a),
        // prints its own summary line, on failure too
        Command::Q(a) => Ok(query_runner::q(a)),
        Command::Workbook(a) => assets::workbook(a),
        Command::Notebook(a) => assets::notebook(a),
        Command::Assets(a) => assets::assets(a),
        Command::RenameAsset(a) => assets::rename_asset(a),
        Command::SqlxConfig(a) => project_tools::sqlx_config_cmd(a),
        Command::CheckMalloy(a) => project_tools::check_malloy(a),
        Command::DefinitionConflicts(a) => project_tools::definition_conflicts(a),
        Command::KeyCheck(a) => data::key_check_cmd(a),
    }
}

/// Whether the command line is `kumosql q ...` / `kumosql query ...`, whose parse errors are
/// reported as the one-line JSON summary with exit 64 like every other `q run` failure.
fn is_query_run(args: &[std::ffi::OsString]) -> bool {
    args.get(1)
        .and_then(|a| a.to_str())
        .is_some_and(|a| a == "q" || a == "query")
}

fn main() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(e) => {
            use clap::error::ErrorKind;
            if is_query_run(&args) {
                let text = match e.kind() {
                    ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => e.exit(),
                    // stdout stays one summary line, even for a bare `kumosql q`
                    ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                        "a command is required: kumosql q run FILE|- (see kumosql q run --help)"
                            .to_string()
                    }
                    _ => e.render().to_string(),
                };
                std::process::exit(i32::from(query_runner::usage_failure(&text)));
            }
            e.exit();
        }
    };
    let code = match run(&cli.command) {
        Ok(code) => code,
        Err(failure) => {
            eprintln!("error: {}", failure.message);
            failure.code
        }
    };
    std::process::exit(i32::from(code));
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::CommandFactory;

    #[test]
    fn the_command_tree_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn every_subcommand_is_wired() {
        let names: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        assert_eq!(names.len(), 38, "{names:?}");
        for expected in [
            "lift-subqueries",
            "prove-sql-equivalent",
            "prove-sql-smt",
            "prove-sql-sqlsolver",
            "rewrite-sql",
            "pipeline-report",
            "dry-run",
            "compare-outputs",
            "ui",
            "scopes",
            "change-report",
            "ci-check",
            "evidence-summary",
            "workflow-configs",
            "smoke",
            "incremental-report",
            "prove-tables",
            "consolidate-tables",
            "equivalence",
            "refactor",
            "minimize-tables",
            "reduce-project",
            "shared-model",
            "profile-table",
            "profile-mcp",
            "mcp",
            "reconcile",
            "rules",
            "eval",
            "q",
            "workbook",
            "notebook",
            "assets",
            "rename-asset",
            "sqlx-config",
            "check-malloy",
            "definition-conflicts",
            "key-check",
        ] {
            assert!(names.iter().any(|n| n == expected), "missing {expected}");
        }
        let q = Cli::command();
        let q = q.find_subcommand("q").expect("q");
        assert!(q.get_all_aliases().any(|a| a == "query"));
    }

    /// Every command's --help prints on a cp1252 console: plain ASCII only.
    #[test]
    fn every_help_text_is_ascii() {
        fn visit(command: &mut clap::Command, path: &str, bad: &mut Vec<String>) {
            let help = command.render_long_help().to_string();
            if let Some(c) = help.chars().find(|c| !c.is_ascii()) {
                bad.push(format!("{path}: {c:?}"));
            }
            let names: Vec<String> = command
                .get_subcommands()
                .map(|s| s.get_name().to_string())
                .collect();
            for name in names {
                let sub = command.find_subcommand_mut(&name).expect("subcommand");
                visit(sub, &format!("{path} {name}"), bad);
            }
        }
        let mut root = Cli::command();
        root.build();
        let mut bad = Vec::new();
        visit(&mut root, "kumosql", &mut bad);
        assert!(bad.is_empty(), "non-ASCII help: {bad:?}");
    }
}
