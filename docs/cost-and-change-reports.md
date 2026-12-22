# Cost and change reports

## Workload and measured costs from inline SQL

For a Dataform project and an exported job history, use `kumosql workload`, `kumosql model-costs` and `kumosql measured-savings` (see [job history reports](cli.md#job-history-reports)). In Rust, pass named queries and observed jobs directly. These calls run locally in memory, without project files, a workspace, or warehouse access.

```rust
use kumosql::refactor::{costs::{self, ObservedJob}, workload::workload_sql};

let models = [("events", "SELECT 1 AS id"), ("daily", "SELECT id FROM events")];
let jobs = [ObservedJob::write("daily", 80), ObservedJob::read("daily", 20)];

let usage = workload_sql(models, &jobs);
assert_eq!(usage.nodes["daily"].builds.jobs, 1);
assert_eq!(usage.nodes["daily"].reads.jobs, 1);
let costs = costs::attribute_costs_sql(models, &jobs);
assert_eq!(costs.nodes["daily"].bytes_billed, 100);
let report = costs::build_cost_sql(models, &jobs);
assert_eq!(report["totals"]["attributed"], 100);
```

Choose the suffix for the first argument. All three operations take a slice of jobs as the second argument.

| Input | Workload | Cost attribution | JSON report |
| --- | --- | --- | --- |
| `(name, sql)` pairs | `workload_sql` | `attribute_costs_sql` | `build_cost_sql` |
| SQL query or script | `workload_script` | `attribute_costs_script` | `build_cost_script` |
| `(name, sqlx)` pairs | `workload_sqlx` | `attribute_costs_sqlx` | `build_cost_sqlx` |

A single bare query gets the name `query`. A script can declare a source with `CREATE TABLE events (id INT64)` and define a model with `CREATE VIEW daily AS SELECT id FROM events`. SQLX helpers return a `Result` and resolve `config` and `ref()` together. Supply unique action names without paths or extensions. Use the resulting table keys in job records, including any schema set by SQLX.

For example, a read of both a view and its underlying table counts once against the view.

```rust
use kumosql::refactor::{costs, workload::workload_sqlx};

let actions = [
    ("events", "config { type: 'table' }\nSELECT 1 AS id"),
    ("daily", "config { type: 'view' }\nSELECT id FROM ${ref('events')}"),
];
let jobs = costs::parse_jobs(
    r#"[{"referenced_tables":["events","daily"],"total_bytes_billed":20}]"#,
).unwrap();
let usage = workload_sqlx(actions, &jobs).unwrap();
assert_eq!(usage.nodes["daily"].reads.jobs, 1);
assert_eq!(usage.nodes["events"].reads.jobs, 0);
```

For exported history, use `costs::parse_jobs(text)` for JSON arrays or JSON Lines, `costs::parse_jobs_csv(text)` for CSV with a header, or `costs::jobs_from_records(&rows)` for JSON values. Supply destinations or referenced tables explicitly. SQL alone cannot establish measured cost. Missing or unreadable billed bytes count as unmeasured, while a recorded zero counts as measured.

The helpers derive the window from job times and report billed bytes using the default target labels. For a custom window, label keys, or price per TiB, pass an in-memory `Pipeline` to `workload::workload`, `costs::attribute_costs`, or `costs::build_cost` with the desired options.

## Change reports

### Cost figures

`change-report` and `ci-check` show a cost for each changed model from one of two sources:

- **Figures you have.** `--costs FILE` is a JSON object from model to cost, for example `{"shop.daily": {"basis": "measured", "before": 5, "after": 2.5}}`. The `basis` is `measured`, `estimate` or `upper_bound`, and at least one of `before` and `after` is needed. Name the model by its key (`schema.name`, or the full path). Models that did not change are ignored, and a file that names no model of either project is an input error. The figures become the `cost` of the change. In Rust, this is `ReportOptions::costs`.
- **An estimate.** `--stats`, `--dry-run-bytes` and the rate flags give each change a `cost_estimate`; see [cost estimates](cost-estimates.md).

The comment of `ci-check` shows your figure when there is one, else the estimate in money or, without a rate, in bytes.

### The report in Rust

Load the base and proposed projects as `kumosql::pipeline::Pipeline` values. Pass them to `kumosql::refactor::change_report::build_change_report` with `change_report::ReportOptions`. The report combines available evidence about changed definitions, output behavior, downstream consumers, and cost.

To compare git revisions of a local repository, read each with `kumosql::pipeline::git_snapshot::Repository` (read-only `git` subprocess, committed files only) and load the files with `loader::load_from_bytes_with_gaps`. Set `ReportOptions::base_texts` and `head_texts` to the decoded file texts so the raw text of each model is compared, as it is for folders. The `kumosql change-report` command does this; see [comparing git revisions](cli.md#comparing-git-revisions).

The CLI change report also lists `metric_consistency.findings`, computed with `kumosql_analysis::metrics::metric_consistency_changes(&base, &head, &options)`: a new member of a cluster of look-alike metrics, or a member whose definition now diverges from the rest of its cluster, each naming the cluster and the new kinds of difference. See [in a change report](metric-consistency.md#in-a-change-report).

Use `kumosql::refactor::costs` to process saved BigQuery job records. Use `kumosql::refactor::ci_check::build_check` for a structured check and `render_comment` for a Markdown review comment.

Each change's `consumers` lists the readers of the changed model, transitively: `models` and `assertions` apart, both sorted. `complete` is `false` whenever the list may miss a reader, and `incomplete_reasons` then says why, as sorted `{code, affected}` entries: `code` is a diagnostic code that blocks impact analysis (`parse_error`, `unknown_reads`, ...) or `low_confidence_edge`, `unresolved_observed_reads`, `unattributed_observed_reads` or `unknown_model`, and `affected` names the actions it concerns, never their SQL. A model of a pipeline loaded with a compiled graph (`Pipeline::compiled_keys`) is verified on the graph's SQL in `Model::sql`, not on the raw file, whose template syntax the verifier cannot read. An action the graph lists with its dependencies does not by itself make `complete` false when only its SQL could not be parsed: the graph already says what it reads. An action with no declared dependencies, or one read from raw files, still does.

A change to how a model runs is reported even when its full-refresh query is unchanged. `definition_changed` names each changed part: `disabled`, `pre_operations`, `post_operations`, and for an incremental table `incremental_query`, `incremental_pre_operations`, `incremental_post_operations`, `merge_key`, `update_partition_filter` and `incremental_settings`. The comparison reads the loaded models, so it works the same for SQLX folders, in-memory files and compiled graphs. When any part changed, a proof or planner check of the query text is not presented as verification: the label is `unproven` and the reason names the parts without quoting their SQL.

### Change classes

Each modified model carries exactly one `class` and the `class_evidence` for it, so a reviewer sees the category before the verification label. Added and removed models have no class.

| `class` | Meaning | Evidence |
| --- | --- | --- |
| `config_only` | The description, tags, assertions or column docs changed and the query is identical after normalization (layout and keyword case aside). Nothing else changed: not the resolved output, the execution settings, partitioning, clustering or policy tags. | `changed` (which of `description`, `tags`, `assertions`, `column_docs`), `sql: identical_after_normalization`, `prover_run: false` |
| `refactor` | The query changed, the verification label is `proven` and the proof was admitted under the active admission policy. | `proof_methods`, `assumption_categories` (`universal`, `execution`, `data`, `user`), `assumptions`, `admitted` |
| `behavior_change` | A difference is established, not merely unproven: the prover witnessed a difference, the difference surface is exact, the output columns moved, or an execution setting changed (`disabled`, an incremental setting, operations, `kind`). | `bases` (`counterexample`, `difference_surface`, `output_columns`, `execution_settings`), `affected_columns`, `affected_rows`, `predicate_changes` (each `WHERE`, `HAVING` or `QUALIFY` before and after), `difference_surface`, `definition_changed` |
| `unclassified` | Nothing establishes either that the behavior is kept or that it changed. An unproven change with no evidence of a difference is always `unclassified`. | the typed `unknown_reason` of the verification, and `predicate_changes` when a predicate reads differently |

A `difference_surface` basis means every row satisfying the surface predicate is treated differently. The search reads the query text without declared column types, so it does not check that such a row can exist: for an integer column, `amount > 10` against `amount >= 11` gives a surface no row satisfies. Read that basis as the condition under which the results differ, and a `counterexample` basis as a witnessed difference.

A config-only change never runs the prover or the difference search: its verification label is `unchanged` with no checks, and `prover_run` is `false`. A config edit made together with a query change is classified by the query change. A change to `dependencies` alone is `unclassified`, since the report cannot say what a different run order does. `ReportOptions::prover_runs` takes an `AtomicUsize` that counts the runs of the prover and of the difference search, so a caller can verify that.

`predicate_changes` and `difference_surface` quote SQL from the caller's own models; `kumosql ci-check` leaves them out and keeps the class. The difference search is bounded: only the first 25 unproven models of a report are searched for a difference surface, and a model past the limit is classified on its other evidence.

`kumosql change-report` also gives a modified model `except_when` when the search finds a condition that covers every difference but may cover more rows than differ: `sql`, the `tables` whose columns it reads, a `description` and `exact: false`. Rows outside the condition are treated the same by both versions. An exact condition is `class_evidence.difference_surface` instead. For two queries outside a project, use `kumosql difference`.
