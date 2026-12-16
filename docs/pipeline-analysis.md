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

For a script that checks a staging table, copies it with `CREATE TABLE … COPY`, and drops the staging table, column lineage follows the copy when the source columns are known. Whole-script analysis records the validation query as a separate read. BigQuery evaluates the validation when the script runs.

Calls of BigQuery SQL UDFs are traced through their bodies, so a `CASE` normalization inside a temporary or persistent function shows in the trace. Supply definitions from outside the project with `Pipeline::add_function_definitions`. See [scalar SQL functions in lineage](scalar-udfs.md).

Load scheduled jobs with `pipeline::job_sql::load_job_sql` and add them to a pipeline using `job_sql::with_jobs`. Use `pipeline::boundary` to describe upstream producers and downstream readers outside the project. Inspect coverage and unresolved references before acting on a lineage result.

### Scripts and stored procedures

A BigQuery script given to `Pipeline::from_sql` or loaded as a scheduled job becomes one model per table it builds:

- Each `CREATE TABLE … AS` and `CREATE VIEW` statement becomes a model, including statements inside `BEGIN … END` blocks.
- A model keeps every earlier `DECLARE` and `SET`. It also keeps the temporary tables it reads, the temporary tables those read, and the `INSERT` or `MERGE` statements that fill them. Two tables built from one temporary table both trace to its sources.
- In a job script, an `INSERT`, `MERGE` or `UPDATE` of a real table is also a step, as before. `Pipeline::from_sql` keeps these as unnamed `query` models.

A `CALL` of a known procedure with simple arguments is read as the procedure body. Each table the body writes becomes a model. Its SQL declares each parameter with the call's argument as the default, then runs the body. A job step for such a table carries the `CALL`'s statement number, and its SQL replaces the `CALL` on the same lines, so line numbers still match the script file. Nested calls are inlined up to 8 deep. A recursive call is not inlined.

Procedures are looked up in this order:

1. The definition in the script itself.
2. Procedures you supply as `CREATE PROCEDURE` text in a `ProcedureSet`, such as procedures that live only in BigQuery. Pass them to `Pipeline::from_sql_with_procedures`, `job_sql::script_steps_with`, `job_sql::with_jobs_and_procedures` or `job_sql::load_into_with`.
3. For job SQL, a definition in another loaded job script. Manifest steps may name a table that a `CALL` writes.

```rust
use kumosql::pipeline::{job_sql, Pipeline, ProcedureSet};

let procedures = ProcedureSet::from_sql([std::fs::read_to_string("procs/ops.refresh.sql")?.as_str()]);
let pipeline = Pipeline::from_sql_with_procedures(script, None, &procedures);
let with_jobs = job_sql::with_jobs_and_procedures(&project, &[job_sql::load_job_sql("jobs")?], &procedures);
```

An argument may be a literal, a script variable or another expression without a subquery. An `OUT` or `INOUT` argument must be a variable. A `CALL` is left as written when the procedure is unknown or ambiguous, the argument count differs, an argument is not simple, or the call is recursive. The statements around it are still read:

- `Pipeline::from_sql` keeps the `CALL` as an unnamed `query` model.
- Job SQL reports the `CALL` as a `job_call_not_inlined` diagnostic with its statement number and reason. Later steps keep the `CALL` as written. `job_sql::script_call_gaps` lists these gaps for one script.
- An `EXECUTE IMMEDIATE` whose text is not known before the script runs is not expanded either. Its statement stays visible as a gap, and the models around it load. See [Dynamic SQL in scripts](#dynamic-sql-in-scripts) for the text that is read.

None of this runs SQL or contacts BigQuery. Procedure texts come only from the script, the other loaded job files, or the `ProcedureSet` you pass.

Use `kumosql::analysis::malloy_serving::check_serving_path` to check whether the `run:` statements of a Malloy file can serve a table. It compiles the common query subset to BigQuery SQL offline, stacks the runs with `UNION ALL BY NAME`, and compares columns, types, grain, measure additivity, and layout with the target model or schema entry. It reports any run it cannot compile as `unknown` with the reason. Set `ServingOptions::equivalence` or `ServingOptions::synthetic` to also compare the stacked SQL with the target's SQL using the prover or seeded synthetic data.

## Dynamic SQL in scripts

`kumosql_sql::scripts::analyse_script` reads an `EXECUTE IMMEDIATE` statement as the statement it runs when that text is known before the script runs. Nothing is executed and no value is guessed. The text is known when it is built from these parts:

- string and integer literals;
- `DECLARE` defaults and `SET name = …` values that are themselves known;
- `||`, `CONCAT` of strings, `REPLACE` of strings, and `FORMAT` with only `%s`, `%d`, `%i` and `%%` and exactly as many arguments as the pattern uses.

A variable has a known value only if its declared or inferred type is `STRING` or `INT64` and every path that reaches the statement agrees on that value. Analysis merges `IF` and `CASE` branches. A missing `ELSE` counts as a path that leaves the value unchanged. An assignment inside a loop is uncertain unless it gives the variable the value it already has. A variable declared inside the loop's own block is the exception. An exception handler starts from the values before its block for any variable the block assigns. After the block, either path may have run. A procedure body cannot see the caller's values.

The text stays unknown, and the statement stays `Unknown` with reason `dynamic SQL text`, in these cases:

- it reads a table, a query parameter (`@x`, `?`), a system variable (`@@…`), the clock, or another function such as `LOWER` or `CAST`;
- it uses a `NULL` or undeclared variable, a struct field, a tuple `SET`, or a value filled by `INTO`;
- it uses another `FORMAT` directive, width or precision;
- it uses `CONCAT` or `||` with a number;
- any intermediate value exceeds `MAX_DYNAMIC_SQL_BYTES` (1,000,000 bytes).

`USING` values still bind the text's `@name` and `?` parameters, as for literal text.

`ScriptAnalysis::dynamic_sql` lists each resolved `EXECUTE IMMEDIATE` statement written directly in the script, together with its byte range and the SQL text it runs. It omits statements inside procedure bodies and nested dynamic SQL. This field contains SQL text, and string constants in the text may be sensitive. `ScriptAnalysis::report`, `ScriptAnalysis::summary` and statement reasons do not include it, and callers should keep it out of logs.

Scheduled jobs use the same resolution. In `job_sql::script_steps`, a known `EXECUTE IMMEDIATE` that writes a table becomes a step. This applies to literal text too. The step's SQL replaces the statement with its resolved text. Table names in that text are qualified with the job's project and dataset. The text is printed on one line, and the original line breaks are kept. Column lineage and `Pipeline::trace_column` can then continue through it. When the text is unknown, the statement stays in the SQL of every later step, so their analysis reports it as unread. A job-history script whose dynamic text is known is read from its own text, not from its child jobs.

Analysis has these limits:

- In the job path, a statement with `USING` or `INTO` is never replaced by its text because that would drop the bindings. A statement whose text holds more than one statement is not replaced either.
- Inline Dataform models still use only top-level statements for the model's output query. A model that consists only of `EXECUTE IMMEDIATE` stays opaque there, but whole-script reads and writes include the resolved statement.
- When `analyse_script` expands a `CALL`, procedure arguments do not carry values into the procedure body. In job SQL, an inlined procedure body declares each parameter with the call's argument as its default. As a result, a literal argument can build the body's dynamic SQL there.

## Gap reasons, table status and roots

A lineage table built from job history needs three answers for each column: why it is incomplete, what writes each table, and where lineage is meant to end. These APIs give them. They read the loaded pipeline only. Nothing contacts BigQuery.

```rust
use kumosql::pipeline::{job_sql, ColumnRef, Pipeline, RootSet, TraceOptions};

let history = job_sql::read_job_history("jobs.jsonl")?;
let pipeline = job_sql::with_jobs(&Pipeline::default(), &[history]);
let roots = RootSet::from_patterns(["proj.raw.*", "proj.vendor_feed.*"]);
let options = TraceOptions::new().with_roots(roots.clone());

let trace = pipeline.trace_column_with(&ColumnRef::new("proj.marts.revenue", "revenue"), &options);
for gap in trace.incompleteness() {
    println!("{} at {}: {}", gap.kind.code(), gap.at, gap.reason);
}
let rows = pipeline.lineage_report_with(&options);
let tables = pipeline.table_statuses(&roots);
```

### Why a column is incomplete

`ColumnTrace::incompleteness` lists every gap of a trace. Each `Incompleteness` has a `kind`, the column it is at (`at`), its `model`, the raw `reason` code, and the `job_id` that built the column when there is one. It lists:

- each column whose inputs are unknown;
- each end that is not complete (see roots below);
- each model whose row filters could not be worked out, as `filters_unknown`. Its values are traced, so `complete()` stays true for this gap.

`ColumnTrace::to_json` and each `Pipeline::lineage_report` row add `kinds` (kind codes) and `reasons` (raw codes). Both are sorted, and both are empty when there is no gap. `complete` is unchanged. A trace's JSON also has `gaps`, one row per gap.

`IncompleteKind::from_reason` sorts any reason code into a kind. Only the part before the first `:` counts. Case, spaces and dashes are ignored. A code it does not know is sorted by its words (`dropped`, `missing`, `writer`, `star`, `temp`, …). Failing that, it becomes `Other` with the code kept. It never fails.

| Kind code | Reason codes |
| --- | --- |
| `filters_unknown` | `filters_unknown` |
| `unexpanded_star` | `unexpanded_star` |
| `unknown_column` | `unknown_column`, `not_written` |
| `unresolved` | `unresolved_column`, `ambiguous_column`, `ambiguous_reference`, `untraceable_source`, `qualify_error`, `nested_field`, `unnest_element`, `pattern_variable_shadows_column`, `unknown_reads` |
| `insert_columns_unknown` | `insert_target_columns` |
| `temporary_table` | `temporary_table` |
| `dropped` | `dropped`, `dropped_table`, `dropped_in_script`, `table_dropped` |
| `source_missing` | `source_table_missing`, `source_missing`, `table_missing` |
| `opaque_view` | `opaque_view` |
| `unparsed_model` | `unparsed_model`, `unparsed`, `parse_error`, `unparsed_operation`, `no_query`, `skipped_statements`, `lineage_error`, `job_sql_unread` |
| `call_not_inlined` | `job_call_not_inlined`, `call_not_inlined` |
| `dynamic_sql` | `dynamic_sql`, `dynamic SQL text` |
| `template` | `unresolved_template`, `template_columns`, `masked_expression` |
| `unsupported_sql` | `table_function`, `recursive_cte`, `too_deep`, `pipe_operator`, `match_recognize`, `match_recognize_partition`, `udf_not_modeled`, `unsupported_source`, `set_operation_width`, `by_name_set_operation` |
| `time_limit` | `lineage_skipped` |
| `no_producer` | `no_producer`, `no_writer`, `no_writer_in_window`, `job_writer_missing` |
| `multiple_writers` | `multiple_writers`, `writers_unresolved`, `job_writer_ambiguous` |
| `cycle` | `cycle` |
| `other` | any other code |

### Roots

A `RootSet` names the tables lineage is meant to end at, such as raw landing tables. An entry is an exact table (`proj.raw.orders`) or a pattern. In a pattern, `*` matches any run of characters, dots included, and `?` matches one character. So `proj.*` covers a project and `proj.raw.*` covers a dataset. Matching ignores case and backticks. A name with fewer than three parts is matched after adding the pipeline's default project and dataset.

`Pipeline::trace_column_with` traces like `trace_column`, with these differences:

- A column of a root table ends the trace. It is never expanded or unknown, even when a model builds the table or it is an opaque view. The asked column itself is always traced.
- Every column the trace ends on gets a `SourceEnd` in `ColumnTrace::ends`: `root`, `declared`, `no_producer`, `multiple_writers`, `dropped` or `source_table_missing`.
- Only `root` and `declared` ends are complete. An end that nothing loaded writes, and that is not a root or declared, is a `no_producer` gap, so `complete()` is false.
- `ColumnTrace::roots_reached` lists the root tables reached. The JSON adds `ends` and `roots_reached`.

`Pipeline::lineage_report_with` gives the `lineage_report` rows traced this way. A row adds `roots_reached` when it reached a root. `trace_column` and `lineage_report` do not classify ends and are unchanged.

### Table status

`Pipeline::table_statuses(&roots)` gives a `TableStatus` for every table the pipeline references. That includes each model that builds a table, each declared source, and every table a model reads or a statement writes. A status has:

- `kind`;
- `writers`, each with its model, job and step;
- `readers`;
- `root` and `declared` flags;
- `notes`, the diagnostic codes that set the status.

When more than one kind applies, the first in this list wins:

| Kind | Meaning |
| --- | --- |
| `root` | Matches the roots. Writers are still listed. |
| `dropped` | A diagnostic on the table sorts as `dropped`. |
| `produced` | A model or loaded job step writes it. |
| `missing` | A diagnostic on the table sorts as `source_missing`. |
| `multiple_writers` | Several loaded writers build it and none was chosen (`job_writer_ambiguous`). |
| `opaque_view` | A view whose definition is not loaded. |
| `declared` | Declared by the project, and no loaded job history reports its writer missing. |
| `no_writer_in_window` | Referenced, but nothing loaded writes it. For job history, no job in the loaded time window wrote it. |

Other analyses can add statuses with a diagnostic on the table key whose code sorts as `dropped`, `source_missing`, `multiple_writers` or `no_producer`. Trace ends use the same signals.

## Production schedules

Read Dataform API exports, or the same shape from YAML or JSON files, with `workflow_configs::parse_workflow_configs` and `workflow_configs::parse_release_configs`. Use `parse_release_configs_in` when the release names do not include their repository. These functions do not call Dataform. You fetch the records.

`workflow_configs::scheduled_models` maps each model to the active production schedules that run it. It matches included targets against the keys the pipeline loaded. `workflow_configs::resolve_schedules` applies each schedule's release configuration first and returns a `ScheduleResolution`:

```rust
use kumosql::pipeline::workflow_configs::{
    parse_release_configs_in, parse_workflow_configs, resolve_schedules, ScheduleOptions,
};

let rows = parse_workflow_configs(&workflow_json, "my-repo", "production");
let releases = parse_release_configs_in(&release_json, "my-repo");
let options = ScheduleOptions { repository: Some("my-repo".into()) };
let resolution = resolve_schedules(&pipeline, &rows, &releases, &options);
for workflow in &resolution.workflows {
    println!("{} {:?} {:?}", workflow.config, workflow.status, workflow.models);
}
```

`schedules` is keyed by the pipeline's model keys as loaded. A release's `defaultDatabase`, `defaultSchema` and `assertionSchema` apply only when an action's config does not name a database or schema. Its `databaseSuffix`, `schemaSuffix` and `tablePrefix` replace the project's naming settings. An included target must name the table as the release compiles it.

Each `WorkflowResolution` reports unresolved cases instead of selecting a model:

- `status` distinguishes resolved schedules from inactive schedules (no cron, disabled or another release), rows from another repository, and missing or ambiguous releases. Only `resolved` rows select models. A release of the same repository is preferred over one whose repository is unknown.
- `unmatched_targets` lists included targets that match no model. `ambiguous_targets` lists targets that match more than one model, and none of those models is selected for that target. `collisions` lists models that compile to the same table.
- `unresolved_models` lists models whose table cannot be renamed. This happens with compiled graphs and inline SQL, where the loader does not know how the target was named, and with a database, dataset or name computed from `vars` when the release sets other `vars`. Tags and dependency expansion still reach these models.
- `unsupported_settings` names compilation settings that are not applied, such as `builtinAssertionNamePrefix`. Values are not included.

The pipeline is analysed as loaded. `git_commitish` reports the release's revision, but checking out that revision is your job. Configs computed from `vars` keep the project's values. `vars_differ` reports when the release sets other values.

Neither function lists an action with `disabled: true`, whether a schedule selects everything, names the action, tags it or reaches it through dependencies. Expansion passes through disabled actions because Dataform's dependency graph keeps them. If `c` reads disabled `b` and `b` reads `a`, a schedule that selects `c` with dependencies runs `a` and `c`. `disabled_skipped` lists the disabled actions a selection reached. A computed `disabled` value is read as enabled and listed in `disabled_unknown`.

## Policy tags

`Model::policy_tags` holds the `bigqueryPolicyTags` declared in a model's `columns` config or in a compiled graph's `actionDescriptor.columns`. Each entry has a full field path, so `billing.email` and `shipping.email` stay separate. Use `Model::policy_tags_at(&["billing", "email"])` to inspect one path. A missing entry means nothing is declared. An entry with an empty `tags` list means the config declares an empty list.

A computed tag or `columns` block is marked unresolved with a reason. The expression is not kept. A computed block uses a path ending in `"*"`. Column descriptions in `Model::columns_doc` are unchanged.

`diff_pipelines` reports added, removed or changed declarations in `TableDiff::policy_tags_changed`, even when the SQL is unchanged. Tag order does not count as a change.

Policy tags are declarations only. KumoSQL does not check whether BigQuery enforces them and does not copy them to derived columns through lineage.

## Incremental tables

An incremental table runs two ways. The full refresh runs `Model::sql` with `pre_operations` and `post_operations`. Every later run executes the incremental form, which the loaders record in `Model::incremental_execution` with the same meaning for SQLX projects and compiled graphs:

| Field | From SQLX | From a compiled graph |
| --- | --- | --- |
| `query` | the body rendered with `incremental()` true | `incrementalQuery` |
| `pre_operations`, `post_operations` | the operations rendered with `incremental()` true | `incrementalPreOps`, `incrementalPostOps` |
| `merge_key` | the top-level `uniqueKey` | `uniqueKey` |
| `update_partition_filter` | `bigquery.updatePartitionFilter` | `bigquery.updatePartitionFilter` |

The merge key never comes from `assertions`. A setting that is present but not readable (a computed `uniqueKey`, a missing `incrementalQuery`, an unmodelled strategy) is listed in `unread` instead of being read as absent. `Model::execution_paths` returns the full refresh and, for an incremental table, the incremental run.

```rust
use kumosql::analysis::incremental::{incremental_model_from_pipeline, scan_pipeline, SearchOptions};
use kumosql::pipeline::Pipeline;

fn scan(pipeline: &Pipeline) {
    for row in scan_pipeline(pipeline, &SearchOptions::default()) {
        let model = &pipeline.models[&row.model];
        // The same model check_incremental would see when called directly.
        let _direct = incremental_model_from_pipeline(model);
        println!("{}: {:?}", row.model, row.verdicts["append_only"].outcome);
    }
}
```

The consumers read both runs:

- `analysis::incremental::scan_pipeline` checks the compiled or SQLX merge as it runs, via `incremental_model_from_pipeline`. A model whose run cannot be read gets an `unsupported` verdict under every contract (rule `execution`) rather than a verdict about a substitute model.
- `refactor::change_report::build_change_report` lists the changed parts by name in `definition_changed` (`disabled`, `incremental_query`, `incremental_pre_operations`, `incremental_post_operations`, `merge_key`, `update_partition_filter`, `incremental_settings`). See [change reports](cost-and-change-reports.md#change-reports).
- `pipeline::project_checks` checks partition filters on each run with that run's own operations and script variables. A finding on an incremental table ends with the run (`on incremental runs`, `on full-refresh runs`). An identical finding on both runs is listed once (`on full-refresh and incremental runs`). A run whose query cannot be read, on a model that reads a partitioned table, is a `partition_check_incomplete` finding, so a missing filter is not hidden behind a zero count. Disabled models are not checked.

## Supply upstream columns locally

Use a JSON or YAML file when you have column names from another team, a catalog export, or other local documentation. Use the full table name as it appears in the SQL. Add `"*"` to mark an incomplete list.

```yaml
partner-project.shared.orders:
  - order_id
  - order_date
  - "*"
```

Read the file with `kumosql::pipeline::loader::read_source_schema` and pass the result as `Some(schema)` to `load_sqlx_project`, or set `LoadOptions::source_schema`. You can also supply a `SourceSchema` directly. Column types are optional for lineage. For a typed map, use an empty string as the type of the `"*"` marker.

This uses the supplied names locally without BigQuery credentials. KumoSQL carries the listed columns through wildcard projections and keeps a gap for the unlisted columns. A list without the marker represents the full schema. If the upstream team's SQL is unavailable, the trace ends at the columns of their table.
