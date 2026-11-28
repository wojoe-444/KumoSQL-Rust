//! `kumosql`: every KumoSQL-Rust tool behind one binary.
//!
//! Each subcommand is a thin layer over the library crates: it reads its inputs (a file, `-` for
//! standard input, or inline SQL), calls the real implementation and prints the result, with one
//! set of exit codes for all of them (see [`common`]). Nothing reaches BigQuery, Dataform or
//! GitHub unless a flag asks for it, and nothing edits a project folder except
//! `reduce-project --write`.

mod common;
mod data;
mod pipeline;
mod refactor;
mod servers;
mod sql;
mod workflow;

use clap::{Parser, Subcommand};

const EXIT_CODES: &str = "\
Exit codes:
  0  success: proven, verified, unchanged, every row explained, the gate passed
  2  error (bad arguments, unreadable input, parse error) or not proven (disproven, counterexample, unknown)
  3  a check did not pass: release gate failed, rewrite or refactor unproven, conditional proof,
     unexplained differences, stale rules, byte cap exceeded
  4  idempotence failed (rewrite-sql --check-idempotence)

Nothing reaches BigQuery, Dataform or GitHub unless a flag asks for it (--project,
--planner-project, --git, --repo), and nothing edits a project folder except reduce-project --write.
Run `kumosql <COMMAND> --help` for a command's options; --help only prints text.";

#[derive(Parser, Debug)]
#[command(
    name = "kumosql",
    version,
    about = "Deterministic, test-verified BigQuery SQL and Dataform analysis: equivalence proofs, verified rewrites, lineage and change reports, refactors, profiling, reconciliation, an MCP server and a local UI",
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
    /// Check each Dataform incremental model against its full refresh under three change contracts.
    IncrementalReport(pipeline::IncrementalArgs),
    /// Prove two models of a project return the same rows: exit 0 equivalent, 2 not proven, 3 conditional.
    ProveTables(refactor::ProveTablesArgs),
    /// Fold intermediate tables into a target and prove the target unchanged (a preview; nothing is written).
    ConsolidateTables(refactor::ConsolidateArgs),
    /// Saved column equivalences between tables, and the crosswalk records (differs, missing) beside them.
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
    /// Answer questions about a project over stdio as a read-only MCP server (bounded answers).
    Mcp(servers::McpArgs),
    /// Compare two tables joined on a key in one read-only query: exit 0 all rows match or are explained, 3 some are not.
    Reconcile(data::ReconcileArgs),
    /// Known-difference rules for reconcile: list them, or check them against current data.
    Rules(data::RulesArgs),
    /// Run a GoogleSQL query on local tables with the pure-Rust evaluator.
    Eval(sql::EvalArgs),
}

fn run(command: &Command) -> common::Outcome {
    match command {
        Command::LiftSubqueries(a) => sql::lift(a),
        Command::ProveSqlEquivalent(a) => sql::prove(a),
        Command::ProveSqlSmt(a) => sql::smt(a),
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
    }
}

fn main() {
    let cli = Cli::parse();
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
        assert_eq!(names.len(), 28, "{names:?}");
        for expected in [
            "lift-subqueries",
            "prove-sql-equivalent",
            "prove-sql-smt",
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
        ] {
            assert!(names.iter().any(|n| n == expected), "missing {expected}");
        }
    }
}
