# Dataform projects and lineage

For inline analysis, pass a SQL script, a SQLX action or an array, slice or vector of named strings to `Pipeline::from_sql`. Names are table keys. Each SQLX config can override the project, dataset or name. A pure `CREATE TABLE` schema supplies source columns. No files or workflow settings are required.

To keep a project open while it is edited (an editor or language server), use [`ProjectSession`](project-session.md). It answers the same questions after each change and re-analyses only the parts of the project an edit can affect.

```rust
use kumosql::pipeline::{
    action_records, assess_change, project_findings, transform_summary, ChangeKind, ColumnRef, Pipeline,
};

let pipeline = Pipeline::from_sql([
    ("stg.orders", "SELECT amount FROM raw.orders"),
    ("totals", r#"SELECT SUM(amount) AS revenue FROM ${ref("orders")}"#),
]);
let trace = pipeline.trace_column(&ColumnRef::new("totals", "revenue"));
let impact = assess_change(&pipeline, ChangeKind::DropColumn, "stg.orders", Some("amount"), &[])?;
let actions = action_records(&pipeline);
let transforms = transform_summary(&pipeline, None);
let conflicts = pipeline.definition_conflicts();
let findings = project_findings(&pipeline);
```

Open a local Dataform or SQL folder with `kumosql::pipeline::load_sqlx_project` or pass `LoadOptions` to `load_sqlx_project_with` to supply source columns and tracing limits. You can also load compiled Dataform graphs or provide SQL files in memory.

Use `Pipeline::report` for a structured project report and `Pipeline::trace_column` to follow a column upstream. Use `kumosql::pipeline::assess_change` to see which outputs a proposed schema change could affect.

Load scheduled jobs with `pipeline::job_sql::load_job_sql` and add them to a pipeline using `job_sql::with_jobs`. Use `pipeline::boundary` to describe upstream producers and downstream readers outside the project. Inspect coverage and unresolved references before acting on a lineage result.

Use `kumosql::analysis::malloy_serving::check_serving_path` to check whether the `run:` statements of a Malloy file can serve a table. It compiles the common query subset to BigQuery SQL offline, stacks the runs with `UNION ALL BY NAME`, and compares columns, types, grain, measure additivity, and layout with the target model or schema entry. It reports any run it cannot compile as `unknown` with the reason. Set `ServingOptions::equivalence` or `ServingOptions::synthetic` to also compare the stacked SQL with the target's SQL using the prover or seeded synthetic data.
