# Dataform projects and lineage

In brief: your Rust program can open a Dataform project or a folder of SQL files. KumoSQL can trace where a column gets its values and show which downstream tables could be affected by a change. It can also work out which models each production schedule runs, using release naming overrides and leaving out disabled actions, and it reads BigQuery policy tags declared on columns and nested fields.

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

## Compiled graph as the project input

Set `LoadOptions::compiled_graph` (or call `LoadOptions::with_compiled_graph_file`) with the JSON of `dataform compile --json`, and `load_sqlx_project_with` or `load_from_files_with` returns the graph's SQL, targets, dependencies and declarations for every action it lists, while each model keeps the project-relative `.sqlx` path of the file it came from. Actions the graph does not list stay as read from the files. Diagnostics about actions the graph covers (a masked `${...}`, an unresolved `ref()`) are dropped, because the graph holds their expansion. `Pipeline::input_resolution` returns an `InputResolution` with the number of actions resolved from the graph and from raw files; `InputResolution::assertions` counts the assertions among them apart. The overlay also keeps what the folder scan found besides the actions (`Pipeline::generated_files` and `Pipeline::replaced_definitions`).

```rust
use kumosql::pipeline::{load_sqlx_project_with, LoadOptions};

let options = LoadOptions::default().with_compiled_graph_file(std::path::Path::new("graph.json"))?;
let pipeline = load_sqlx_project_with(std::path::Path::new("my_dataform_project"), &options)?;
let resolution = pipeline.input_resolution();
println!("{} from the graph, {} from SQLX", resolution.from_compiled_graph, resolution.from_sqlx);
```

The project reducer takes the graph as `ReduceOptions::compiled_graph`. There the graph completes the dependencies and declarations the raw files name, but each model keeps its raw SQLX text: patches edit the original `.sqlx` and leave `${...}` expressions and `js` blocks untouched where they do not edit.

## Includes helpers without a compiled graph

A SQLX body may call a helper from `includes/` (`${calendar.fiscalWeekStart("order_date")}`) or read a constant (`${constants.FACT_DATASET}`). Without a compiled graph, the loader evaluates such an expression itself when every step stays inside a small safe subset:

- literals (strings, template literals, numbers, booleans), array and object literals, `const` and `let` bindings and property lookups (`a.b`, `a["b"]`, `a[0]`);
- pure functions (`function f(a) { return ... }` and arrow functions) that return an expression built from `+`, `-`, `*`, `/`, `%`, comparisons, `&&`, `||`, `!`, `?:`, template literals, calls of other such functions and the methods `toUpperCase`, `toLowerCase`, `trim`, `replace`, `replaceAll`, `join` and `map`, plus `.length`;
- the global conversions `Number(x)` and `String(x)` of text, numbers, booleans, `null` and `undefined`, as JavaScript computes them (`Number("12px")` is `NaN`; an array or object argument is refused);
- `replace` and `replaceAll` with a text or a regular expression, with `$&`, `$1` and `$$` in the replacement read as JavaScript reads them. A regular expression is evaluated only when it matches the same way in Rust: lookaround, backreferences, named groups, the `m`, `s`, `u` and `y` flags, a repeated group that can match nothing or holds another capturing group, the `g` flag on a pattern that can match nothing, and text outside the basic plane are refused;
- `push` of a text, number, boolean, `null` or `undefined` onto an array declared as a literal (`const conditions = []`) in the very function that pushes, not a callback or closure inside it. Dataform loads a module once for all actions, so when some module pushes onto, or writes into, anything else, `push` is refused, and so is reading any array or object that a module binds or a closure keeps;
- `ref` passed to a helper (`${helpers.source(ref)}`): each call the helper makes is resolved and recorded as a dependency of the action;
- `throw` statements such as `if (!name) { throw new Error("...") }`: a `throw` that is not reached changes nothing, and one that is reached gives the typed reason `throws` (a top-level `throw` that runs while the module loads fails every member of that module). The thrown value is never read or echoed;
- `module.exports = { ... }` and `exports.name = ...`.

A value is given only where the order in which JavaScript runs the module cannot change it. A top-level statement that is not read (a loop, a call, `T.n = "b"`) leaves the whole module unevaluated, unless it is one declaration. A name is left unevaluated when a function assigns it, or when it was copied before the name changed. A function may not use a name that is declared or assigned further down the same body.

Strings with escaped quotes (`"say \"hi\""`, `'it\'s'`), comments and regular expression literals are lexed as JavaScript reads them, so a quote inside a regular expression such as `/"/g` does not stop the rest of the file from being read.

Nothing runs the code. The module is tokenised and parsed into a small tree that is interpreted with a step limit and a call-depth limit; there is no JavaScript engine. Anything else (a global such as `Date`, `Math` or `dataform`, `require`, loops, assignment, `new`, spread) is outside the subset. The expression then stays masked as before, and the loader adds an `include_helper_unevaluated` diagnostic naming the file, the function and a typed reason (`unsupported_syntax`, `unknown_identifier`, `unsupported_call`, `non_literal_argument`, `non_scalar_result`, `limit_exceeded`, `not_exported` or `throws`). `kumosql actions` lists it under `unknown`.

### What is not evaluated is not known

A masked expression can stand for any SQL, a `ref()` included. So an action that holds one has unknown SQL and unknown reads, and so does everything that reads it. The same holds for any other `${...}` the loader leaves in place (a `js` block value, `dataform.projectConfig.vars`), for a `js` block that calls or passes `ref` or `ctx`, for a computed config value other than documentation, tags and labels, and for definitions in JavaScript that cannot be read without running them. A compiled graph supplies both and clears this.

- `verify`, `change-report` and `ci-check` report such an output as `unknown` (`unproven` in the change report), naming the expression. Only when the two states are byte for byte the same files is it `unchanged`; files a helper `require`s from outside the project files (a package, a JSON file) are not compared, so identical project files are not enough then.
- `reduce` and `plan-refactor` remove and rewrite nothing, because the expression may read any table.

A JavaScript `declare({...})` may carry properties no Dataform action type knows, such as `primaryKey` or a team's own metadata: Dataform 3 ignores them, and so does the loader (they stay in the action's raw config). A key that belongs to another action type (`uniqueKey`, `partitionBy`) or a non-empty `assertions` block is still reported as `invalid_config`, and a SQLX `config { type: "declaration" }` block is still checked strictly.

Sources declared in a loop (`["orders", "customers"].forEach(name => declare({ schema: "raw", name }))`, or `for (const name of [...])`) over a literal array, a local constant or an `includes/` constant are read as declarations. A loop over anything computed leaves the reading incomplete, as before.

### Expressions that stay masked

In the loaded SQL a masked `${...}` is a placeholder (`__sqlx_token_N__`) whose number is a digest of the expression as written, so the same expression has the same placeholder in every model and two different expressions are never read as one table or value. Two cases are kept apart although their text is the same: an expression that uses a name the file's `js` block may bind, or `self()`, in files that differ there, and any expression of a `.js` file's action, whose constants are not read. `Pipeline::restore_masked` puts the expressions back into a report.

`table-profile`, `transforms`, `untangle`, `duplicates`, `repeated-work`, `metric-definition`, `metrics consistency`, `metric-diff`, `metric-candidates`, `metric-proof`, `overlap`, `rollups`, `suggest-tests`, `shared-logic`, `filter-pushdown`, `report-map`, `boundary`, `change-report`, `ci-check` and the `kumosql mcp` tools print the expression as written. Where a result rests on a masked expression, `table-profile`, `transforms`, `untangle`, `duplicates`, `repeated-work` and the metric reports mark it unresolved with `row_scope.reason` or `unresolved` set to `masked_expression`, an `unknown` entry (`transforms`, `untangle`) or `unresolved_expressions` on a finding (`duplicates`, `repeated-work`, `shared-logic`). `shared-core` still prints the placeholder.

Use `Pipeline::report` for a structured project report and `Pipeline::trace_column` to follow a column upstream. Use `kumosql::pipeline::assess_change` to see which outputs a proposed schema change could affect.

For a script that checks a staging table, copies it with `CREATE TABLE … COPY`, and drops the staging table, column lineage follows the copy when the source columns are known. Whole-script analysis records the validation query as a separate read. BigQuery evaluates the validation when the script runs.

Calls of BigQuery SQL UDFs are traced through their bodies, so a `CASE` normalization inside a temporary or persistent function shows in the trace. Supply definitions from outside the project with `Pipeline::add_function_definitions`. See [scalar SQL functions in lineage](scalar-udfs.md).

Load scheduled jobs with `pipeline::job_sql::load_job_sql` and add them to a pipeline using `job_sql::with_jobs`. Use `pipeline::boundary` to describe upstream producers and downstream readers outside the project. Inspect coverage and unresolved references before acting on a lineage result.

### Scripts and stored procedures

A BigQuery script given to `Pipeline::from_sql` or loaded as a scheduled job becomes one model per table it builds:

- Each `CREATE TABLE … AS` and `CREATE VIEW` statement becomes a model, including statements inside `BEGIN … END` blocks.
- A model keeps every earlier `DECLARE` and `SET`. In `Pipeline::from_sql`, it also keeps the temporary tables it reads, the temporary tables those read, and the `INSERT` or `MERGE` statements that fill them. Two tables built from one temporary table both trace to its sources. Job SQL gives temporary tables models of their own instead: see [Temporary and intermediate tables in job scripts](#temporary-and-intermediate-tables-in-job-scripts).
- In a job script, an `INSERT`, `MERGE` or `UPDATE` of a real table is also a step, as before. `Pipeline::from_sql` keeps these as unnamed `query` models.

A `CALL` of a known procedure with simple arguments is read as the procedure body. Each table the body writes becomes a model. Its SQL declares each parameter with the call's argument as the default, then runs the body. A job step for such a table carries the `CALL`'s statement number, and its SQL replaces the `CALL` on the same lines, so line numbers still match the script file. Nested calls are inlined up to 8 deep. A recursive call is not inlined.

Procedures are looked up in this order:

1. The definition in the script itself.
2. Procedures you supply as `CREATE PROCEDURE` text in a `ProcedureSet`, such as procedures that live only in BigQuery. Pass them to `Pipeline::from_sql_with_procedures`, `job_sql::script_steps_with`, `job_sql::with_jobs_and_procedures` or `job_sql::load_into_with`. On the command line, use `--procedures` of [`lineage`](cli.md#kumosql-lineage---compiled-graph-file---jobs-path), `impact` or `warehouse-lineage`.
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

None of this runs SQL or contacts BigQuery. Procedure texts come only from the script, the other loaded job files, or the `ProcedureSet` or `--procedures` files you pass.

Use `kumosql::analysis::malloy_serving::check_serving_path` to check whether the `run:` statements of a Malloy file can serve a table. It compiles the common query subset—including `timezone:` directives (lowering naive timestamp literals and typed `::date`/`::timestamp` casts explicitly, and refusing ambiguous unknown-type casts under non-UTC timezones), `|` alternations, `~`/`!~` pattern matches (`LIKE` and `r'...'` regexes via `REGEXP_CONTAINS`), `@YYYY-MM-DD` / `@YYYY-MM-DD HH:MM:SS` literals, `pick` (with or without `else`), `?` with partial comparisons and applied picks, `now`, temporal filter literals (`f'last 7 days'`), timeframe truncation, extraction, offsets and interval measurement (`x.month`, `month(x)`, `x + 7 days`, `days(a to b)`, in the query timezone), and Malloy's keyed (symmetric) aggregates over `join_many` and `join_cross` fan-out (see [supported Malloy constructs](cli.md#supported-malloy-constructs-in-serve))—to BigQuery SQL offline, stacks the runs with `UNION ALL BY NAME`, and compares columns, types, grain, measure additivity, and layout with the target model or schema entry. It reports any run it cannot compile as `unknown` with the reason. Set `ServingOptions::equivalence` or `ServingOptions::synthetic` to also compare the stacked SQL with the target's SQL using the prover or seeded synthetic data.

## Temporary and intermediate tables in job scripts

A scheduled job script often builds tables only to read them a few statements later. `job_sql::with_jobs` loads each of these as a model, so `Pipeline::trace_column` shows every one as a hop. You can print the whole chain, for example `proj.marts.orders` ← `staged_totals` ← `staged` ← `proj.raw.orders`.

**Temporary tables.** Each `CREATE TEMP TABLE` that a step reads becomes a model of its own. Its SQL keeps the `CREATE` and every `INSERT`, `MERGE`, `UPDATE` or `DELETE` that fills or changes it, then ends with a `SELECT *` of the table. The step that reads it names the model's key instead of the bare name. A temporary table built from another one reads that one's model in the same way, so the chain can be any length. No lineage edge ends at a bare temporary-table name.

The key is script-local and stable:

- `<project>._script_<job id>.<table>`, for example `proj._script_daily_orders.staged`. Use `job_sql::script_table_key(project, job_id, table)` to build it.
- The table name is in lower case. A job id character other than a letter, digit or `_` becomes `_`. Then the first 8 hex digits of the job id's SHA-256 are added, so two jobs never share a key. Two scripts that use the same temporary-table name therefore get separate models.
- When the script reads a temporary table, fills it again and then reads it again, the earlier state gets its own key with the number of the last statement that built it: `staged__4`. The final state keeps the plain name.
- A temporary table built inside a procedure body that a `CALL` inlines gets `call<n>__` in front of its name, where `n` is the statement number of the `CALL`.
- A bare name never resolves to one of these keys. A reference must name the `_script_…` dataset to reach it.

**Temporary tables changed by DML.** A `MERGE` or `UPDATE` of a temporary table is traced like one of a real table (see [Every writer of a job-built table](#every-writer-of-a-job-built-table)):

- Each column's lineage is the union of what is assigned to it by the `CREATE`, every `INSERT`, each `MERGE` `WHEN … THEN INSERT` and `WHEN … THEN UPDATE` clause, and each `UPDATE … SET … FROM`. An `UPDATE` is read as the `MERGE` it equals. The trace continues upstream through the temporary table to the sources of every fill.
- A `DELETE … WHERE` of the temporary table, and a `MERGE`'s `ON` condition and `WHEN … THEN DELETE` clauses, are row-scope filters of its model, as for a real table. `Pipeline::table_writers(key)` lists them, and the temporary table's hop carries them as filters.

A temporary table changed in a way the analysis still cannot follow keeps its hop, and its columns are `unknown` with the reason `temporary_table`. An example is a `MERGE … WHEN NOT MATCHED THEN INSERT ROW`.

**Procedure bodies.** A temporary table of the calling script that an inlined procedure body reads is also a hop of its own. It keeps the caller's key, without a `call<n>__` prefix, because the caller built it. The body's SQL names that key.

**Temporary tables built with `SELECT *`.** A temporary table whose query selects `*` from a real table is a hop of its own when that table's columns are known before the job is read. The columns can come from any of these:

- a warehouse schema snapshot (`Pipeline::with_warehouse_schema`, see [Resolve columns against a warehouse schema snapshot](#resolve-columns-against-a-warehouse-schema-snapshot));
- a `CREATE TABLE t (a INT64, …)` in any loaded job script;
- the declared source schema (`LoadOptions::source_schema`);
- a step of a loaded job that builds the table with `CREATE … AS SELECT`, as a scheduled query's destination, as a copy or as a view, when that step's query lists its columns or selects `*` only from tables whose columns are known. The temporary table's `*` then expands to that step's output columns.

When none of these gives the columns, the temporary table stays inside the SQL of the step that reads it, read as one query with it. That step's lineage still follows the columns through it by name, but the temporary table has no hop of its own. The step lists such tables in `JobStep::inlined_temps`. The info diagnostic `job_temp_table_inlined` on the reading table names them and says why. To give them hops, supply a snapshot that lists the source.

**Real tables built in the script.** A table in a real dataset that the script creates and then fills is one step:

- `CREATE TABLE ds.t (a INT64, …)` followed by an `INSERT` or `MERGE`: the step's SQL keeps the `CREATE`, so an `INSERT` without a column list maps by position.
- `CREATE TABLE ds.t AS SELECT …` followed by further `INSERT … SELECT`s, `MERGE`s or `UPDATE`s, up to the next `CREATE`, `DROP` or `TRUNCATE` of the table: the statements are read together as one query, so every fill is a source. `statements` lists every one of them in order. A `MERGE` or `UPDATE` in the group is read as the fills it equals, and its `ON` condition and `THEN DELETE` clauses are the step's row scope.
- Fills of a table the script did not create (no `CREATE` before them) stay one step per statement. Each is a writer of the table, and the table's lineage is their union.

**Where each table was built, and whether it is gone.** Every job model, `JobStep` and `TraceHop` carries:

- `statements`: the script statements (1-based) that build the table, from the defining `CREATE` to the last fill. The last one is also `JobStep::statement`.
- `lifecycle`: `TableLifecycle::Persistent`, `Temporary` (a temporary table), or `Dropped`. `Dropped` means a later statement of the same script drops the table with `DROP TABLE` and nothing fills it again. A `DROP TABLE IF EXISTS` before the `CREATE` does not count.

A dropped table keeps its model, so a job loaded later that reads it still resolves to the script that built it, flagged `dropped`. That works only when the building script is in the loaded job history. `lineage_report` rows and the full report's `node_provenance` show `job_id`, `step`, `statements` and `lifecycle` for job models.

```rust
use kumosql::pipeline::{job_sql, ColumnRef, Pipeline};

let jobs = job_sql::read_job_history("jobs.jsonl")?;
let pipeline = job_sql::with_jobs(&Pipeline::default(), &[jobs]);
let trace = pipeline.trace_column(&ColumnRef::new("proj.marts.orders", "amount"));
for hop in &trace.hops {
    println!(
        "{} job={:?} statements={:?} {}",
        hop.column, hop.job_id, hop.statements, hop.lifecycle
    );
}
```

This is all read from the job text you load. Nothing is run, and nothing contacts BigQuery.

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

On the command line, `kumosql lineage --project DIR` takes `--root` and `--table-statuses`.

A lineage table built from job history needs three answers for each column: why it is incomplete, what writes each table, and where lineage is meant to end. These APIs give them. They read the loaded pipeline only. Nothing contacts BigQuery.

To get the whole table in one call, with one row per table, writer and column and one row per referenced table, ready to write as JSON, JSON lines or CSV, see [Warehouse column lineage from job history](warehouse-lineage.md). To compare a staged table of what jobs read (job, table, column, user, time) with the repository, see [Compare a job-lineage table with the repository](job-lineage-compare.md).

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

- each column whose inputs are unknown, or only partly known: a value from a function that [reads tables in its body](scalar-udfs.md#when-a-call-is-left-as-written) is traced to the arguments of the call, with the reason `udf_reads_tables`;
- each end that is not complete (see roots below);
- each model whose row filters could not be worked out, as `filters_unknown`. Its values are traced, so `complete()` stays true for this gap.

`ColumnTrace::to_json` and each `Pipeline::lineage_report` row add `kinds` (kind codes) and `reasons` (raw codes). Both are sorted, and both are empty when there is no gap. `complete` is unchanged. A trace's JSON also has `gaps`, one row per gap.

`IncompleteKind::from_reason` sorts any reason code into a kind. Only the part before the first `:` counts. Case, spaces and dashes are ignored. A code it does not know is sorted by its words (`dropped`, `missing`, `writer`, `star`, `temp`, …). Failing that, it becomes `Other` with the code kept. It never fails.

| Kind code | Reason codes |
| --- | --- |
| `filters_unknown` | `filters_unknown` |
| `unexpanded_star` | `unexpanded_star` |
| `unknown_column` | `unknown_column`, `not_written`, `not_stated` |
| `unresolved` | `unresolved_column`, `ambiguous_column`, `ambiguous_reference`, `untraceable_source`, `qualify_error`, `nested_field`, `unnest_element`, `pattern_variable_shadows_column`, `unknown_reads`, `job_destination_ambiguous` |
| `insert_columns_unknown` | `insert_target_columns`, `insert_column_count_mismatch` |
| `temporary_table` | `temporary_table` |
| `dropped` | `dropped`, `dropped_table`, `dropped_in_script`, `table_dropped` |
| `source_missing` | `source_table_missing`, `source_missing`, `table_missing` |
| `opaque_view` | `opaque_view`, `view_definition_unreadable` |
| `unparsed_model` | `unparsed_model`, `unparsed`, `parse_error`, `unparsed_operation`, `no_query`, `skipped_statements`, `lineage_error`, `job_sql_unread`, `sql_unread` |
| `call_not_inlined` | `job_call_not_inlined`, `call_not_inlined` |
| `dynamic_sql` | `dynamic_sql`, `dynamic SQL text` |
| `template` | `unresolved_template`, `template_columns`, `masked_expression` |
| `unsupported_sql` | `table_function`, `recursive_cte`, `too_deep`, `pipe_operator`, `match_recognize`, `match_recognize_partition`, `udf_not_modeled`, `udf_reads_tables`, `table_function_unread`, `unsupported_source`, `set_operation_width`, `by_name_set_operation` |
| `time_limit` | `lineage_skipped` |
| `no_producer` | `no_producer`, `no_writer`, `no_writer_in_window`, `job_writer_missing` |
| `multiple_writers` | `multiple_writers`, `writers_unresolved`, `job_writer_ambiguous` |
| `writers_untraced` | `job_writer_untraced`, `untraced_operation`, `writers_untraced`, `writer_untraced`, `no_query_text`, `not_found_in_sql`, `not_traced` |
| `cycle` | `cycle` |
| `other` | any other code. Notes that are not gaps (`job_writers_unioned`, `job_sql_loaded`, `project_model`, `runs_folded`, `script_summary`, `external_tables`) stay `other`. |

### Roots

A `RootSet` names the tables lineage is meant to end at, such as raw landing tables. An entry is an exact table (`proj.raw.orders`) or a pattern. In a pattern, `*` matches any run of characters, dots included, and `?` matches one character. So `proj.*` covers a project and `proj.raw.*` covers a dataset. Matching ignores case and backticks. A name with fewer than three parts is matched after adding the pipeline's default project and dataset.

`Pipeline::trace_column_with` traces like `trace_column`, with these differences:

- A column of a root table ends the trace. It is never expanded or unknown, even when a model builds the table or it is an opaque view. The asked column itself is always traced.
- Every column the trace ends on gets a `SourceEnd` in `ColumnTrace::ends`: `root`, `declared`, `no_producer`, `writers_untraced`, `multiple_writers`, `dropped` or `source_table_missing`.
- Only `root` and `declared` ends are complete. An end that nothing loaded writes, and that is not a root or declared, is a `no_producer` gap, so `complete()` is false.
- `ColumnTrace::roots_reached` lists the root tables reached. The JSON adds `ends` and `roots_reached`.

`ProjectSnapshot::trace_column_with` does the same in a [project session](project-session.md). `Pipeline::lineage_report_with` gives the `lineage_report` rows traced this way. A row adds `roots_reached` when it reached a root. `trace_column` and `lineage_report` do not classify ends and are unchanged.

### Table status

`Pipeline::table_statuses(&roots)` gives a `TableStatus` for every table the pipeline references. That includes each model that builds a table, each declared source, each table loaded jobs write, and every table a model reads or a statement writes. A status has:

- `kind`;
- `writers`, one `TableProducer` per model or job writer. Each has its model, job id, step, statement kind and latest end time. `traced` says whether its lineage is part of the table's, and `gap` gives the `WriterGap` code when it is not. `Pipeline::table_writers` has the full detail of job writers.
- `readers`;
- `root` and `declared` flags;
- `notes`, the codes that set the status.

When more than one kind applies, the first in this list wins:

| Kind | Meaning |
| --- | --- |
| `root` | Matches the roots. Writers are still listed. |
| `dropped` | A loaded script builds the table and later drops it (`TableLifecycle::Dropped`), or a diagnostic on it sorts as `dropped`. Its lineage is kept. |
| `temporary` | A script temporary table (`TableLifecycle::Temporary`). Its lineage is kept. |
| `produced` | A model or a traced job writer writes it. |
| `missing` | The warehouse schema snapshot shows the table does not exist (`Pipeline::missing_source_tables`), or a diagnostic on it sorts as `source_missing`. |
| `writers_untraced` | Loaded jobs write it, but none of their writes could be traced. |
| `multiple_writers` | A diagnostic on the table sorts as `multiple_writers`. |
| `opaque_view` | A view whose definition is not loaded (see [`--views`](cli.md#views-defined-outside-the-project)). |
| `declared` | Declared by the project, and no loaded job history reports its writer missing. |
| `no_writer_in_window` | Referenced, but nothing loaded writes it. For job history, no job in the loaded time window wrote it. |

Other analyses can add statuses with a diagnostic on the table key whose code sorts as `dropped`, `source_missing`, `writers_untraced`, `multiple_writers` or `no_producer`. Trace ends use the same signals.

## Dependency cycles

The `cycle` diagnostic marks the models of a strongly connected component of the dependency graph, and only those. A model that reads a cycle, or that a cycle reads, is ordered and traced like any other: it keeps its lineage, and it is not in `cyclic_models()`. The members of a cycle are ordered together, by name, after everything they read, and the models that read them follow. The diagnostic's message names the class and the path, for example `dependency cycle between models (true_cycle: a -> b -> a)`.

`Pipeline::cycle_report()` (`kumosql_pipeline::cycles`; `cycle_details` in `kumosql pipeline-graph` and `cycles` in `kumosql untangle`) explains each cycle:

- `edges`: in order. An edge says `model` depends on `depends_on`; the next edge starts where this one ends and the last one returns to the first model.
- `origins` of each edge: `ref` or `resolve` (a call in the SQL), `config_dependency` (an entry of `dependencies`), `pre_operation` or `post_operation`, `incremental_self_reference` (`${self()}` in an incremental table) or `sql_read` (the table is read by name). Each has the `file` and the 1-based `line` when the model's source text is known. A model read from a compiled graph, a job or inline SQL has no source text, so its origins carry no line.
- `class`: `incremental_self_reference` (an incremental table reading its own rows), `assertion_ref` (an assertion is in the loop), `operations_dependency` (the loop exists only through a pre- or post-operation, or an operations action is in it) or `true_cycle`. Anything but `true_cycle` is benign and listed under `benign`, apart from `cycles`. A model that reads itself is listed too, though it has no `cycle` diagnostic.

Cycles are found with Tarjan's algorithm and listed in a fixed order. A component can hold very many simple cycles, so at most 8 are listed for each (the shortest first), each with at most 24 edges (`edge_count` is the full length, `edges_truncated` says edges were cut). A component with more cycles than listed appears under `capped`, and `limits` repeats the bounds.

## Every writer of a job-built table

On the command line, use `kumosql lineage --project DIR --jobs FILE --writers TABLE`.

A table loaded from job SQL can have several writers: two scheduled queries that append to it, a backfill, or a `CREATE OR REPLACE` followed by later `MERGE`s. `job_sql::with_jobs` traces every writer.

- The table's model is built from one writer. A `CREATE`, a scheduled query's destination, or a copy comes first. Otherwise the writer with the latest run is used. The model's `job_id` and `job_step` name that writer.
- Every other writer is traced into the same table. The table's lineage in `explain_lineage` is the union of all writers. A reader of the table depends on every writer's sources.
- `Pipeline::trace_column` has one hop per writer that writes the column. Each hop's `job_id` and `step` name its writer.
- `INSERT … SELECT`, `MERGE` and `UPDATE … SET … FROM` give column lineage. A table that only these statements write still gets a model. An `UPDATE` is read as the `MERGE` it equals, so it writes only the columns it sets.
- An `INSERT` without a column list is mapped to the table's columns by position. Those columns come from an earlier writer's `CREATE … AS SELECT`, a `CREATE TABLE t (…)` in a loaded job, or the declared schema (`LoadOptions::source_schema`).
- `DELETE … WHERE` and a `MERGE`'s `WHEN … THEN DELETE` clauses are row-scope filters with effect `excludes_rows`. They are added to the writer's columns, the table's column lineage and `model_filters`. A `MERGE`'s `ON` condition is listed as a `matches_only` row scope. A job that only deletes rows is a writer with step `0` and no columns. Its filters apply to every writer.

`Pipeline::table_writers(table)` returns a `TableWriterReport`:

- `writers`: each traced writer as a `WriterLineage`. It has the job id of its latest run, `step`, `statements` (the script statements that build the table in this writer), `statement_kind`, `runs`, `first_run`, `last_run`, `last_end_time`, its own `ColumnLineage` per column, and its `row_scope` filters.
- `untraced`: known writers with no lineage, each with a `WriterGap` reason: `no_query_text`, `sql_unread`, `call_not_inlined`, `dynamic_sql`, `not_found_in_sql` (the history says the job wrote the table, but its SQL does not), `not_traced` (the statement was read but did not trace), or `project_model`.
- `writers_total` and `writers_traced`. When they differ, the table's lineage leaves out what the untraced writers write. A trace through the table then lists the column in `unknown` with reason `job_writer_untraced`.

`Pipeline::writer_lineage_report()` gives one JSON row per writer and column, each stamped with the writer's job id, step, run count and end time.

```rust
use kumosql::pipeline::{job_sql, Pipeline};

let jobs = job_sql::read_job_history("jobs.json")?;
let pipeline = job_sql::with_jobs(&Pipeline::default(), &[jobs]);
if let Some(report) = pipeline.table_writers("proj.staging.orders") {
    for writer in &report.writers {
        println!("{} ended {:?}", writer.writer.job_id, writer.writer.last_end_time);
    }
    if report.writers_traced < report.writers_total {
        println!("{} writer(s) not traced", report.writers_total - report.writers_traced);
    }
}
```

Job-history times are read from `creation_time`, `start_time` and `end_time`, flat or nested as in the jobs API (`statistics.endTime`). RFC 3339 text, BigQuery's `2026-11-01 06:05:00.123 UTC` and `+00` forms, and epoch seconds, milliseconds or microseconds are all read. They are kept as RFC 3339 in UTC with microseconds. `job_sql::normalize_timestamp` does this conversion. Runs of one scheduled query still fold into one writer. That writer keeps the latest run's job id and end time. Dry runs and failed jobs are not writers.

A job-history row with no query text still counts as a writer of the table in its `destination_table`. A script that writes a table through a child job, when its SQL shows no such statement, counts the same way. This happens with a `CALL` that was not inlined or with dynamic SQL. These writers are listed in `JobSet::unread` and `JobScript::observed_writes`.

Diagnostics:

- `job_writers_unioned` is an info note: the table has several traced writers. In earlier releases this case was `job_writer_ambiguous`, and lineage stopped at the table.
- `job_writer_untraced`: some known writers could not be traced. It names each job and reason, never the SQL.
- `job_writer_ambiguous` now means only that the project's own model builds the table. The model is kept, and the job writers are listed as untraced with reason `project_model`.

`DELETE` and `MERGE` statements inside an inlined procedure body are row scope too, numbered by the `CALL`'s statement. A `DELETE` or `MERGE` of a temporary table is row scope of that table's model.

Limits: an `UPDATE` with bare column names from its `FROM` tables resolves them as the `MERGE` would.

## Production schedules

On the command line, use `kumosql schedules`.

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

On the command line, use `kumosql policy-tags`.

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
- Every `project-checks` finding has the project-relative `file` of its model when it has one (forward slashes). `--format sarif` and `--format markdown` use it with the `join_key` line to put each finding at the `.sqlx` file and line; see [Markdown and SARIF for pull requests](ci-output.md).
- `pipeline::join_types` backs the `join_key_type_mismatch` check of `project-checks`. It resolves both sides of each `JOIN ... ON` equality, `USING` column, `IN (SELECT ...)` and equality inside an `EXISTS (SELECT ...)` to a table, column and type, and flags `type_mismatch` (different types that do not coerce, an error), `implicit_coercion` (different types the engine coerces, such as `INT64` and `FLOAT64`, or a string literal against a date column) and `one_sided_cast` (a `CAST` or `SAFE_CAST` on one side only). A cast on both sides to the same type is not flagged, and neither are equal types. Each finding has a `join_key` member with both sides (`table`, `column`, `type`, `type_source`, `cast_to`), the model's `file` and the 1-based `line` of the condition (found by matching the condition in the file text; `null` when the file is unknown or the condition holds a `${...}` interpolation). `type_source` is `declared` (a typed `--schema` table or `CREATE TABLE`), `schema_snapshot` (an `INFORMATION_SCHEMA.COLUMNS` export in CSV, JSON array or JSON lines, or a table labeled `snapshot`) or `inferred` (derived through the models and CTEs above). A comparison with a side whose type is unknown, including any table whose columns are only `inferred_from_usage`, is skipped, never guessed, and produces no note. Pass `--schema FILE` to give the types; everything runs offline.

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

## Column lists from a snapshot or from usage

One `--schema` option reads three kinds of column list, and every command that takes it says which kind a table's list was:

- `declared`: a table map, table metadata or `CREATE TABLE` DDL written by a person;
- `snapshot`: `INFORMATION_SCHEMA.COLUMNS` rows (CSV, a JSON array or JSON lines), complete as of the export;
- `inferred_from_usage`: columns derived from how a project reads a table (`kumosql infer-schema`). Never complete.

A table object in a schema file may name its kind with `"column_source"`; a snapshot is recognized by its rows. `lineage --compiled-graph` and `transforms` report `column_lists`: for each source table whose columns they used, `{table, column_source, complete, columns}`, so a reader knows whether a star was expanded from a declaration or from a snapshot taken at some earlier time. A partial list (`inferred_from_usage`) is listed with `complete: false` and is never used: a `*` over the table stays unexpanded, no loader expands it into a new model, and a proof does not read it as "exactly its declared columns".

Inference (`kumosql_pipeline::schema_infer::infer_source_schemas`) collects the columns of each source table from every model that reads it. `confidence` is `high` when every reading names its columns and each resolved, `low` when a `*` reads the table or a column did not resolve. The same call builds the existence check (`existence_check_sql`), a single read-only `SELECT` over the dataset's `INFORMATION_SCHEMA.COLUMNS` that lists the expected columns the table lacks. Identifiers are quoted and literals escaped; the text passes `validate_readonly_query`. Nothing is sent anywhere: the caller decides whether and where to run it.

A complete list may also name a model. When the model's own query leaves its columns unknown (a `*` over a table nobody lists, templated or unreadable SQL), column lineage ends at the model, as at a base table: table profiles and metric definitions read its columns as `col:project.dataset.model.column`. A column the query computes keeps its own formula, and a column the list does not name stays unknown. A list and a reference that differ only by the project (`raw.orders` and `proj.raw.orders`) name the same table when the project is the default one or none is set.

### Column maps

Catalog and profiling tools often write a table's columns as a map keyed by column name rather than as a list. `--schema` (and `kumosql_api::load_schema`, `load_schema_input`, the Python `schema` and `schema_text` arguments, and `mcp call`) reads that shape too, in JSON or YAML:

```json
{
  "project.dataset.orders": {
    "description": "One row per order.",
    "columns": {
      "order_id": {"type": "STRING", "mode": "REQUIRED", "description": "..."},
      "amount": {"type": "NUMERIC", "mode": "NULLABLE"},
      "items": {"type": "RECORD", "mode": "REPEATED", "fields": {"sku": {"type": "STRING"}}},
      "note": "STRING"
    }
  }
}
```

- A column is an object or a type name. `type` is a BigQuery type; the legacy names `INTEGER`, `FLOAT` and `BOOLEAN` read as `INT64`, `FLOAT64` and `BOOL`, and `RECORD` as in BigQuery table metadata. `mode` is `NULLABLE`, `REQUIRED` (not null) or `REPEATED` (an array), in any case. A `RECORD` or `STRUCT` lists its `fields` as a map of the same kind or as a field list.
- `description` and any other key, on a table or a column, is ignored. A table may still carry `column_source`.
- Columns keep the order of the file, so a `SELECT *` over the table expands in that order.
- One document may mix column maps with field lists. A table with both a `fields` list and a `columns` map reads its `fields` list, as before.
- The shape is recognized only when a table's `columns` is an object, which no other shape allows, so every schema file that loaded before loads the same way.

A malformed column map is a `bad_schema_file` error that says what is wrong (a column that is neither an object nor a type name, a `type` that is not a string, an unknown `mode`, `fields` that are neither a map nor a list, an empty or repeated column name, a table with no column list, records nested more than 15 levels). The CLI and API message names no table, column or value; `kumosql_pipeline::schema_file::SchemaFile::parse` also names the table and column path.

## Resolve columns against a warehouse schema snapshot

Lineage built from loaded SQL knows the columns of the tables that SQL writes. It does not know the columns of other tables, such as raw tables or tables another team's jobs write. Then an unqualified column next to such a table stays `unresolved_column`, a `SELECT *` over it stays `unexpanded_star`, and an `INSERT` without a column list stays `insert_target_columns`.

Export the warehouse's columns once and supply them. Run this in BigQuery yourself and save the result as a JSON array, JSON lines or CSV:

```sql
SELECT table_catalog, table_schema, table_name, column_name, ordinal_position, data_type
FROM `my-project.region-us.INFORMATION_SCHEMA.COLUMNS`
```

A per-dataset export (`my-project.my_dataset.INFORMATION_SCHEMA.COLUMNS`) and a `COLUMN_FIELD_PATHS` export also work. Each row needs `table_catalog`, `table_schema`, `table_name` and `column_name`. `ordinal_position` sets the column order. Other fields, such as `is_nullable`, are ignored. Pseudo-columns (`is_system_defined` or `is_hidden` = `YES`) and nested struct fields are left out.

```rust
use kumosql::pipeline::job_sql::{read_job_history, with_jobs};
use kumosql::pipeline::loader::read_information_schema_columns;
use kumosql::pipeline::{ColumnRef, Pipeline};

let snapshot = read_information_schema_columns("columns.csv")?
    .with_captured_at("2026-12-01T06:00:00Z");
let base = Pipeline::default().with_warehouse_schema(snapshot);
let pipeline = with_jobs(&base, &[read_job_history("jobs.jsonl")?]);
let trace = pipeline.trace_column(&ColumnRef::new("proj.mart.sales", "revenue"));
```

You can also attach it with `LoadOptions::with_warehouse_schema` when you load a project, or with `Pipeline::set_warehouse_schema`. A job pipeline keeps the snapshot of the pipeline it starts from. Reading and resolving are local. Nothing contacts BigQuery.

What changes:

- An unqualified column resolves to the one input table that has it. If two inputs have it, the column stays `ambiguous_column`.
- A `SELECT *` over a listed table expands to its columns.
- An `INSERT` without a column list into a listed table maps the selected columns to the table's columns by position. If the counts differ, the output is one `*` entry with reason `insert_column_count_mismatch`, and the model has a diagnostic of that code.
- A table the snapshot does not list, in a dataset it covers, does not exist. Columns read from it are `unknown` with reason `source_table_missing`, and the model has a `source_table_missing` diagnostic naming the table. `unknown_column` still means the table exists but lacks the column. `Pipeline::missing_source_tables()` lists the missing tables per model.

A snapshot covers the datasets it has rows for. It says nothing about other datasets, so tables there stay as before. Call `WarehouseSchema::cover_dataset("proj.empty_dataset")` to cover a dataset with no tables. A `dataset.table` name without a default project is covered only when the snapshot covers one project. A table a loaded model or job writes is never missing.

Which columns win, in order:

1. The output columns of a loaded model or job step that writes the table.
2. The column list of a `CREATE TABLE t (a INT64, ...)` in loaded SQL. This includes an earlier statement in the same job script or another loaded script.
3. Columns you declared (`source_schema`, DDL, declarations).
4. The snapshot.

The snapshot shows the schema when you exported it. A job may have run against an older schema, so a script's own `CREATE` wins. `Pipeline::schema_expansions()` lists, per model, each `*` expanded and each `INSERT` mapped by position. Each entry has the table, the columns used, and an `origin`: `model`, `script`, `declared` or `snapshot`. A `snapshot` entry also has `captured_at` when you set it, so you can show "expanded from the schema as of …".

## Duplicate definitions

Two files that define the same table are a stale copy or an unfinished migration. The loader keeps one and reports `duplicate_model` on the file it kept; the message names both files: `<kept> was kept because it was loaded later (the last definition of a table wins) and <earlier> was replaced`. The rule is `last_loaded_wins`: plain `.sql` files load first, then `.sqlx` files, then JavaScript actions, each in path order, and the definition read last replaces the earlier ones.

`kumosql duplicate-drift <project-dir>` (Python `kumosql.duplicate_drift`, Rust `kumosql_refactor::duplicate_drift`) answers how the copies differ. Each group (one table) lists every file in load order with its role (`kept` or `replaced`) and the SHA-256 of its text, the kept file and the rule, and one pair per replaced file compared with the kept one. A pair is classified by the strongest relation that holds:

| Class | `how` | Meaning |
|---|---|---|
| `identical` | `byte_identical` | The two files hold the same text. |
| `equivalent` | `normalized_equal` | The text is the same after layout, comments and the case of SQL keywords and function names are set aside. Strings, numbers, table and column names, and everything inside `{ }` compare as written. |
| `equivalent` | `proved_equivalent` | The settings are the same and the prover proved the two queries return the same rows, with nothing beyond the proof assumed (the default admission policy). |
| `drifted` | `settings_differ` | A setting differs (table type, partitioning, clustering, tags, description, `disabled`, assertions, operations); `settings_differ` names them. |
| `drifted` | `queries_differ` | The queries differ. `proof` is `not_equivalent` when the prover showed it and `unknown` when it could not decide (including a timeout, a computed expression and an incremental table); an undecided pair is never reported as equivalent. |

A drifted pair carries a unified diff of the two files (replaced, then kept; cut after 400 lines, then `diff_truncated`) and, when both queries have known output names, the names only one side has (`columns`). A group has the class of its worst pair. The `summary` counts groups by class; `drifted_undecided` counts the drifted groups where no pair is certain to differ (the prover neither proved nor refuted, and no setting differs).

The command reads the project and runs the prover on each text-different pair (`--timeout-seconds`, default 30, limits each call). It writes nothing. The diff holds the text of the files you asked about, so treat the output like the files themselves. Only definitions read from files are compared.
