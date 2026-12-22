//! `kumosql capabilities`: what this build can do, generated from the command registry.
//!
//! The list of commands is [`Command::ALL`]. Every command has exactly one [`entry`], a
//! match with no wildcard arm, so adding a [`Command`] without describing it does not compile.
//! `docs/command-map.md` repeats the same table and a test keeps the two equal.
//!
//! The document is stable across patch releases: a patch release never removes or renames a
//! command, an input format id, or a field, and the `commands` list changes only with a new
//! command. Only `kumosql_version` changes between two builds of the same feature set.

use serde::Serialize;

use crate::{Command, Envelope};

/// An input format id and what it accepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InputFormat {
    pub id: &'static str,
    pub description: &'static str,
}

/// The input formats a command can read, by [`InputFormat::id`].
pub const INPUT_FORMATS: [InputFormat; 48] = [
    InputFormat {
        id: "sql",
        description: "SQL or SQLX text, a local file, or - for stdin",
    },
    InputFormat {
        id: "dataform-project",
        description: "A Dataform project folder of SQLX, SQL and JavaScript files",
    },
    InputFormat {
        id: "malloy-dir",
        description: "A folder of .malloy files",
    },
    InputFormat {
        id: "malloy-text",
        description: "Malloy source text passed inline or on stdin",
    },
    InputFormat {
        id: "table-schema",
        description: "Table schemas as CREATE TABLE DDL, JSON or YAML table metadata (field lists or column maps keyed by column name), or INFORMATION_SCHEMA.COLUMNS rows (CSV, JSON, JSON lines); a table may carry column_source (declared, snapshot, inferred_from_usage)",
    },
    InputFormat {
        id: "contracts",
        description: "A contract manifest (JSON or YAML) or a saved kumosql/facts/v1 report",
    },
    InputFormat {
        id: "documented-keys",
        description: "Markdown files with YAML front matter, or YAML files, holding a keys mapping of table names to key columns, or a folder of them",
    },
    InputFormat {
        id: "proof-record",
        description: "A kumosql/proof-record/v1 file written by prove --record",
    },
    InputFormat {
        id: "proof-certificate",
        description: "A certificate of one rewrite (JSON) written by certificate --save",
    },
    InputFormat {
        id: "request-json",
        description: "One versioned kumosql/<command>-request/v1 JSON document",
    },
    InputFormat {
        id: "profiles-json",
        description: "Saved data profiles (one profile, a list, or {\"profiles\": [...]})",
    },
    InputFormat {
        id: "compiled-graph-json",
        description: "The JSON printed by dataform compile --json",
    },
    InputFormat {
        id: "job-history",
        description: "A job history export (JSON, JSON lines or CSV), a job manifest, or a folder of them",
    },
    InputFormat {
        id: "job-lineage-table",
        description: "A staged table of what jobs read, one row per job, referenced table and column (CSV or JSON lines; Parquet is not read), with a configurable column mapping for job id, table, column, user, time and destination",
    },
    InputFormat {
        id: "usage-table",
        description: "A table usage file (CSV or JSON); also read as a usage-export",
    },
    InputFormat {
        id: "usage-export",
        description: "Readers outside the project: a kumosql/usage/v1 document, rows of consumer, consumer_type, table, columns, last_seen and frequency (CSV, JSON or JSON lines), an INFORMATION_SCHEMA.JOBS export, a kumosql assets report, or a Tableau workbook or notebook",
    },
    InputFormat {
        id: "suppressions-file",
        description: "A file of finding suppressions (YAML or JSON), each by fingerprint, model pair or glob with a reason and an optional expiry date",
    },
    InputFormat {
        id: "tableau-workbook",
        description: "A Tableau .twb or .twbx workbook, or a JSON column list",
    },
    InputFormat {
        id: "notebook",
        description: "A Jupyter notebook, or a folder of them",
    },
    InputFormat {
        id: "malloy-run-file",
        description: "A .malloy file holding run: statements",
    },
    InputFormat {
        id: "json-input",
        description: "Command-specific JSON from a file, an inline argument or stdin (tables, keys, workloads, statistics, thresholds, bindings, schema snapshots)",
    },
    InputFormat {
        id: "git-revision",
        description: "A git revision of a local repository (a branch, tag, commit id or origin/main), read read-only from the object store in place of a project folder",
    },
    InputFormat {
        id: "known-differences",
        description: "A YAML or JSON file of accepted differences between an old and a new model (id, models, columns, predicate, expected size, reason, owner)",
    },
    InputFormat {
        id: "cost-stats",
        description: "A table statistics export for cost estimates: bq show --format=json output, INFORMATION_SCHEMA TABLE_STORAGE, TABLES or PARTITIONS rows, or key profiles with approx_count_distinct (CSV, a JSON array or JSON lines)",
    },
    InputFormat {
        id: "dry-run-bytes",
        description: "A file mapping an action key or a query hash to the bytes a dry run reported (CSV, JSON rows or a JSON object)",
    },
    InputFormat {
        id: "output-spec",
        description: "An output spec (YAML or JSON, kumosql/output-spec/v1): the outputs a report needs, each a Malloy source with group-by paths, row filters and measures, or merged families; or, flat, a product's conformed dimensions and measures inheriting their row family, dimensions and roles from their source (spec_defaults or a semantic.yaml catalog); read over a Malloy model folder",
    },
    InputFormat {
        id: "reduction-plan",
        description: "A kumosql/plan/v1 JSON file: the outputs to keep and an ordered list of steps (reduce, extract_shared_model, edit, apply_cube_plan, replace_stand_in) to apply in memory (schema: kumosql schema apply-plan, $defs.plan)",
    },
    InputFormat {
        id: "openmetadata-entities",
        description: "OpenMetadata entity documents (JSON or YAML): one entity, a list, an API list response, a kumosql OpenMetadata export bundle, or a folder of them; read locally, never fetched",
    },
    InputFormat {
        id: "stand-in-contracts",
        description: "kumosql/stand-in/v1 contracts (YAML or JSON, one per file) or header-less equivalence files (version: 1 and a contracts list), as files or folders: a stand-in table, its canonical table, keys and mapped columns (names or expressions), with optional scopes, grouping, pivot or a stand-in function",
    },
    InputFormat {
        id: "fd-contracts",
        description: "kumosql/fd-contract/v1 contracts (YAML or JSON) or header-less functional dependency specs, as files or folders",
    },
    InputFormat {
        id: "boundary-file",
        description: "A YAML or JSON file naming the producers and consumers outside the repository, with the local files that hold their SQL, Malloy or other text (paths relative to the file)",
    },
    InputFormat {
        id: "crosswalk",
        description: "The saved crosswalk: equivalences.json (equal) and crosswalk.json (differs, missing) in the KumoSQL data folder or the folder given with --data-dir",
    },
    InputFormat {
        id: "data-file",
        description: "Rows in a local file: CSV or TSV with a header line, a JSON array of objects, or JSON lines (at most 256 MB)",
    },
    InputFormat {
        id: "duckdb-database",
        description: "A local DuckDB database file, read by the DuckDB program the user installed",
    },
    InputFormat {
        id: "asset-index",
        description: "A saved asset index (kumosql asset-index add): one local JSON file of who reads, writes, defines and names each table",
    },
    InputFormat {
        id: "report-dependencies",
        description: "Tables that reports read, declared in version 1 JSON",
    },
    InputFormat {
        id: "rename-plan",
        description: "A rename plan saved with kumosql rename-asset --output, or OLD NEW pairs (text, YAML or JSON)",
    },
    InputFormat {
        id: "semantic-catalog",
        description: "A semantic catalog (kumosql/catalog/v1, YAML or JSON): domains, glossaries, data products, metrics and annotations",
    },
    InputFormat {
        id: "sqlx-config-plan",
        description: "A plan saved with kumosql sqlx-config edit --output (JSON)",
    },
    InputFormat {
        id: "dataform-schedules",
        description: "Workflow or release configurations as the Dataform API lists them (workflowConfigs, releaseConfigs), or the same lists in YAML or JSON",
    },
    InputFormat {
        id: "table-sizes",
        description: "The size of each table: a JSON object of table names, each with rows and optionally bytes, bytes by column (columns) and column types (types)",
    },
    InputFormat {
        id: "conventions-file",
        description: "A YAML file of rules for new models: name prefix and pattern, required tags, description and schema",
    },
    InputFormat {
        id: "sql-definitions",
        description: "CREATE VIEW, FUNCTION and PROCEDURE statements (.sql files or folders), or an INFORMATION_SCHEMA.VIEWS or ROUTINES export (JSON, JSON lines or CSV)",
    },
    InputFormat {
        id: "column-docs",
        description: "Column documentation kept outside the project: folders of Markdown pages with a table of columns, or a JSON or YAML object of table.column names with their attributes",
    },
    InputFormat {
        id: "file-columns",
        description: "The columns of loaded files: a JSON object of file URIs, each with a list of columns",
    },
    InputFormat {
        id: "change-log",
        description: "Deployed changes (JSON or JSON lines): id, deployed_at, nodes and optionally title, kind, reverted_at and predicted_saving",
    },
    InputFormat {
        id: "overlap-runs",
        description: "Recorded runs of a period overlap check (JSON): check, result, snapshot and observed_at",
    },
    InputFormat {
        id: "reconcile-rules",
        description: "Named known-difference rules (YAML or JSON): each a name, a predicate over the joined rows l and r, the date it was verified, and optionally how many rows it explained",
    },
];

/// One command of the registry.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// What follows `kumosql` on the command line, without arguments.
    invocation: &'static str,
    /// The `kumosql_api` function that runs it.
    api_function: &'static str,
    /// The library module or crate holding the analysis the function wraps.
    library_module: &'static str,
    /// Input format ids, from [`INPUT_FORMATS`].
    inputs: &'static [&'static str],
}

const fn e(
    invocation: &'static str,
    api_function: &'static str,
    library_module: &'static str,
    inputs: &'static [&'static str],
) -> Entry {
    Entry {
        invocation,
        api_function,
        library_module,
        inputs,
    }
}

/// The registry row of `command`. [`Command::Error`] has no command line and returns `None`.
fn entry(command: Command) -> Option<Entry> {
    Some(match command {
        Command::Actions => e(
            "actions",
            "actions",
            "kumosql_pipeline::actions",
            &["dataform-project", "compiled-graph-json", "table-schema"],
        ),
        Command::Malloy => e(
            "malloy",
            "malloy",
            "kumosql_pipeline::malloy_model",
            &["malloy-dir", "malloy-text", "table-schema"],
        ),
        Command::MalloyResolve => e(
            "malloy resolve",
            "malloy_resolve",
            "kumosql_pipeline::malloy_model",
            &["malloy-dir", "malloy-text", "table-schema"],
        ),
        Command::CheckMalloy => e(
            "check-malloy",
            "check_malloy",
            "kumosql_pipeline::malloy_check",
            &[
                "malloy-dir",
                "malloy-run-file",
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "column-docs",
                "profiles-json",
            ],
        ),
        Command::Transforms => e(
            "transforms",
            "transforms",
            "kumosql_pipeline::transforms",
            &["dataform-project", "compiled-graph-json", "table-schema"],
        ),
        Command::Untangle => e(
            "untangle",
            "untangle",
            "kumosql_analysis::untangle",
            &[
                "dataform-project",
                "git-revision",
                "compiled-graph-json",
                "usage-table",
                "usage-export",
                "suppressions-file",
                "table-schema",
                "cost-stats",
                "dry-run-bytes",
            ],
        ),
        Command::Serve => e(
            "serve",
            "serve",
            "kumosql_analysis::malloy_serving",
            &[
                "malloy-run-file",
                "malloy-text",
                "dataform-project",
                "compiled-graph-json",
                "sql",
                "table-schema",
            ],
        ),
        Command::Containment => e(
            "containment",
            "containment",
            "kumosql_analysis::value_containment",
            &["profiles-json", "json-input", "table-schema"],
        ),
        Command::ToSqlx => e(
            "to-sqlx",
            "to_sqlx",
            "kumosql_pipeline::to_sqlx",
            &[
                "sql",
                "dataform-project",
                "compiled-graph-json",
                "documented-keys",
                "conventions-file",
            ],
        ),
        Command::Fix => e(
            "fix",
            "fix_sql",
            "kumosql_rewrite",
            &["sql", "dataform-project", "table-schema", "json-input"],
        ),
        Command::Format => e(
            "format",
            "format_sql",
            "kumosql_sql::formatting",
            &["sql", "dataform-project"],
        ),
        Command::Rewrite => e(
            "rewrite",
            "rewrite_with",
            "kumosql_rewrite",
            &[
                "sql",
                "table-schema",
                "contracts",
                "json-input",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::Prove => e(
            "prove",
            "prove_with_contracts",
            "kumosql_prover",
            &[
                "sql",
                "contracts",
                "table-schema",
                "json-input",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::Check => e(
            "check",
            "check_query",
            "kumosql_types",
            &[
                "sql",
                "table-schema",
                "json-input",
                "contracts",
                "sql-definitions",
                "dataform-project",
                "compiled-graph-json",
                "column-docs",
                "malloy-dir",
                "profiles-json",
            ],
        ),
        Command::Lineage => e(
            "lineage",
            "lineage",
            "kumosql_pipeline::lineage",
            &[
                "sql",
                "dataform-project",
                "compiled-graph-json",
                "job-history",
                "sql-definitions",
                "table-schema",
            ],
        ),
        Command::QueryContainment => e(
            "query-containment",
            "query_containment",
            "kumosql_prover",
            &[
                "sql",
                "contracts",
                "table-schema",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::Assets => e(
            "assets",
            "scan_assets",
            "kumosql_assets::asset_index",
            &["tableau-workbook", "notebook"],
        ),
        Command::ChangeReport => e(
            "change-report",
            "change_report",
            "kumosql_refactor::change_report",
            &[
                "dataform-project",
                "git-revision",
                "compiled-graph-json",
                "table-schema",
                "cost-stats",
                "dry-run-bytes",
                "json-input",
                "usage-export",
                "sql-definitions",
            ],
        ),
        Command::McpTools => e("mcp tools", "mcp_tools", "kumosql_mcp::tools", &[]),
        Command::McpCall => e(
            "mcp call",
            "mcp_call",
            "kumosql_mcp::tools",
            &[
                "dataform-project",
                "json-input",
                "table-schema",
                "malloy-dir",
                "output-spec",
                "stand-in-contracts",
                "fd-contracts",
                "semantic-catalog",
                "compiled-graph-json",
                "job-history",
                "boundary-file",
                "asset-index",
                "reconcile-rules",
                "crosswalk",
                "profiles-json",
                "sql-definitions",
                "column-docs",
                "contracts",
            ],
        ),
        Command::Facts => e(
            "facts",
            "facts",
            "kumosql_analysis::assertion_facts",
            &["dataform-project", "compiled-graph-json", "table-schema"],
        ),
        Command::Checks => e(
            "checks",
            "checks",
            "kumosql_checks",
            &["contracts", "table-schema"],
        ),
        Command::BusinessChecks => e(
            "business-checks",
            "business_checks",
            "kumosql_checks",
            &["request-json"],
        ),
        Command::CubePlan => e(
            "cube-plan",
            "cube_plan_with_contracts",
            "kumosql_analysis::cube_plan",
            &[
                "request-json",
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "contracts",
                "cost-stats",
                "dry-run-bytes",
                "malloy-dir",
                "output-spec",
                "conventions-file",
            ],
        ),
        Command::SemanticParity => e(
            "semantic-parity",
            "semantic_parity",
            "kumosql_analysis::semantic_parity",
            &[
                "sql",
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "json-input",
                "tableau-workbook",
                "contracts",
                "known-differences",
            ],
        ),
        Command::SqlComplexity => e(
            "sql-complexity",
            "sql_complexity",
            "kumosql_sql::formatting",
            &["sql"],
        ),
        Command::SqlValidate => e(
            "sql-validate",
            "sql_validate",
            "kumosql_sql::validation",
            &["sql"],
        ),
        Command::SqlScript => e("sql-script", "sql_script", "kumosql_sql::scripts", &["sql"]),
        Command::TranslateDuckdb => e(
            "translate-duckdb",
            "translate_duckdb",
            "kumosql_duckdb::translate",
            &["sql", "json-input"],
        ),
        Command::Eval => e(
            "eval",
            "eval_sql",
            "kumosql_eval",
            &["sql", "json-input", "data-file"],
        ),
        Command::FactsPropagate => e(
            "facts-propagate",
            "facts_propagate",
            "kumosql_pipeline::fact_propagation",
            &[
                "dataform-project",
                "compiled-graph-json",
                "contracts",
                "table-schema",
            ],
        ),
        Command::ContractsAdmit => e(
            "contracts-admit",
            "contracts_admit",
            "kumosql_contracts",
            &["contracts", "table-schema"],
        ),
        Command::SimplifyFd => e(
            "simplify-fd",
            "simplify_fd",
            "kumosql_prover::fd_rewrite",
            &[
                "sql",
                "json-input",
                "contracts",
                "table-schema",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::Ties => e(
            "ties",
            "ties",
            "kumosql_prover::tie_determinism",
            &[
                "sql",
                "json-input",
                "contracts",
                "table-schema",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::PipelineGraph => e(
            "pipeline-graph",
            "pipeline_graph",
            "kumosql_pipeline::graph",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
            ],
        ),
        Command::Impact => e(
            "impact",
            "impact",
            "kumosql_pipeline::impact",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
                "job-history",
                "sql-definitions",
                "report-dependencies",
            ],
        ),
        Command::SchemaChange => e(
            "schema-change",
            "schema_change",
            "kumosql_pipeline::schema_change",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql-definitions",
            ],
        ),
        Command::ProjectChecks => e(
            "project-checks",
            "project_checks",
            "kumosql_pipeline::project_checks",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "column-docs",
                "malloy-dir",
                "profiles-json",
            ],
        ),
        Command::ColumnDocs => e(
            "column-docs",
            "column_docs",
            "kumosql_pipeline::column_docs",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "column-docs",
            ],
        ),
        Command::Coverage => e(
            "coverage",
            "coverage",
            "kumosql_pipeline::coverage",
            &[
                "dataform-project",
                "compiled-graph-json",
                "json-input",
                "table-schema",
                "job-history",
            ],
        ),
        Command::WarehouseLineage => e(
            "warehouse-lineage",
            "warehouse_lineage",
            "kumosql_pipeline::lineage_table",
            &[
                "job-history",
                "sql-definitions",
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
            ],
        ),
        Command::TableProfile => e(
            "table-profile",
            "table_profile",
            "kumosql_pipeline::table_profile",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql",
                "table-sizes",
            ],
        ),
        Command::Duplicates => e(
            "duplicates",
            "duplicates",
            "kumosql_analysis::duplicates",
            &["dataform-project", "compiled-graph-json", "table-schema"],
        ),
        Command::Overlap => e(
            "overlap",
            "overlap",
            "kumosql_analysis::overlap",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql",
                "table-sizes",
            ],
        ),
        Command::Rollups => e(
            "rollups",
            "rollups",
            "kumosql_analysis::rollups",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql",
                "table-sizes",
            ],
        ),
        Command::ModelReuse => e(
            "model-reuse",
            "model_reuse",
            "kumosql_analysis::model_reuse",
            &["sql", "table-schema", "contracts"],
        ),
        Command::ViewCandidates => e(
            "view-candidates",
            "view_candidates",
            "kumosql_analysis::view_candidates",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "json-input",
            ],
        ),
        Command::ReconcileSql => e(
            "reconcile-sql",
            "reconcile_sql",
            "kumosql_analysis::reconcile",
            &["sql", "table-schema", "known-differences"],
        ),
        Command::FingerprintSql => e(
            "fingerprint-sql",
            "fingerprint_sql",
            "kumosql_analysis::fingerprint",
            &["dataform-project", "compiled-graph-json", "table-schema"],
        ),
        Command::KeyCheckSql => e(
            "key-check-sql",
            "key_check_sql",
            "kumosql_analysis::key_check",
            &["sql", "table-schema"],
        ),
        Command::InferSchema => e(
            "infer-schema",
            "infer_schema",
            "kumosql_pipeline::schema_infer",
            &["dataform-project", "compiled-graph-json", "table-schema"],
        ),
        Command::JoinOrder => e(
            "join-order",
            "join_order",
            "kumosql_analysis::joinorder",
            &["sql", "json-input", "data-file"],
        ),
        Command::Incremental => e(
            "incremental",
            "incremental",
            "kumosql_analysis::incremental",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql",
            ],
        ),
        Command::CiCheck => e(
            "ci-check",
            "ci_check_report",
            "kumosql_refactor::ci_check",
            &[
                "dataform-project",
                "git-revision",
                "compiled-graph-json",
                "usage-export",
                "table-schema",
                "cost-stats",
                "dry-run-bytes",
                "json-input",
                "sql-definitions",
            ],
        ),
        Command::Consolidate => e(
            "consolidate",
            "consolidate",
            "kumosql_refactor::consolidate",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
                "contracts",
            ],
        ),
        Command::ProveModels => e(
            "prove-models",
            "prove_models",
            "kumosql_refactor::pipeline_equivalence",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "contracts",
                "crosswalk",
                "sql-definitions",
            ],
        ),
        Command::SharedModels => e(
            "shared-models",
            "shared_models",
            "kumosql_refactor::shared_models",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "conventions-file",
                "dataform-schedules",
            ],
        ),
        Command::Minimize => e(
            "minimize",
            "minimize",
            "kumosql_refactor::table_minimizer",
            &[
                "json-input",
                "table-schema",
                "compiled-graph-json",
                "cost-stats",
                "dry-run-bytes",
            ],
        ),
        Command::Reduce => e(
            "reduce",
            "reduce",
            "kumosql_refactor::project_reduction",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
                "contracts",
                "stand-in-contracts",
                "cost-stats",
                "dry-run-bytes",
            ],
        ),
        Command::Advisor => e(
            "advisor",
            "advisor",
            "kumosql_refactor::advisor",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
                "json-input",
                "table-sizes",
                "dataform-schedules",
            ],
        ),
        Command::MetricDefinition => e(
            "metric-definition",
            "metric_definition",
            "kumosql_analysis::metrics",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql-definitions",
            ],
        ),
        Command::MetricDiff => e(
            "metric-diff",
            "metric_diff",
            "kumosql_analysis::metrics",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql-definitions",
            ],
        ),
        Command::MetricCandidates => e(
            "metric-candidates",
            "metric_candidates",
            "kumosql_analysis::metrics",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "tableau-workbook",
                "malloy-dir",
                "usage-export",
                "sql-definitions",
            ],
        ),
        Command::MetricProof => e(
            "metric-proof",
            "metric_proof",
            "kumosql_refactor::metric_proof",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql-definitions",
            ],
        ),
        Command::MetricConsistency => e(
            "metrics consistency",
            "metric_consistency",
            "kumosql_analysis::metrics",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "tableau-workbook",
                "crosswalk",
                "malloy-dir",
                "usage-export",
                "sql-definitions",
            ],
        ),
        Command::MetricAcknowledge => e(
            "metrics acknowledge",
            "metric_acknowledge",
            "kumosql_analysis::metrics",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "crosswalk",
            ],
        ),
        Command::DuplicateDrift => e(
            "duplicate-drift",
            "duplicate_drift",
            "kumosql_refactor::duplicate_drift",
            &["dataform-project", "compiled-graph-json", "table-schema"],
        ),
        Command::JobLineageCompare => e(
            "job-lineage-compare",
            "job_lineage_compare",
            "kumosql_pipeline::job_reads",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-lineage-table",
                "sql-definitions",
            ],
        ),
        Command::BaselineWrite => e(
            "baseline write",
            "baseline_write",
            "kumosql_analysis::baseline",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
            ],
        ),
        Command::BaselineUpdate => e(
            "baseline update",
            "baseline_update",
            "kumosql_analysis::baseline",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
            ],
        ),
        Command::Verify => e(
            "verify",
            "verify",
            "kumosql_refactor::project_reduction",
            &[
                "dataform-project",
                "git-revision",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
                "contracts",
            ],
        ),
        Command::ApplyPlan => e(
            "apply-plan",
            "apply_plan",
            "kumosql_refactor::project_reduction",
            &[
                "dataform-project",
                "git-revision",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
                "reduction-plan",
                "stand-in-contracts",
                "contracts",
            ],
        ),
        Command::PlanRefactor => e(
            "plan-refactor",
            "plan_refactor",
            "kumosql_refactor::project_reduction",
            &[
                "dataform-project",
                "git-revision",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
                "stand-in-contracts",
                "contracts",
                "request-json",
                "conventions-file",
            ],
        ),
        Command::SuggestTests => e(
            "suggest-tests",
            "suggest_tests",
            "kumosql_refactor::test_advice",
            &[
                "dataform-project",
                "git-revision",
                "compiled-graph-json",
                "table-schema",
                "usage-export",
                "cost-stats",
                "dry-run-bytes",
                "stand-in-contracts",
                "request-json",
            ],
        ),
        Command::SharedCore => e(
            "shared-core",
            "shared_core",
            "kumosql_refactor::shared_core_advice",
            &[
                "dataform-project",
                "git-revision",
                "compiled-graph-json",
                "table-schema",
                "stand-in-contracts",
            ],
        ),
        Command::Config => e("config", "config_report", "kumosql_api", &[]),
        Command::Assertions => e(
            "assertions",
            "assertions",
            "kumosql_analysis::assertion_audit",
            &[
                "dataform-project",
                "compiled-graph-json",
                "documented-keys",
                "contracts",
                "table-schema",
            ],
        ),
        Command::Usage => e(
            "usage",
            "usage",
            "kumosql_refactor::consumer_usage",
            &[
                "usage-export",
                "usage-table",
                "job-history",
                "tableau-workbook",
                "notebook",
            ],
        ),
        Command::FindExpression => e(
            "find-expression",
            "find_expression",
            "kumosql_analysis::expression_search",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "sql",
            ],
        ),
        Command::DefinitionConflicts => e(
            "definition-conflicts",
            "definition_conflicts",
            "kumosql_pipeline::definition_conflicts",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "malloy-dir",
                "crosswalk",
            ],
        ),
        Command::PolicyTags => e(
            "policy-tags",
            "policy_tags",
            "kumosql_pipeline::policy_tags",
            &["dataform-project", "compiled-graph-json", "table-schema"],
        ),
        Command::Boundary => e(
            "boundary",
            "boundary",
            "kumosql_pipeline::boundary",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "boundary-file",
            ],
        ),
        Command::SharedLogic => e(
            "shared-logic",
            "shared_logic",
            "kumosql_analysis::shared_logic",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
            ],
        ),
        Command::FilterPushdown => e(
            "filter-pushdown",
            "filter_pushdown",
            "kumosql_rewrite::filter_pushdown",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
            ],
        ),
        Command::ReportMap => e(
            "report-map",
            "report_map",
            "kumosql_refactor::report_mapping",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "malloy-dir",
            ],
        ),
        Command::EquivalenceList => e(
            "equivalence list",
            "equivalence_list",
            "kumosql_analysis::equivalences",
            &["crosswalk"],
        ),
        Command::EquivalenceAdd => e(
            "equivalence add",
            "equivalence_add",
            "kumosql_analysis::equivalences",
            &["crosswalk"],
        ),
        Command::EquivalenceRemove => e(
            "equivalence remove",
            "equivalence_remove",
            "kumosql_analysis::equivalences",
            &["crosswalk"],
        ),
        Command::EquivalenceSuggest => e(
            "equivalence suggest",
            "equivalence_suggest",
            "kumosql_analysis::crosswalk",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "crosswalk",
            ],
        ),
        Command::DataProfile => e(
            "data-profile",
            "data_profile",
            "kumosql_analysis::data_profile",
            &[
                "data-file",
                "duckdb-database",
                "profiles-json",
                "table-schema",
            ],
        ),
        Command::ProfileSql => e(
            "profile-sql",
            "profile_sql",
            "kumosql_analysis::data_profile",
            &["table-schema"],
        ),
        Command::KeyCheck => e(
            "key-check",
            "key_check",
            "kumosql_analysis::key_check",
            &["data-file", "duckdb-database", "sql", "table-schema"],
        ),
        Command::Reconcile => e(
            "reconcile",
            "reconcile",
            "kumosql_analysis::reconcile",
            &[
                "data-file",
                "duckdb-database",
                "sql",
                "table-schema",
                "reconcile-rules",
                "known-differences",
                "crosswalk",
            ],
        ),
        Command::RulesCheck => e(
            "rules-check",
            "rules_check",
            "kumosql_analysis::reconcile",
            &[
                "reconcile-rules",
                "data-file",
                "duckdb-database",
                "sql",
                "table-schema",
                "crosswalk",
            ],
        ),
        Command::CompareOutputs => e(
            "compare-outputs",
            "compare_outputs",
            "kumosql_analysis::fingerprint",
            &["data-file"],
        ),
        Command::AuditColumns => e(
            "audit-columns",
            "audit_columns",
            "kumosql_analysis::audit_columns",
            &["data-file"],
        ),
        Command::WorkbookView => e(
            "workbook view",
            "workbook_view",
            "kumosql_assets::bi_workbook",
            &["tableau-workbook"],
        ),
        Command::WorkbookFind => e(
            "workbook find",
            "workbook_find",
            "kumosql_assets::bi_workbook",
            &["tableau-workbook"],
        ),
        Command::WorkbookTables => e(
            "workbook tables",
            "workbook_tables",
            "kumosql_assets::bi_workbook",
            &["tableau-workbook"],
        ),
        Command::WorkbookPatch => e(
            "workbook patch",
            "workbook_patch",
            "kumosql_assets::bi_workbook",
            &["tableau-workbook"],
        ),
        Command::NotebookTimeline => e(
            "notebook timeline",
            "notebook_timeline",
            "kumosql_assets::notebook_text",
            &["notebook"],
        ),
        Command::AssetIndexAdd => e(
            "asset-index add",
            "asset_index_add",
            "kumosql_assets::asset_index",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
                "tableau-workbook",
                "notebook",
                "boundary-file",
                "report-dependencies",
            ],
        ),
        Command::AssetIndexRefresh => e(
            "asset-index refresh",
            "asset_index_refresh",
            "kumosql_assets::asset_index",
            &["asset-index"],
        ),
        Command::AssetIndexShow => e(
            "asset-index show",
            "asset_index_show",
            "kumosql_assets::asset_index",
            &["asset-index"],
        ),
        Command::AssetIndexAsk => e(
            "asset-index ask",
            "asset_index_ask",
            "kumosql_assets::asset_index",
            &["asset-index"],
        ),
        Command::RenameAsset => e(
            "rename-asset",
            "rename_asset",
            "kumosql_assets::asset_index",
            &["asset-index", "rename-plan"],
        ),
        Command::RepeatedWork => e(
            "repeated-work",
            "repeated_work",
            "kumosql_analysis::repeated_work",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
            ],
        ),
        Command::Replay => e(
            "replay",
            "replay",
            "kumosql_prover::record",
            &["proof-record", "contracts", "table-schema"],
        ),
        Command::CacheClear => e(
            "cache clear",
            "cache_clear",
            "kumosql_pipeline::analysis_cache",
            &[],
        ),
        Command::SqlxConfigShow => e(
            "sqlx-config show",
            "sqlx_config_show",
            "kumosql_pipeline::sqlx_config",
            &["dataform-project"],
        ),
        Command::SqlxConfigEdit => e(
            "sqlx-config edit",
            "sqlx_config_edit",
            "kumosql_pipeline::sqlx_config",
            &["dataform-project", "sqlx-config-plan"],
        ),
        Command::Schedules => e(
            "schedules",
            "schedules",
            "kumosql_pipeline::workflow_configs",
            &[
                "dataform-project",
                "compiled-graph-json",
                "dataform-schedules",
            ],
        ),
        Command::ScriptLineage => e(
            "script-lineage",
            "script_lineage",
            "kumosql_lineage",
            &[
                "sql",
                "table-schema",
                "sql-definitions",
                "file-columns",
                "job-history",
            ],
        ),
        Command::TableUsage => e(
            "table-usage",
            "table_usage",
            "kumosql_refactor::observed_usage",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
            ],
        ),
        Command::UnusedColumns => e(
            "unused-columns",
            "unused_columns",
            "kumosql_pipeline::pipeline",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
                "sql-definitions",
            ],
        ),
        Command::Workload => e(
            "workload",
            "workload_report",
            "kumosql_refactor::workload",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
            ],
        ),
        Command::ModelCosts => e(
            "model-costs",
            "model_costs",
            "kumosql_refactor::costs",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
            ],
        ),
        Command::ReportDependencies => e(
            "report-dependencies",
            "report_dependencies",
            "kumosql_assets::asset_index",
            &["openmetadata-entities", "json-input"],
        ),
        Command::MeasuredSavings => e(
            "measured-savings",
            "measured_savings",
            "kumosql_refactor::backtest",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "job-history",
                "change-log",
            ],
        ),
        Command::AsofCheck => e(
            "asof-check",
            "asof_check",
            "kumosql_checks::asof",
            &["overlap-runs"],
        ),
        Command::Optimize => e(
            "optimize",
            "optimize_sql",
            "kumosql_rewrite::query_optimizer",
            &[
                "sql",
                "table-schema",
                "json-input",
                "contracts",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::MineFacts => e(
            "mine-facts",
            "mine_facts",
            "kumosql_analysis::assertion_facts",
            &["sql"],
        ),
        Command::ContractsCheck => e(
            "contracts-check",
            "contracts_check",
            "kumosql_checks",
            &["contracts", "data-file", "duckdb-database"],
        ),
        Command::Canonicalize => e(
            "canonicalize",
            "canonicalize",
            "kumosql_prover::canonical",
            &[
                "sql",
                "table-schema",
                "json-input",
                "contracts",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::Difference => e(
            "difference",
            "difference",
            "kumosql_prover::difference_surface",
            &[
                "sql",
                "table-schema",
                "json-input",
                "contracts",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::Certificate => e(
            "certificate",
            "certificate",
            "kumosql_prover::certificate",
            &["sql", "table-schema", "proof-certificate"],
        ),
        Command::SampleCheck => e(
            "sample-check",
            "sample_check",
            "kumosql_prover::synthetic",
            &[
                "sql",
                "table-schema",
                "json-input",
                "contracts",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::SampleData => e(
            "sample-data",
            "sample_data",
            "kumosql_prover::synthetic",
            &[
                "sql",
                "table-schema",
                "json-input",
                "contracts",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::ProveBackend => e(
            "prove-backend",
            "prove_backend",
            "kumosql_prover",
            &[
                "sql",
                "table-schema",
                "json-input",
                "contracts",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::RewriteRules => e(
            "rewrite-rules",
            "rewrite_rules",
            "kumosql_rewrite::engine",
            &[],
        ),
        Command::Types => e(
            "types",
            "query_types",
            "kumosql_types::infer",
            &[
                "sql",
                "table-schema",
                "sql-definitions",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::QueryCost => e(
            "query-cost",
            "query_cost",
            "kumosql_analysis::cost",
            &[
                "sql",
                "cost-stats",
                "dry-run-bytes",
                "table-schema",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::SnapshotCheck => e(
            "snapshot-check",
            "snapshot_check",
            "kumosql_types::schema_snapshot",
            &["table-schema", "dataform-project", "compiled-graph-json"],
        ),
        Command::ContractsWithdraw => e(
            "contracts-withdraw",
            "contracts_withdraw",
            "kumosql_contracts::withdrawal",
            &[
                "contracts",
                "sql",
                "table-schema",
                "json-input",
                "dataform-project",
                "compiled-graph-json",
            ],
        ),
        Command::FdContracts => e(
            "fd-contracts",
            "fd_contracts",
            "kumosql_analysis::semantic_contracts",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "fd-contracts",
                "json-input",
            ],
        ),
        Command::StandIns => e(
            "stand-ins",
            "stand_ins",
            "kumosql_analysis::semantic_contracts",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "stand-in-contracts",
            ],
        ),
        Command::SemanticCoverage => e(
            "semantic-coverage",
            "semantic_coverage",
            "kumosql_analysis::semantic_coverage",
            &[
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
                "malloy-dir",
                "output-spec",
                "semantic-catalog",
                "json-input",
            ],
        ),
        Command::CatalogImport => e(
            "catalog import",
            "catalog_import",
            "kumosql_assets::openmetadata_import",
            &["openmetadata-entities"],
        ),
        Command::CatalogCheck => e(
            "catalog check",
            "catalog_check",
            "kumosql_assets::semantic_catalog",
            &[
                "semantic-catalog",
                "malloy-dir",
                "dataform-project",
                "compiled-graph-json",
                "table-schema",
            ],
        ),
        Command::CatalogExport => e(
            "catalog export",
            "catalog_export",
            "kumosql_assets::openmetadata_export",
            &["semantic-catalog"],
        ),
        Command::Capabilities => e("capabilities", "capabilities", "kumosql_api", &[]),
        Command::Error => return None,
    })
}

/// A command with a JSON document and a schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandCapability {
    /// The name `kumosql schema` takes.
    pub name: &'static str,
    /// What follows `kumosql` on the command line, without arguments.
    pub invocation: &'static str,
    /// The document's `schema` value.
    pub schema: &'static str,
    /// The number in the `schema` value (`1` for `.../v1`).
    pub schema_version: u32,
    /// The `kumosql_api` function that runs it.
    pub api_function: &'static str,
    /// The library module or crate holding the analysis.
    pub library_module: &'static str,
    /// Input format ids, from the document's `input_formats`.
    pub inputs: Vec<&'static str>,
}

/// A command that does not print a versioned report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OtherCommand {
    pub name: &'static str,
    pub invocation: &'static str,
    /// The Cargo feature that provides it, when it is optional.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature: Option<&'static str>,
    /// Whether this build has it.
    pub available: bool,
}

/// The body of a `kumosql/capabilities/v1` document.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Capabilities {
    /// Optional Cargo features this build has, sorted.
    pub features: Vec<String>,
    /// Every command that prints a versioned report, in the order of [`Command::ALL`].
    pub commands: Vec<CommandCapability>,
    /// Commands without a report schema (`schema` prints one; `lsp` serves an editor and
    /// `mcp serve` an agent).
    pub other_commands: Vec<OtherCommand>,
    /// The input format ids the `commands` use.
    pub input_formats: Vec<InputFormat>,
}

/// The invocation of `command` (what follows `kumosql`), or `None` for the error document.
pub fn invocation(command: Command) -> Option<&'static str> {
    entry(command).map(|e| e.invocation)
}

/// The `kumosql_api` function that runs `command`, or `None` for the error document.
pub fn api_function(command: Command) -> Option<&'static str> {
    entry(command).map(|e| e.api_function)
}

/// The library module behind `command`, or `None` for the error document.
pub fn library_module(command: Command) -> Option<&'static str> {
    entry(command).map(|e| e.library_module)
}

/// Optional Cargo features a host can have; `features` names outside this list are ignored.
pub const OPTIONAL_FEATURES: [&str; 1] = ["lsp"];

/// The capabilities of a host built with the optional Cargo `features` (such as `lsp`).
/// Unknown names are ignored; the result lists each known feature once, sorted.
pub fn capabilities(features: &[&str]) -> Envelope<Capabilities> {
    let mut have: Vec<String> = OPTIONAL_FEATURES
        .iter()
        .filter(|f| features.contains(f))
        .map(|f| f.to_string())
        .collect();
    have.sort();
    let commands = Command::ALL
        .into_iter()
        .filter_map(|command| {
            let entry = entry(command)?;
            let schema = command.schema_id();
            let version = schema
                .rsplit('/')
                .next()
                .and_then(|v| v.strip_prefix('v'))
                .and_then(|v| v.parse().ok())
                .unwrap_or(1);
            Some(CommandCapability {
                name: command.name(),
                invocation: entry.invocation,
                schema,
                schema_version: version,
                api_function: entry.api_function,
                library_module: entry.library_module,
                inputs: entry.inputs.to_vec(),
            })
        })
        .collect();
    let other_commands = vec![
        OtherCommand {
            name: "schema",
            invocation: "schema",
            feature: None,
            available: true,
        },
        OtherCommand {
            name: "lsp",
            invocation: "lsp",
            feature: Some("lsp"),
            available: have.iter().any(|f| f == "lsp"),
        },
        OtherCommand {
            name: "mcp-serve",
            invocation: "mcp serve",
            feature: None,
            available: true,
        },
    ];
    Envelope::new(
        Command::Capabilities,
        Capabilities {
            features: have,
            commands,
            other_commands,
            input_formats: INPUT_FORMATS.to_vec(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_but_error_is_listed_in_order() {
        let doc = capabilities(&[]);
        let names: Vec<&str> = doc.report.commands.iter().map(|c| c.name).collect();
        let expected: Vec<&str> = Command::ALL
            .into_iter()
            .filter(|c| *c != Command::Error)
            .map(Command::name)
            .collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn inputs_use_declared_formats_and_are_sorted_free_of_duplicates() {
        let doc = capabilities(&[]);
        let ids: Vec<&str> = INPUT_FORMATS.iter().map(|f| f.id).collect();
        for command in &doc.report.commands {
            let mut seen = std::collections::BTreeSet::new();
            for input in &command.inputs {
                assert!(ids.contains(input), "{}: {input}", command.name);
                assert!(seen.insert(*input), "{}: {input} twice", command.name);
            }
        }
        let used: std::collections::BTreeSet<&str> = doc
            .report
            .commands
            .iter()
            .flat_map(|c| c.inputs.iter().copied())
            .collect();
        for id in ids {
            assert!(used.contains(id), "input format {id} is used by no command");
        }
    }

    #[test]
    fn features_are_known_sorted_and_deduplicated() {
        assert!(capabilities(&[]).report.features.is_empty());
        let doc = capabilities(&["lsp", "lsp", "unknown"]);
        assert_eq!(doc.report.features, ["lsp"]);
        assert!(doc
            .report
            .other_commands
            .iter()
            .any(|c| c.name == "lsp" && c.available));
        let none = capabilities(&[]);
        assert!(none
            .report
            .other_commands
            .iter()
            .any(|c| c.name == "lsp" && !c.available));
    }

    #[test]
    fn schema_versions_come_from_the_schema_id() {
        for command in capabilities(&[]).report.commands {
            assert_eq!(command.schema_version, 1, "{}", command.name);
            assert!(command.schema.ends_with("/v1"));
        }
    }
}
