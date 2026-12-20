# Changelog

## Unreleased

### New

- **Semantic parity expands wildcards and types every unknown.** `semantic-parity` expands `*`, `t.*`, `* EXCEPT (...)`, `* REPLACE (expr AS col, ...)` and their qualified forms to explicit columns, in schema order, before it compares, on the legacy side, the replacement and the star fact and dimension queries. Without the schema, or when `EXCEPT` or `REPLACE` names a column the schema lacks, the result is `unknown` with `missing_schema` and the column named, not a guess. Input problems are typed where they are found, not as `missing_rule`: `unsupported_syntax` (set operation, `QUALIFY`/`LIMIT`, a wildcard that cannot be expanded), `invalid_request` (empty query, a column mask that selects nothing, a star dimension without `join_keys`, a contradictory wildcard) and `statement_mismatch` (several statements, or not a query). See [semantic-parity: wildcards](docs/cli.md#semantic-parity-wildcards).
- **`to-sqlx` accepts comment banners and keeps header comments.** A dash banner such as `-- ----------` or `--------------------` is an ordinary line comment, and `---` inside a string or block comment is ordinary text; only a line that holds just `---` is rejected as a separator. Comments before a `CREATE ... AS` statement now follow the `config` block of the generated `.sqlx` file instead of being dropped.
- **`assertions --documented-keys` explains an empty scan.** When documents were scanned and none holds a `keys:` block, the `kumosql/assertions/v1` document has a `hints` entry (`no_documented_keys`, with the number of files scanned and the expected block shape). It is absent when at least one block was found.
- **Metric consistency worked example.** [`docs/metric-consistency.md`](docs/metric-consistency.md) now opens with an overview of the pipeline (definition, candidates, diff, proof, report; what is and is not a proof; offline and read-only) and a worked example on a small project with a refund rate drifted in three models, with the real output of `kumosql metrics consistency` and `metric-diff`. The project is a test fixture checked end to end through the library and the CLI, with a negative variant (forms of one meaning: no divergence, the gate stays quiet).
- **Metric consistency report, acknowledgements and a CI gate.** `kumosql metrics consistency` ranks the metric clusters by consumer reach x difference severity x candidate confidence (every ranking input shown for every cluster), suggests a canonical member and diffs every other member against it; `--prove` adds the `metric-proof` verdict without upgrading an `unknown`; `--format markdown` (at most 60,000 characters, with `--json-link`) and `--format sarif` render it. `kumosql metrics acknowledge` records an intended difference as a dated crosswalk `differs` entry: the pair is `acknowledged` and never fails a gate, and with `--max-age-days` (or `metrics.acknowledgement_max_age_days`) an old entry is `stale_acknowledgement` and no longer suppresses. `--baseline FILE --fail-on new-metric-divergence` exits with the new status 3 when a divergence is new. `change-report` adds `metric_consistency.findings` for new or diverging cluster members, and the MCP tool `metric_consistency` and the Python functions `metric_consistency` and `metric_acknowledge` expose the same. New schemas `kumosql/metric-consistency/v1` and `kumosql/metric-acknowledge/v1`. See [report, acknowledgements and CI](docs/metric-consistency.md#report-acknowledgements-and-ci).
- **BI calculated fields as metrics.** `kumosql metric-candidates --assets <workbook or folder>` and `kumosql_assets::bi_metrics` read the calculated fields of Tableau workbooks (`.twb`, `.twbx`) offline and write each as a metric definition: aggregate, `COUNTD`, `IF`/`IIF`/`CASE` conditions, ratios (Tableau's `/` is `NULL` on a zero denominator), scale, `ZN`, and data-source filters as a row scope (`PredicateOrigin::DataSourceFilter`). Fields resolve to warehouse columns through the data source's mapping and through the models it reads. They are clustered with the warehouse columns and with each other and compared with the metric diff. A formula that cannot be read (a level-of-detail expression, a table calculation, a parameter) is listed in `unparsed` with its reason, never dropped. See [BI calculated fields](docs/metric-consistency.md#bi-calculated-fields).

### Fixes

- **`change-report --compiled` verifies the compiled SQL.** A model the compiled graph defines is verified on its compiled SQL, not on its `.sqlx` file, so it is no longer reported as `masked_template`. The compiled overlay keeps the project's generated files and replaced definitions. `consumers` lists assertions apart from models: `consumers.models` no longer includes assertions, which are in `consumers.assertions`. When `complete` is false, `consumers.incomplete_reasons` gives each reason code with the actions it concerns, never SQL. A compiled action whose SQL cannot be parsed no longer makes every answer incomplete when the graph declares its dependencies. `resolution.assertions` counts the assertions among the resolved actions.

## 0.4.2

### Soundness fixes

- The prover no longer proves four kinds of non-equivalent pairs. A nested `INTERSECT` is never flattened, because its operands compare in their own supertype. An `ORDER BY`, `QUALIFY` or named window holding an aggregate keeps the grand total and is never read as empty. The SQLSolver backend refuses `FLOAT64`, `NUMERIC` and `BIGNUMERIC` values, which its integer arithmetic cannot decide.
- Statements that read a view (`DELETE … IN (SELECT … FROM v)`, `UPDATE … FROM v`, `MERGE … USING v`, `INSERT … SELECT … FROM v`) now check the view's body for nondeterminism. Before, a view calling `RAND()` was proven with no assumption.

### New commands and inputs

- **Command parity.** 34 more offline library operations are CLI commands, `kumosql-api` requests and Python functions, each with a strict JSON schema: SQL (`sql-complexity`, `sql-validate`, `sql-script`, `translate-duckdb`), the evaluator (`eval`), facts, contracts and the prover (`facts-propagate`, `contracts-admit`, `simplify-fd`, `ties`), pipeline and lineage (`pipeline-graph`, `impact`, `schema-change`, `project-checks`, `column-docs`, `coverage`, `warehouse-lineage`), analysis (`table-profile`, `duplicates`, `overlap`, `rollups`, `model-reuse`, `view-candidates`, `reconcile-sql`, `fingerprint-sql`, `key-check-sql`, `join-order`, `incremental`, `repeated-work`) and dry-run refactors (`ci-check`, `consolidate`, `shared-models`, `minimize`, `reduce`, `advisor`, which write no files).
- **Capabilities.** `kumosql capabilities` (`kumosql/capabilities/v1`) lists every command with its schema, `kumosql_api` function, library module, input formats and the optional features compiled in. See the [command map](docs/command-map.md).
- **Project config file.** A `kumosql.yaml` supplies argument defaults, so commands run with no arguments. Use `--config FILE` or `--no-config`, and run `kumosql config [--explain]` to see where each setting came from. A report that used a config file records its path and hash. See [configuration](docs/config.md).
- **Compiled Dataform input.** `--compiled FILE` on the project commands takes each action's resolved query and dependencies from the compiled graph, and each report counts what came from it.
- **Repository roots.** Every project command accepts a repository root and finds the Dataform project below it. Several candidates are an input error that lists them. Unreadable paths are named.
- **Git refs.** `change-report` and `untangle --compare` take a folder or a git revision for each side (`--base origin/main --head HEAD`), read through a local, read-only `git` subprocess.
- **Inferred source schemas.** `kumosql infer-schema` derives the columns a project reads from tables that no model writes and no schema lists. Column lists are labeled `declared`, `snapshot` or `inferred_from_usage`, and `SELECT *` over an undeclared source is handled.

### Verdicts and proofs

- **Typed unknown reasons.** Every unknown, unproven or incomplete result carries an `unknown_reason`: a closed code, where it happened (literals masked), and what would resolve it.
- **Assumption policy.** Each assumption has a category (universal, execution, data, user) and a stable code. `AssumptionPolicy` and `--admit … --data refuse|authorize|require_check_sql` choose what is admitted, and `admission_rules` names the deciding rule. A new conservative analysis checks that errors are preserved.
- **Check SQL for assumptions.** Every `data` assumption gets read-only check SQL, and every `execution` assumption gets an explanation.
- **Known differences.** A YAML or JSON file of accepted differences (`semantic-parity --known-differences FILE`, or the `known_differences` key in `kumosql.yaml`) reports documented gaps as `known_difference` and still fails on anything else. See [known differences](docs/known-differences.md).
- **Proof records and replay.** `prove` reports carry a `kumosql/proof-record/v1` record. `prove --record FILE` also writes the inputs, and `kumosql replay RECORD` re-proves offline, reporting `still_holds` or `invalidated` with a reason. `reduce --work-budget` uses deterministic prover work units. See [proof records](docs/proof-records.md).
- **Proof by congruence.** An edit is proven by aligning both queries, proving each changed subtree (a CTE body, derived table, set-operation branch or block) and requiring identical context. Blockers such as `RAND()` fall back to a whole-query proof, and the result says why.
- **Shared template expressions.** `${…}` expressions spelled the same on both sides are treated as one opaque deterministic value, under a stated assumption that the strict default refuses.
- **More prover rules.** Filters on grouping keys move below an aggregate, and grouping keys pinned by an equality to a literal are dropped. `BY NAME` and `CORRESPONDING` set operations, `GROUP BY ALL` and other modern GoogleSQL reporting shapes are proven, or refused with a precise reason.

### Analysis and checks

- **Metric definitions.** `kumosql_analysis::metrics::metric_definition` and `kumosql metric-definition` (`kumosql/metric-definition/v1`) state each output column in one canonical form: aggregate, measure, conditional, ratio with its zero-denominator behavior, exact scale and rounding, row scope in conjunctive normal form, time window, grain, fan-out risks, null handling and source locations. Equivalent spellings agree, differences stay visible, and anything that cannot be resolved is listed with a reason. See [metric consistency](docs/metric-consistency.md).
- **Metric candidates.** `kumosql_analysis::metrics::metric_candidates` and `kumosql metric-candidates` (`kumosql/metric-candidates/v1`) find output columns that are probably the same metric. Pairs are scored from names (abbreviations, stemming, one `percent`/`rate`/`ratio` family, generic words weighing little), descriptions, metric definitions and readers, and every pair reports each signal's contribution and evidence. Pass-through copies are excluded and listed with their origin, name-only matches are labeled and ranked last, and blocking keeps the comparison far below all pairs. Abbreviations and thresholds come from options, flags or the new `metrics` section of `kumosql.yaml`; `cluster_metrics` accepts metrics from other sources. A candidate is not a claim of equality. See [candidate discovery](docs/metric-consistency.md#candidate-discovery).
- **Metric logic diff.** `kumosql_analysis::metrics::diff_metrics` and `kumosql metric-diff <project> --left MODEL.COLUMN --right MODEL.COLUMN [--format json|markdown]` (`kumosql/metric-diff/v1`) explain how two metric definitions differ: distinct against rows, aggregate function, measure expression, extra, missing or conflicting row conditions (compared by the prover's implication, not by text), ratio numerator and denominator, zero-denominator behavior, scale and rounding, `NULL` handling, grain with its roll-up relation, time window and fan-out. Each difference carries a severity, the fragments on both sides with file and line, and a one-sentence explanation; undecided pairs are reported with relation `unknown`, never as equal. See [metric consistency](docs/metric-consistency.md#logic-diff).
- **Metric proof.** `kumosql_refactor::metric_proof::prove_metric_pair` and `kumosql metric-proof <project> --left MODEL.COLUMN --right MODEL.COLUMN [--top N] [--tolerance X] [--snapshot TS]` (`kumosql/metric-proof/v1`) decide whether two output columns hold the same metric: `equivalent` is proven under the listed project facts and assumptions, `different` carries source rows (within the declared constraints) on which both values were evaluated and differ, and `unknown` is never reported as equal. The document also names the shared grain (a finer side rolls up when its value is additive), the differences that project facts make vacuous, read-only SQL that sizes the gap over the real tables (`--top`, `--tolerance`, `--snapshot`) and one query per difference that turns it off alone. All SQL is validated as read-only and never executed. The counterexample search of `kumosql-prover` now also draws the accepted values of declared row conditions. See [metric consistency](docs/metric-consistency.md#prove-counterexample-and-gap-sql).
- **Reconciliation SQL.** `build_reconcile_sql` pins a snapshot (`--as-of`), joins on the business key with one row per key and side, and supports numeric tolerance. Default options give the previous output byte for byte.
- **Untangle.** Scores are split into six axes (`complexity`, `duplication`, `depth`, `wrappers`, `filter_drift`, `orphans`), with `score_weights` and `--group-by tag|tag-group|folder|schema`. Noise is controlled with a ranked top-N, allowlists and suppressions. Cycle diagnostics list each edge with its origin and class. Diamond filter drift is compared by meaning with the prover, and only evaluated example rows are reported.
- **Duplicate definitions.** `kumosql duplicate-drift` compares every replaced definition of a table with the one kept. The `duplicate_model` diagnostic now says which file won and why.
- **Generated files.** The `generated_marker` setting in `kumosql.yaml` takes effect. Generated files are recorded and left alone by refactors, and the reports explain why a path did not match a model.
- **Assertion audit.** `kumosql assertions` (`kumosql/assertions/v1`, `kumosql_analysis::assertion_audit`) gives every declared assertion a status (`mined`, `partly_mined` or `unmined`) with typed reasons. It lints documented keys from Markdown front matter or YAML (`--documented-keys`, or `documented_keys` in `kumosql.yaml`) and round-trips generated checks against the declared ones. Computed `rowConditions` now include `+` and `-` over columns and `INT64` literals. See [assertion audit](docs/assertion-audit.md).
- **Automatic keep-set for reduction.** `reduce --keep auto` keeps models that nothing but assertions reads, plus those named in usage exports (`--usage`, or a `kumosql assets` report) and protected patterns (`--protect-schema`, `--protect-name`, or `protected` in `kumosql.yaml`). The report groups deletions with their evidence. `--allow-delete` approves single deletions, `--keep-file` reuses a keep-set, and `--preview` plans without verifying or writing patches. Python `reduce` takes the same options. See [refactor](docs/refactor.md).
- **Calendar checks.** `business-checks` adds `period_calendar` rules: coverage, duplicates, continuity and freshness over ISO weeks, fiscal calendars and more.
- **Join-key type mismatches.** `project-checks` adds `join_key_type_mismatch`, which flags type mismatches, implicit coercions and one-sided casts in join keys from a schema snapshot.

### Behavior changes

- `cycle` diagnostics mark only the models in a cycle. Models that read a cycle are ordered after it rather than flagged.
- `diamond_drift` is one finding per model and shared ancestor, with a `drift` object, and equivalent filters are no longer reported.
- `untangle --usage` is repeatable.
- The `warehouse-lineage` schema's `chain_step` now matches its output: `sources` is required, and `expression`, `reason` and `filters_unknown` are allowed.

### Fixes

- The Windows CLI no longer overflows its stack while building the argument parser. It now runs on a thread with a larger stack.

## 0.4.1

### New

- **Shared intermediate cubes.** `kumosql_analysis::cube_plan` and `kumosql cube-plan` take output cubes over a fact table and its dimensions and propose shared intermediates at a finer common grain. Each roll-up is proven or refused with a reason, and the plan reports SQL sketches and planned against naive cost. Admitted column-agreement facts let a roll-up skip a dimension join. See [cube planning](docs/cube-plan.md).
- **Untangling metric.** `kumosql_analysis::untangle` and `kumosql untangle` score a pipeline on complexity, duplication, wrapper models and DAG tangle, so a refactor can show that it reduced maintenance surface. `UsageTable` reads local CSV or JSON usage exports, and `rollup_usage` attributes downstream usage upstream without double counting across diamonds.
- **Column-agreement facts.** `ColumnAgreementFact`, checks and contract manifests state that paired columns agree wherever two tables' join keys match. KumoSQL generates violation SQL for them, mines candidates, and passes them to the prover to remove join shortcuts.
- **YAML contract manifests.** `ContractSet::from_yaml` reads the same manifest as JSON. Offline schema snapshots accept more `SchemaFile` shapes, including BigQuery table schemas.
- **Semantic parity.** `kumosql_analysis::semantic_parity::check_semantic_parity` and `kumosql semantic-parity` check whether a legacy query, or the columns downstream consumers read from it, can be rebuilt from a replacement table, view or star schema. Each candidate derivation (renames, filtered measures, ratios, one-hot encodings, pivots, roll-ups, scope filters) is proven equivalent and admitted before parity is reported.
- **Script lineage interpreter.** The new `kumosql-lineage` crate interprets whole BigQuery scripts (DDL, DML, `MERGE`, procedural control flow, `CALL`, `EXECUTE IMMEDIATE`) over versioned table state and claims every source column that can reach each written column. `kumosql_eval::oracle` checks those claims by running generated scripts on tagged data.

### Behavior changes

- Dropping `DISTINCT` over a declared unique key, and the functional-dependency rewrites that group by a determinant, now depend on the key column's type. `FLOAT64`, `INTERVAL` and non-binary collations keep `DISTINCT`. A column without a declared type is proven only under a disclosed exact-value premise that admission never applies automatically. See [DISTINCT over a declared key](docs/rewrite-rules.md#distinct-over-a-declared-key).
- `prove_statements` proves `CREATE TABLE ... AS`, `CREATE VIEW ... AS` and `INSERT ... SELECT` pairs only when the written columns are shown to agree. Pairs that need type inference are `Unknown` without the `kumosql-prover` feature `types`. See [proofs without `types`](docs/feature-profiles.md#proofs-without-types).

## 0.4.0

### Column lineage from job history

- **Warehouse lineage table.** `pipeline::lineage_table::build_lineage_table` and `read_lineage_table` turn job-history exports, an optional schema snapshot and a root list into a `LineageTable`: one row per table, writer and column, and one row per referenced table. Rows carry the writer's job id, step, statements and last end time, writer counts, table lifecycle, the chain of intermediate tables, how each path ends, filters and row scope, and typed incompleteness reasons. Write them as JSON, JSON lines or CSV. See [warehouse column lineage](docs/warehouse-lineage.md).
- **Every writer is traced.** A table written by several jobs carries the union of their lineage, and `Pipeline::table_writers` reports each writer with its job id, run count, first and last run, last end time and row scope. Writers that cannot be traced are counted and named with a reason (`job_writer_untraced`). `INSERT … SELECT`, `MERGE` and `UPDATE … FROM` give column lineage; `DELETE` and `MERGE … DELETE` conditions become row filters. Job history reads `start_time` and `end_time`. See [every writer of a job-built table](docs/pipeline-analysis.md#every-writer-of-a-job-built-table).
- **Script intermediates.** Temporary tables and tables a script builds and reads become their own models, keyed by job (`<project>._script_<job>.<name>`), so a trace shows each intermediate as a hop with its statements. Tables a script drops keep their lineage and are marked `dropped`. Temporary tables filled by `MERGE` or `UPDATE`, and those inside procedure bodies, are traced too. See [temporary and intermediate tables](docs/pipeline-analysis.md#temporary-and-intermediate-tables-in-job-scripts).
- **Schema snapshots.** `loader::read_information_schema_columns` reads an `INFORMATION_SCHEMA.COLUMNS` export (JSON, JSON lines or CSV) into a `WarehouseSchema`. Lineage resolves columns against it, expands `SELECT *` (recording where the columns came from), maps `INSERT` without a column list by position, and reports `source_table_missing` for a table absent from a dataset the snapshot covers. See [schema snapshots](docs/pipeline-analysis.md#resolve-columns-against-a-warehouse-schema-snapshot).
- **Gap reasons, table status and roots.** `ColumnTrace::incompleteness` classifies each gap as an `IncompleteKind`. `Pipeline::table_statuses` gives every referenced table a status (produced, root, no writer in window, missing, dropped, temporary, declared, opaque view, writers untraced). A `RootSet` marks tables where tracing should stop as roots, and `Pipeline::trace_column_with` counts a trace that reaches one as complete. See [gap reasons, table status and roots](docs/pipeline-analysis.md#gap-reasons-table-status-and-roots).

### Breaking changes

- New public fields on `LoadOptions`, `Pipeline`, `Model`, `TracedQuery`, `ColumnTrace`, `TraceHop`, `ObservedJob`, `JobScript`, `JobStep` and `JobSet`. Code that builds these with struct literals must set the new fields or use `..Default::default()` where available.
- `JobScript::last_run` and `ObservedJob::creation_time` hold timestamps normalized to RFC 3339 UTC rather than the raw export text.
- A table with several traced job writers no longer stops lineage with the blocking `job_writer_ambiguous`; it gets the informational `job_writers_unioned`. `job_writer_ambiguous` now means a project model and loaded jobs both build the table.
- `insert_target_columns` now means only that the target's columns are unknown; a count mismatch is `insert_column_count_mismatch`.
- Lineage reports and traces have new JSON keys (`job_id`, `step`, `statements`, `lifecycle`, `kinds`, `reasons`, `gaps`); the `kumosql/lineage/v1` schema allows them.

## 0.3.6

- `Query::fix` and `kumosql fix` apply [eight SQLFluff fixes](docs/sqlfluff-fixes.md) to GoogleSQL and Dataform SQLX. The result includes the edited SQL and the codes that changed it.
- Column lineage now traces [scalar SQL functions](docs/scalar-udfs.md) through their bodies. Pipeline and job analysis follow [stored procedures and temporary tables](docs/pipeline-analysis.md#scripts-and-stored-procedures) and resolve `EXECUTE IMMEDIATE` when script constants determine the SQL text.
- The evaluator returns a date range error for extreme `INT64` day and month offsets.

## 0.3.5

Changes since 0.3.2.

### Highlights

- **One entry point for Rust applications.** `kumosql::Kumo` analyzes one SQL or SQLX string through a cached [`Query`](docs/query-api.md): tables, columns, lineage, checks, types, formatting and admitted rewrites. [Project sessions](docs/project-session.md) keep a Dataform project open across edits, and the [editor API](docs/editor.md) inspects buffers and batches with byte budgets and cancellation. Start with the [embedding guide](docs/embedding-guide.md).
- **Smaller builds.** Each `kumosql` module has a Cargo feature, with profiles for applications that only parse and format SQL (`parser`, `formatter`), prove queries (`proof`), or read Dataform projects and lineage (`dataform`, `lineage`). The default `local` feature keeps every module except `mcp`. See [feature profiles](docs/feature-profiles.md).
- **Reports for other hosts.** [`kumosql-api`](docs/embedding.md) returns the CLI's versioned JSON reports as typed Rust values. The [inline JSON protocol](docs/inline-protocol.md) accepts SQL and SQLX strings without file or tool access. Only the Rust crates are published to crates.io. Python wheels are attached to GitHub releases, and the WebAssembly, C and Arrow bindings build from a checkout.
- **New checks.** [Relational checks](docs/relational-checks.md) cover join match counts and disjoint keys. [Typed business checks](docs/business-checks.md) cover non-overlapping effective periods and invoice-to-line reconciliation, including when a passing reconciliation establishes exact totals. `kumosql business-checks` and Python run all four from one request. KumoSQL generates the SQL and never runs it.
- **New CLI commands.** `kumosql to-sqlx` converts GoogleSQL scripts, workbooks and BigQuery job exports to proposed Dataform SQLX files and writes none of them. `kumosql business-checks` is described above. A build with the optional `lsp` feature adds `kumosql lsp`, a local [language server](docs/language-server.md) for SQL and SQLX.
- **Pipelines.** `workflow_configs::scheduled_models` no longer lists disabled actions, and `resolve_schedules` applies each schedule's release compilation overrides and reports unresolved cases. See [production schedules](docs/pipeline-analysis.md#production-schedules). `Model::policy_tags` keeps BigQuery [policy tags](docs/pipeline-analysis.md#policy-tags) on columns and nested fields, and `diff_pipelines` reports tag-only changes. `Model::incremental_execution` records how an incremental table runs after its first build, and change reports name changed execution settings.
- **Column lineage.** Trace a staging table through `CREATE TABLE ... COPY` even when a later statement drops the staging table. [Supply a partial schema](docs/pipeline-analysis.md#supply-upstream-columns-locally) to follow known columns through wildcards while keeping unresolved columns visible.
- **Contracts.** A unique contract limited to some rows, such as active customers, reaches the prover as a [scoped key](docs/contracts.md#keys-unique-within-a-scope) (#401). A `LEFT JOIN` whose `ON` pins the key and applies exactly the contract's filter can be removed. The key is never used as a table key. `contracts::compare_withdrawal` shows [what a rule changes](docs/contracts.md#what-a-rule-changes) (#411) across up to 16 query pairs. Its summaries carry no SQL or literals.

### Proof behavior

- The prover blocks identity and containment proofs for randomized encryption, key generation, rotation and rewrapping, and scalar model calls such as `AI.GENERATE`. These calls can return different results across runs of identical SQL.
- Scoped key premises now show parentheses around each condition when combining filters. The [Dataform walkthrough](docs/dataform-to-proof.md) illustrates how a key affects rewrite admission.
- SQLX proofs are stricter. Targets bind only from complete literal `ref` and `resolve` calls, colliding bindings are rejected, and dynamic SQLX proofs stop at their deadline.
- A NaN-sensitive rewrite is admitted only when every table read has known non-floating declarations. Floating literals, parameters, division and unreviewed functions block admission.
- The [proof inventory](experiments/proof-coverage/README.md) maps Rust decision paths to Lean models and lists [open assumptions](experiments/proof-coverage/PROGRESS.md). CI fails when it drifts from the code. Lean is not a dependency of any published crate. The models cover the listed fragments only. They check KumoSQL's reasoning against a model of GoogleSQL, not BigQuery itself, and they say nothing about whether your declared facts and contracts hold in your data. A proof remains evidence under its stated assumptions. Check the [admission decision](docs/equivalence-contract.md#admission-in-rust) before applying a change.

### Migrating from 0.3.2

- **Features:** `kumosql` with default features exposes the same modules as before. With `default-features = false` it now exposes only `kumosql::core`. Add the features you use, or `local` for the default modules. `bigquery` and `mcp` remain explicit opt-ins, and the default build still has no HTTPS transport. See [migrating](docs/feature-profiles.md#migrating).
- **`kumosql-bq`:** the built-in RS256 signer needs the new `rs256` feature, which the crate's defaults and `reqwest-transport` turn on. With `default-features = false` and without `rs256`, `Authenticator::new` refuses service-account keys unless you supply a signer with `with_signer`.
- **OAuth credentials.** A credential file that specifies `token_uri` must use `https://oauth2.googleapis.com/token`. The built-in transport disables redirects when exchanging credentials. Use [`ReqwestTransport::with_client_builder`](docs/query-runner.md) to customize these requests. A prebuilt client can still use an existing access token.
- **Scoped keys:** `ProverBridge` converts an admitted scoped unique fact with an exact SQL filter instead of carrying it. `ProverFact::ScopedUniqueKey`, `TableSchema::scoped_unique_keys` and `search::TableSpec::scoped_unique_keys` are new, so exhaustive matches and struct literals need updating.
- **Struct literals:** `pipeline::Model`, `TableDiff` and `ReleaseConfig` have new fields. Use `..Default::default()` where available.
- **Proof results:** some SQLX, FLOAT64 and key-generating queries proven by 0.3.2 now return unknown or are refused at admission. Treat these results as inconclusive, not as evidence that the queries differ.
- **JSON reports:** existing report schemas keep their versions. Strict consumers should allow additional fields.

## 0.3.2

- The [offline CLI](docs/cli.md) now supports formatting, verified rewrites, proof and containment decisions, lineage, asset inspection, project comparisons, local MCP tools and contract checks.
- Rust callers can declare keys and non-null columns directly with [chainable builders](docs/contracts.md#trying-a-proof-with-inline-assumptions).

### Migrating from 0.3.0

- Negating an ordered comparison is no longer proven equal to the opposite comparison when an operand may be a FLOAT64 NaN (#301). `NOT (x < 0)` keeps a NaN row that `x >= 0` drops. Such pairs return unknown with a `not_nan` condition, and rewrites relying on them are unproven. Declare a type without NaN or call `with_not_nan` to supply evidence. `ConditionKind::NotNan` and `DifferenceKind::NanValues` are new variants.
- Automatic use of a proof now requires a separate [admission decision](docs/equivalence-contract.md#admission-in-rust) (#302). Rewrites and the optimizer refuse changes that depend on declared facts or successful execution unless the caller explicitly accepts those premises through `AdmissionPolicy`. Unknown premises still block use. A manually constructed `Verification` needs `with_admission` for changed SQL.
- Rust callers using struct literals should account for new fields on `Verification`, `OptimizeOptions`, `EquivalenceResult`, `SmtEquivalenceResult` and `ContainmentResult`. The CLI and MCP expose admission decisions and reason codes alongside proof evidence.
- [Project proof admission](docs/project-proof-admission.md) now gates refactors, model reuse, shared models, reductions and materialization choices. Project results and JSON include admission decisions. Use `admitted()` or `holds()` before applying a change. Initialize option structs with `..Default::default()` and proof caches with `ProofCache::default()`.

## 0.3.0

Changes since `v0.2.1`:

- The new [CLI](docs/cli.md) and [Python bindings](docs/python.md) share offline analyses for Dataform actions and transforms, Malloy models and field paths, target coverage, and containment from saved profiles. Reports include a versioned schema identifier.
- Rust callers can track [facts](docs/facts.md) from Dataform assertions, select [standalone contracts](docs/contracts.md) for proofs, and generate [violation SQL or Dataform assertions](docs/violation-sql.md) without executing them.
- The prover supports more conditional rewrites, including [grouping by functional dependencies](docs/functional-dependencies.md). The [equivalence contract](docs/equivalence-contract.md) explains what a proof guarantees. [Local certificate replay](docs/proof-certificates.md) covers a restricted set of rules, not every prover result.

### Migrating from 0.2.1

- The local evaluator now applies the same output limits when `LPAD` or `RPAD` shortens a value as when it extends one. A result over 1,000,000 bytes is unsupported unless the requested length exceeds 1,048,576 units, which raises a runtime error. Large positive INT64 sizes and search positions no longer wrap on 32-bit targets.
- Extreme array positions now follow the usual out-of-bounds rules, including `ORDINAL` at the minimum INT64. `GENERATE_ARRAY` handles NUMERIC endpoints across the full range without overflowing and reports unsupported results above 16,000 elements.
- The local evaluator now propagates failures in interval count expressions passed to `SAFE.` date, time and array functions. It also preserves leading NUL characters in `ERROR` messages, including text that matches the internal argument marker.
- New fields can break exhaustive Rust struct literals and patterns. Use `..Default::default()` for options where available, initialize new fields explicitly on types such as `pipeline::Model`, and use `..` in patterns. Strict JSON consumers should allow additional output fields.
- Qualify `pipeline::RowCondition` and `prover::RowCondition` when importing both modules. They describe different conditions.
- Some proofs now return unknown rather than accepting unsupported inputs. Treat this as inconclusive, not evidence that queries differ. Certificate replay is experimental.
