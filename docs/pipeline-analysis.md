# Dataform projects and lineage

Open a local Dataform or SQL folder with `kumosql::pipeline::load_sqlx_project` or pass `LoadOptions` to `load_sqlx_project_with` to supply source columns and tracing limits. You can also load compiled Dataform graphs or provide SQL files in memory.

Use `Pipeline::report` for a structured project report and `Pipeline::trace_column` to follow a column upstream. Use `kumosql::pipeline::assess_change` to see which outputs a proposed schema change could affect.

Load scheduled jobs with `pipeline::job_sql::load_job_sql` and add them to a pipeline using `job_sql::with_jobs`. Use `pipeline::boundary` to describe upstream producers and downstream readers outside the project. Inspect coverage and unresolved references before acting on a lineage result.
