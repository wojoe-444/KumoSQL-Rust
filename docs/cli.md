# The `kumosql` command

`kumosql` runs the KumoSQL-Rust libraries offline. Each command takes query text or local paths and prints one JSON document to stdout.

## Install

### Published CLI 0.4.4

With Rust 1.90 or newer, install the offline JSON CLI from crates.io.

```sh
cargo install kumosql-cli --version '=0.4.4' --locked
kumosql --help
```

Every command below is in the 0.4.4 CLI. The first table lists the commands of the original 0.3.0 CLI, plus `to-sqlx` from 0.3.5. A build with the optional `lsp` feature also adds `kumosql lsp`; see the [language server](language-server.md).

| Command | What it reports |
| --- | --- |
| `kumosql actions <project-dir>` | One record per Dataform action: type, file, tags, refs, unresolved refs, and assertions; plus the generated files, their specs and action keys |
| `kumosql malloy <models-dir>` | One record per Malloy source, with imports followed across files |
| `kumosql malloy resolve <models-dir> <source> <path>...` | Whether each field path resolves through joins and records |
| `kumosql check-malloy <path> [--project <dir>] [--schema <file>] [--models-root <dir>]` | Check a Malloy model's primary keys, joins, columns, and ratio measures offline; `--assume-grain`, `--column-attributes`, `--docs` and `--profiles` add [what you know about the tables](#kumosql-check-malloy-path---project-dir---schema-file---models-root-dir) |
| `kumosql transforms <project-dir> [--table NAME]` | Per-column transform classes and whether each table only reshapes its inputs |
| `kumosql serve <run-file> --target <TABLE>` | Whether a Malloy file's `run:` statements can serve a target table |
| `kumosql containment <profiles> <TABLE.COLUMN_A> <TABLE.COLUMN_B>` | Whether every value of column A appears in column B, based on saved profiles |
| `kumosql to-sqlx [<sql-file>] [--project DIR]` | SQL (a workbook, a job's script, DDL and DML) converted to Dataform SQLX files, returned in the document; with a project, in its conventions |
| `kumosql schema <command>` | The JSON Schema for a command's output |

### Commands added since 0.3.0

`fix` arrived in 0.3.6 and `business-checks` in 0.3.5. The other commands in this table shipped in 0.3.2.

| Command | What it reports |
| --- | --- |
| `kumosql fix [SQL \| PATH] [--rule CODE] [--schema FILE] [--unique-keys JSON] [--path PATH] [--write \| --check] [--sqlfluff FILE] [--include-sql]` | [SQLFluff fixes](sqlfluff-fixes.md) with `sql`, `changed` and `applied`; on files and folders, a diff or an in-place edit |
| `kumosql format [SQL \| PATH] [--path PATH] [--write \| --check] [--sqlfluff FILE] [--include-sql]` | Formatted `sql` and whether it `changed`, in the style of `--sqlfluff` when given; `--check` exits with status 1 when it would change. On files and folders, a diff or an in-place edit that follows the project's `.sqlfluff` ([formatting SQLX files](sqlfluff-fixes.md#format-and-fix-sqlx-files-in-place)) |
| `kumosql rewrite [SQL] [--rule NAME]... [--schema FILE] [--facts FILE] [--contracts FILE] [--admit CATEGORIES]` | Verified `sql`, `changed`, verification `status`, the ordered `rules`, the `applied_rules` that were kept and the `skipped_rules` that were not, each with its typed reason ([rewrite with declared inputs](rewrite-rules.md#rewrite-with-declared-inputs-and-per-rule-verification)) |
| `kumosql prove LEFT RIGHT [--statements] [--facts FILE] [--contracts FILE] [--schema FILE] [--record FILE] [--as-of TIMESTAMP]` | Query equivalence as `proven`, `not_equivalent`, or `unknown`, with a `record` of what produced it; an `unknown` carries an `unknown_reason` (typed code, location, resolution), see [Why a pair is unknown](equivalence-contract.md#why-a-pair-is-unknown), and identical text is always `proven`. `--statements` compares [scripts and DML](#comparing-scripts-and-dml) |
| `kumosql replay RECORD [--contracts FILE] [--schema FILE]` | Whether a [proof record](proof-records.md) still holds: `still_holds` or `invalidated` |
| `kumosql check [SQL] [--schema FILE] [--project DIR] [--facts FILE] [--fail-on GATE]...` | Static BigQuery `findings`, joins that repeat rows, `cautions`, check `gaps`, and tie-dependent sites in `ties`; see [checking a query against a schema](#checking-a-query-against-a-schema) |
| `kumosql types [SQL] [--schema FILE] [--project DIR] [--functions FILE]... [--qualify]` | The output columns of a query with their types, and its type errors |
| `kumosql query-cost [SQL] --stats FILE... [--project DIR] [--max-bytes N]` | The bytes, slot time and money of one query, estimated from table sizes that you saved; see [cost estimates](cost-estimates.md#one-query) |
| `kumosql snapshot-check FILE [--max-age-days N] [--project DIR]` | What an `INFORMATION_SCHEMA.COLUMNS` export holds, and how old it is; with `--project`, how each deployed table differs from its model |
| `kumosql lineage [SQL]` | Input `tables`, output `columns` and their sources, and columns used in row `conditions` |
| `kumosql query-containment NARROW BROAD [--set] [--schema FILE] [--columns-by-position]` | Whether every row in the first result appears at least as often in the second. `--set` ignores duplicates. |
| `kumosql lineage --project DIR` or `--compiled-graph FILE [--jobs PATH [--procedures PATH]...] [--model X [--column C] [--depth N]] [--summary] [--format ndjson]` | Trace output columns through a Dataform project, or its compiled actions, and optional scheduled jobs; one node's neighborhood, counts or one record per edge: [targeted lineage](targeted-lineage.md) |
| `kumosql assets tableau <path>` | Table reads from Tableau workbooks |
| `kumosql assets notebook <path> [--project P] [--dataset D]` | Table reads and writes from notebook SQL cells |
| `kumosql change-report <base> <head>` | Model changes between two Dataform project states, each a local folder or a git revision; `--format markdown\|sarif` for pull requests. `--fail-on behavior_change` is a [CI gate](baseline-gates.md) for protected outputs |
| `kumosql mcp serve [<project>]` | The stdio [MCP server](mcp-server.md) for an agent: it loads the project once and answers one question per call |
| `kumosql mcp tools` | Available local MCP tools and their input schemas |
| `kumosql mcp call <project-dir> <tool> [--arguments FILE] [--contracts FILE]` | One bounded answer from a local tool, with the input flags of `mcp serve` |
| `kumosql facts <project-dir>` | Dataform assertions as facts and a reusable contract manifest |
| `kumosql checks <contracts>` | Violation SQL and Dataform assertion text |
| `kumosql business-checks <request>` | Zero-row SQL for join match counts, disjoint keys, period overlaps, invoice reconciliation and calendar completeness, continuity and freshness, from one versioned request |
| `kumosql cube-plan <request>` or `cube-plan --outputs <spec> --model <dir>` | [Shared intermediate cubes](cube-plan.md) for aggregate outputs over fact and dimension tables: roll-up proofs, SQL sketches, planned and naive costs |
| `kumosql metric-definition <project-dir>` | [Canonical metric definitions](metric-consistency.md) for the output columns of a project: aggregate, measure, condition, ratio, scale, row scope, grain, fan-out risks and null handling |
| `kumosql metric-candidates <project-dir>` | [Candidate discovery](metric-consistency.md#candidate-discovery): clusters of output columns that are probably the same metric, from names, descriptions, definitions and readers, with each pair's signal breakdown and evidence. `--malloy DIR` adds the measures of Malloy files. Not a claim of equality |
| `kumosql metrics consistency [<project-dir>] [--top N] [--min-score S] [--format json\|markdown\|sarif] [--prove] [--json-link URL] [--baseline FILE --fail-on new-metric-divergence] [--max-age-days N] [--malloy DIR]...` | The ranked consistency report of the metric clusters: ranking inputs for every cluster, a suggested canonical member and the diff of every other member against it. Differences acknowledged in the crosswalk are shown and never fail a gate; stale acknowledgements no longer suppress. With `--fail-on` the exit status is 3 when a new divergence trips the gate. See [report, acknowledgements and CI](metric-consistency.md#report-acknowledgements-and-ci) |
| `kumosql metrics acknowledge <model.column> <model.column> <project-dir> --explanation TEXT [--evidence TEXT] [--renew] [--as-of DATE] [--data-dir DIR]` | Record an intended difference between two output columns as a dated `differs` entry in `crosswalk.json` of the data folder. The only command of this group that writes a file |
| `kumosql metric-proof <project-dir> --left MODEL.COLUMN --right MODEL.COLUMN [--top N] [--tolerance X] [--snapshot TS] [--timeout-seconds N]` | Whether two output columns hold the same metric: `equivalent` (proven under the listed facts), `different` (source rows on which the two values differ) or `unknown` (not proven; not "equal"), with SQL that sizes the gap and one query per difference. The SQL is printed, never run. See [prove, counterexample and gap SQL](metric-consistency.md#prove-counterexample-and-gap-sql) |
| `kumosql metric-diff <project-dir> --left MODEL.COLUMN --right MODEL.COLUMN [--not-null COLUMN]... [--integer COLUMN]... [--exact COLUMN]...` | A [logic diff](metric-consistency.md#logic-diff) of two output columns: typed differences (aggregate, measure, row scope, ratio parts, scale, NULL handling, grain, time window, fan-out) with severity, file and line on both sides, as JSON or a Markdown table |
| `kumosql assertions <project-dir> [--documented-keys PATH]... [--contracts FILE]` | [Every declared assertion](assertion-audit.md): the facts it gave or a reason code, each documented key with its assertion status, and expected checks against declared ones as matched, missing, extra or weaker |
| `kumosql usage <file>...` | [Readers outside the project](external-consumers.md) (BI workbooks, scheduled jobs, warehouse readers) from usage exports, as one `kumosql/usage/v1` document |
| `kumosql duplicate-drift <project-dir> [--timeout-seconds N]` | For each table that more than one file defines: every file in load order, the kept file and the rule that picked it, and a class (`identical`, `equivalent` or `drifted`) with a unified diff for the drifted ones, plus a count of groups by class. See [duplicate definitions](pipeline-analysis.md#duplicate-definitions) |
| `kumosql job-lineage-compare <project-dir> --job-lineage FILE [--map FIELD=COLUMN] [--from T --to T]` | A staged table of what jobs read (CSV or JSON lines) against the project's lineage, both ways: reads no model explains and project edges no job exercised in the window, with counts and bounded examples. See [job-lineage table](job-lineage-compare.md) |
| `kumosql repeated-work <project-dir>` | Repeated logic, repeated table scans and repeated joins of several tables across the models of a Dataform project |
| `kumosql find-expression <project-dir> -e SQL` | Every model that computes an expression, whatever its aliases and layout, and the variants that differ in a constant or a `CASE` branch |
| `kumosql definition-conflicts <project-dir> [--malloy DIR]... [--term NAME]...` | Business terms that mean different things in different models and Malloy sources |
| `kumosql policy-tags <project-dir> [--table NAME]...` | The BigQuery policy tags the project declares per column and nested field |
| `kumosql boundary <project-dir> --file FILE [--table T [--column C]]` | Who builds the project's sources and who reads its tables outside the repository, from a boundary file |
| `kumosql shared-logic <project-dir> [--jobs FILE]...` | SELECTs repeated, exactly or nearly, across models, each as a proposed shared model with its proof |
| `kumosql table-usage <project-dir> --jobs FILE... [--from TIME] [--to TIME] [--table NAME]...` | How the readers in a job history use each table: join side, join keys, grouped, aggregated and selected columns; see [job history reports](#job-history-reports) |
| `kumosql unused-columns <project-dir> [--table NAME]... [--jobs PATH]` | The columns that no model reads and, with `--jobs`, no query of a job history; see [unused columns](#unused-columns) |
| `kumosql workload <project-dir> --jobs FILE... [--from TIME] [--to TIME] [--table NAME]...` | How often each table is built and read, and the queries that cost the most |
| `kumosql model-costs <project-dir> --jobs FILE... [--from TIME] [--to TIME] [--usd-per-tb N] [--label KEY]...` | What each table cost, in bytes, slot time or money, and what no table can be charged for; `--unattributed-jobs N` sets how many of those jobs are listed |
| `kumosql measured-savings <project-dir> --jobs FILE... --changes FILE [--from TIME] [--to TIME]` | What each deployed change saved per day, and how good its prediction was |
| `kumosql asof-check --table T --key PROBE=ENTITY --start C --end C --probe-time C [--runs FILE]` | Whether an as-of join can match several periods; see [as-of joins](#as-of-joins) |
| `kumosql optimize [SQL] [--schema FILE] [--facts FILE] [--contracts FILE] [--candidates]` | A simpler form of a query that is proven to return the same rows; see [comparing and simplifying queries](#comparing-and-simplifying-queries) |
| `kumosql canonicalize [SQL] [--schema FILE]` | The prover's canonical form of a query, with a fingerprint |
| `kumosql difference LEFT RIGHT [--schema FILE]` | The predicate that covers every row on which two queries differ |
| `kumosql certificate BEFORE AFTER --schema FILE [--save FILE \| --check FILE]` | A small [proof certificate](proof-certificates.md) of one rewrite, or whether a saved one still holds |
| `kumosql sample-check LEFT RIGHT [--seed N]...` | Two queries run on generated rows, with a counterexample when they differ |
| `kumosql sample-data [SQL] [--schema FILE] [--seed N] [--rows N]` | Generated rows for `eval --tables`; with `--project`, for the tables of a project |
| `kumosql prove-backend LEFT RIGHT --backend NAME` | One named prover's answer: `algebraic`, `congruence`, `shared-templates`, `auto`, `sqlsolver` or `z3` |
| `kumosql rewrite-rules` | The rules of `rewrite`, `optimize`, `fix` and `format` |
| `kumosql filter-pushdown <project-dir> [--jobs FILE]...` | Filters every reader of a model applies, so the model could apply them once |
| `kumosql report-map <project-dir> --report MODEL [--models DIR]` | The columns of a SQL report mapped onto the fields of a Malloy model, with a draft Malloy query and one query comparing it with the report. See [report-map](report-map.md) |
| `kumosql equivalence list [--table T] [--column C] [--status S]` | The saved crosswalk: tables and columns that are equal, differ on purpose or have no counterpart |
| `kumosql equivalence add LEFT RIGHT [LEFTCOL=RIGHTCOL]... [--whole] [--status S]` | Save an entry. Writes to the KumoSQL data folder or `--data-dir` |
| `kumosql equivalence remove RIGHT [--left T] [--status S]` | Delete entries of the saved crosswalk |
| `kumosql equivalence suggest <project-dir> --left TABLES --right TABLES` | Candidate entries between two sets of tables, matched on what their columns mean. Saves nothing |
| `kumosql infer-schema <project-dir>` | The columns of undeclared source tables, derived from how the project reads them: [labeled `inferred_from_usage`](pipeline-analysis.md#column-lists-from-a-snapshot-or-from-usage), never complete, with a read-only SQL existence check |
| `kumosql capabilities` | The commands, schemas, input formats and optional features of this binary, as `kumosql/capabilities/v1` |
| `kumosql cache clear [--cache-dir DIR]` | Empty the local [analysis cache](analysis-cache.md) folder created by `--cache` (`kumosql/cache-clear/v1`) |
| `kumosql catalog import <path>...` | A [`kumosql/catalog/v1` catalog](semantic-catalog.md#importing-openmetadata) imported from local OpenMetadata entity files or folders (JSON or YAML), with validation `findings`, `skipped` entities and the server-managed `ignored_fields` (`kumosql/catalog-import/v1`). Reads local files only |
| `kumosql catalog check <path>... [--malloy DIR]... [--project DIR] [--fail-on findings]` | Whether catalog files, taken together, are a valid [`kumosql/catalog/v1` catalog](semantic-catalog.md), and whether its measures and tables exist |
| `kumosql catalog export <path>...` | A valid catalog as [OpenMetadata entities](semantic-catalog.md#deterministic-openmetadata-export). Printed, never sent |
| `kumosql sqlx-config show <project-dir> ['PATHS where CONDITION']` | Values of the `config {}` blocks of a project's `.sqlx` files; see [config blocks and schedules](#config-blocks-and-schedules) |
| `kumosql sqlx-config edit <project-dir> 'EDIT where CONDITION'` | One change to many config blocks, such as a label on every table. Shows the diffs; writes only with `--apply` |
| `kumosql schedules <project-dir> --workflows FILE [--releases FILE]` | Which models each production schedule runs, and which models none runs |
| `kumosql workbook view\|find\|tables <workbook>` | The data sources, fields, formulas, custom SQL and sheets of a Tableau workbook, what uses a field, and the warehouse tables it reads; see [workbooks and notebooks](#workbooks-and-notebooks) |
| `kumosql workbook patch <workbook> CHANGE` | Rename a field, move a data source to other tables, or set a color or number format. Shows the change; writes only with `--apply` or `--output FILE` |
| `kumosql notebook timeline <notebook>` | The cells of a Jupyter notebook in order, with their outputs and errors, cut to a few lines each |
| `kumosql asset-index add\|refresh\|show\|ask` | A saved index of who reads, writes, owns and names each table, across code, scheduled SQL, job history, workbooks, notebooks and docs; see [the asset index](#the-asset-index-and-renames) |
| `kumosql report-dependencies FILE --captured-on DATE [--tables FILE] [--output FILE]` | Saved OpenMetadata responses as a [report dependency file](report-dependencies.md#import-saved-openmetadata-responses) for `asset-index add --reports` and `impact --reports` |
| `kumosql rename-asset OLD NEW` | A plan that renames a table everywhere it is named. Writes only with `--apply`; `--check` finds the names that are left |

### Analysis, verification and refactor commands

`untangle` and `semantic-parity` arrived in 0.4.1; the others are new in 0.4.2. These commands expose more of the library's offline operations. Run `kumosql <command> --help` for every flag. The refactor commands are dry runs: they report proposals with `"applied": false` and write no files.

| Command | What it reports |
| --- | --- |
| `kumosql eval [SQL]` | GoogleSQL or static SQLX evaluated in memory over JSON table rows (`--tables`, `--tables-json`) or data files (`--table NAME=FILE`); see [the query language](gsql-eval.md#from-the-command-line) |
| `kumosql sql-complexity [SQL]` | A structural complexity score and its breakdown for SQL or SQLX |
| `kumosql sql-validate [SQL]` | Whether SQL is a single read-only `SELECT` statement |
| `kumosql script-lineage <script.sql>...` | Where every column that BigQuery scripts write comes from, through loops, branches, `CALL` and `EXECUTE IMMEDIATE`; see [script lineage](#script-lineage) |
| `kumosql sql-script [SQL] [--tables]` | GoogleSQL script statements split and classified, without echoing the SQL text. `--tables` adds the tables that the script reads and writes and its temporary tables, by name |
| `kumosql translate-duckdb [SQL]` | GoogleSQL or static SQLX translated to DuckDB SQL offline (DuckDB is never run) |
| `kumosql ties [SQL]` | Tie-dependent operations in a query |
| `kumosql simplify-fd [SQL]` | A query simplified with functional dependencies and unique keys; wildcards expand from the schema first, see [wildcards in simplify-fd](functional-dependencies.md#wildcards-in-simplify-fd) |
| `kumosql semantic-parity <legacy-sql> [replacement-sql]` | Whether a replacement query or star specification keeps the information of a legacy query, optionally masked to the columns consumers read |
| `kumosql contracts-admit <contracts> [--nonempty TABLE]... [--trust-checks CONTRACT]...` | A JSON or YAML contract manifest, or a saved facts report, admitted under a policy, and the contracts that contradict each other: see [checking contracts](#checking-contracts) |
| `kumosql contracts-withdraw <contracts> --contract LABEL` | Which proofs are lost without one contract: see [checking contracts](#checking-contracts) |
| `kumosql fd-contracts <project-dir> [--contracts PATH]...` | Functional dependency contracts: their tables, tie-breakers, readers and check SQL |
| `kumosql stand-ins <project-dir> [--contracts PATH]...` | The readers of stand-in tables, and whether they could read the canonical table |
| `kumosql semantic-coverage <project-dir>` | How much of the project its Malloy models, output specs and catalog cover |
| `kumosql facts-propagate <project-dir>` | Admitted contract facts propagated through a Dataform pipeline |
| `kumosql pipeline-graph <project-dir> [--jobs FILE]...` | The project DAG: nodes, edges, topological layers, roots, leaves and cycles. `--jobs` adds the edges that a [job history](#readers-from-job-history-and-reports) records, and `--jobs-where FIELD=VALUE` picks the jobs |
| `kumosql impact <project-dir> --table TABLE [--column C] [--usage FILE] [--jobs PATH [--procedures PATH]...] [--reports FILE] [--select GLOB] [--tag TAG] [--folder DIR]` (or `--target TABLE.COLUMN`) | The downstream blast radius of a table or column change, with the [readers outside the project](external-consumers.md) a usage export names. For a column, every [downstream column and reader](targeted-lineage.md) with the transform of each hop |
| `kumosql schema-change <project-dir> --before FILE --after FILE [--rename TABLE.OLD=NEW]...` | Before and after schema snapshots compared against a project; see [schema changes](#schema-changes) |
| `kumosql project-checks <project-dir> [--check NAME] [--fail-on findings]` | Static repository checks for a Dataform project, including `join_key_type_mismatch`, `ratio_reaggregated`, `definition_conflicts` and `loader_diagnostics`; with `--schema`, reads of a partitioned source table without a partition filter count too; `--format markdown\|sarif` for pull requests; see [checking a project](#checking-a-project) |
| `kumosql column-docs <project-dir> [--docs DIR]... [--column-attributes FILE]` | Column documentation and its coverage |
| `kumosql coverage <project-dir> [--jobs FILE]... [--sample N] [--verdicts FILE]` | Pipeline coverage metrics, optional release-gate thresholds, reads seen in job history, a sample of impact reports to review, and the accuracy of a reviewed sample |
| `kumosql warehouse-lineage` | A [warehouse column lineage](warehouse-lineage.md) table from local job-history exports and an optional schema or project; `--chains`, `--compact`, `--detail-job-ids` and `--format jsonl` [size the output](warehouse-lineage.md#6-large-histories-and-small-outputs); `--columns-out` and `--tables-out` also [write the rows to files](warehouse-lineage.md#writing-files) |
| `kumosql table-profile [project-dir] [--role TABLE=ROLE]... [--sizes FILE]` | Every model, or one SQL query, profiled with roles and source grains. `--sizes` takes the file `advisor --sizes` reads: a table with many more or fewer rows than the tables joined with it gets a `size` signal |
| `kumosql duplicates <project-dir>` | Exact canonical duplicates and near-duplicate clusters |
| `kumosql overlap <project-dir>` | Overlap between a model or SQL query and the project's models |
| `kumosql rollups <project-dir>` | Finer-grain source tables and whether a target model or query can be derived from them |
| `kumosql model-reuse <query> <model>` | An unconditionally proven rewrite of a query over an existing model, when one exists |
| `kumosql view-candidates [project-dir]` | Shared join shapes across a project or a JSON SQL workload |
| `kumosql join-order <sql> --table NAME=FILE... [--save-stats FILE]`<br>`kumosql join-order <sql> --stats FILE` | An offline [join order](joinorder.md#from-the-command-line) from a query and the data files of its tables, or a saved statistics file |
| `kumosql incremental [project-dir]` | Incremental models in a project, or one SQLX model, analyzed offline; `--changing-table` names the only sources that change between runs, and `--assume-grain`, `--event-time` and `--ignore-column` state what the names do not show (see [below](#incremental-which-sources-change)) |
| `kumosql reconcile-sql --left LEFT --right RIGHT --key KEYS [--map FILE] [--rules FILE]` | Read-only keyed `FULL OUTER JOIN` reconciliation SQL (never run). `--map` pairs columns with different names, and `--rules` adds [rules that explain a difference](#checks-on-local-rows), both as in `reconcile` |
| `kumosql fingerprint-sql` | Read-only before and after output fingerprint SQL (never run); `--model` and `--ignore-column` narrow it, `--where` limits the rows, `--key` adds the query that lists the rows that differ, and `--after-project` compares two states of a project |
| `kumosql key-check-sql <table> --key KEYS` | Read-only key uniqueness and optional join fan-out check SQL (never run) |
| `kumosql data-profile FILE...` | Rows and, per column, nulls, distinct values, range and most common values of local data files; see [checks on local rows](#checks-on-local-rows) |
| `kumosql profile-sql TABLE... --schema FILE` | The read-only queries of `data-profile` for a warehouse table (never run) |
| `kumosql contracts-check --contracts FILE --table NAME=FILE... [--fail-on violated\|not-checked]` | Whether local rows break the contracts of a manifest |
| `kumosql mine-facts [SQL]` | The facts that a check query states, as a contract manifest |
| `kumosql key-check FILE --key KEYS [--join FILE]` | Whether a key is unique and never NULL in local rows, and how far a join on it fans out |
| `kumosql reconcile --left FILE --right FILE --key KEYS` | Two local tables matched row by row: matched, explained by a known difference, or unexplained |
| `kumosql rules-check RULES --left FILE --right FILE --key KEYS` | Whether each known-difference rule still explains rows, and not far more than when it was verified |
| `kumosql compare-outputs RESULTS` | Which tables match, from the results of the queries `fingerprint-sql` wrote |
| `kumosql audit-columns SNAPSHOT SNAPSHOT... --key KEYS` | Load-time columns: those that changed on every row between snapshots while the rest stayed the same |
| `kumosql untangle <project-dir>` | Pipeline complexity, duplication, reshape wrappers and DAG tangle, with `--format markdown\|sarif`; see [untangle](#untangle-groups-axes-and-noise-control). `--baseline FILE` with `--fail-on-regression`, `--tolerance X`, `--max-score-delta N` and `--fail-on new-findings[:KIND]` gate a run against a stored baseline (see [CI gates](baseline-gates.md)) |
| `kumosql baseline write <project-dir> [--out FILE] [--force]` | Store the project's [quality baseline](baseline-gates.md#what-the-baseline-holds) (scores per axis and group, finding fingerprints) in a file to commit. Writes that one file, only where you say (default `kumosql-baseline.json` in the project folder) |
| `kumosql baseline update <project-dir> --baseline FILE [--accept-regressions] [--dry-run]` | Refresh the baseline file and print what improved. A regression refuses the update (exit status 3) unless `--accept-regressions`. `--dry-run` prints the same and writes nothing |
| `kumosql ci-check <base> <head>` | A conservative CI conclusion comparing two local Dataform snapshots, each a folder or a git revision |
| `kumosql advisor <project-dir>` | An offline materialization, incremental-fit and cost advisor, in bytes or in money |
| `kumosql consolidate <project-dir> --table TABLE --target TARGET` | A dry-run proposal folding tables into a target (writes no files) |
| `kumosql prove-models <project-dir> LEFT RIGHT` | Prove that two models of a project return the same rows, through the models upstream of them, or show source rows on which they differ (`kumosql/prove-models/v1`); see [below](#two-models-of-one-project) |
| `kumosql shared-models <project-dir>` | Dry-run repeated-CTE detection and shared-model proposals (writes no files) |
| `kumosql minimize <tables-json> --protect NAMES [--work-budget UNITS] [--proof-cache DIR] [--resume FILE] [--compiled FILE]` | Dry-run minimization over a JSON map of `{name: sql}` (writes no files, apart from the opt-in proof cache folder and search state file); `--compiled` reads source columns from a compiled Dataform graph |
| `kumosql reduce <project-dir> --keep NAMES` | A dry-run project reduction proposal (writes no files) |
| `kumosql verify --base BASE --head HEAD --keep NAMES` | Re-prove every kept output of an edited state (a folder or a git revision) against its base, one verdict per output. See [stacking transformations](stacked-transformations.md) |
| `kumosql apply-plan <project> --plan FILE` | Apply a plan (reduce, extract a shared model, edit, apply a cube plan, replace a stand-in) in memory and prove the final state against the original; `--stand-ins` adds [stand-in contracts](#reduce-verify-and-apply-plan-stand-in-contracts); writes only with `--write`. See [stacking transformations](stacked-transformations.md) |
| `kumosql plan-refactor <project> --keep NAME` | Dry run: plan stand-in replacement, shared cubes, shared models and a dead-upstream sweep, keep each stage only while every kept output and `--usage` reader still proves against the original, and print the `kumosql/plan/v1` plan with its proof; writes nothing. See [plan-refactor](stacked-transformations.md#plan-refactor) |
| `kumosql suggest-tests <project-dir>` | Dry run: discover root/wrapper stand-in candidates, model-overlap hypotheses, and deduplicated blocking premises, rank read-only BigQuery checks by unlock impact, and emit draft contracts (`kumosql/suggest-tests/v1`); writes nothing. See [suggest-tests](suggest-tests.md) |
| `kumosql shared-core <project-dir>` | Dry run: find models that repeat one core of joins and derived columns, propose the base they could share and what each keeps, and print a check per rewrite (`kumosql/shared-core/v1`); every cluster is a hypothesis; writes nothing. See [shared-core](shared-core.md) |
| `kumosql config [project-dir]` | The settings of `kumosql.yaml` after flags are applied; `--explain` shows where each came from. See [project config](#project-config) |

Every command with its library function and schema is in the [command map](command-map.md). Scripts can ask a binary what it has with `kumosql capabilities`.

For the same tasks in the **Rust library**, see [mining assertions](assertion-facts.md)
for `facts`, [generating checks](violation-sql.md) for `checks` and
[proving equivalence](contracts.md#trying-a-proof-with-inline-assumptions) for `prove`.

## Inline queries

Supply one SQL or SQLX query per argument. A single-query command also reads UTF-8 from stdin when you omit the query. Use `-` for stdin in any one query position. Pass `--` before positional arguments that start with a SQL comment such as `-- note`. Shell history and process listings may expose arguments, so prefer stdin for sensitive text. Reports can contain query text, expressions and identifiers.

```sh
printf '%s\n' 'select id from items' | kumosql format
kumosql rewrite 'SELECT id FROM items WHERE 1 = 1 AND id > 2' --rule remove_trivial_predicates
kumosql check 'SELECT id FROM items WHERE id NOT IN (1, NULL)'
kumosql lineage 'config { type: "view" } SELECT id FROM ${ref("items")}'
printf '%s\n' 'SELECT 1 + 2 AS n' | kumosql prove - 'SELECT 3 AS n'
kumosql query-containment 'SELECT id FROM items WHERE id > 2' 'SELECT id FROM items'
```

These commands need no files, project, or schema (`rewrite` takes an optional one). SQLX checks, lineage, and comparisons use the query body and interpret literal `ref` and `resolve` targets as written. They cannot determine project prefixes, `self()`, or dynamic JavaScript. Comparisons describe query results only. They do not compare configuration or operations blocks. Formatting and rewriting preserve SQLX blocks and references. `format` and `fix` also take files and folders; see [formatting SQLX files](sqlfluff-fixes.md#format-and-fix-sqlx-files-in-place).

`rewrite` uses the canonical rule order unless you specify rules. It verifies each rule against the last proven text, keeps the steps it can prove and lists the rules it could not in `skipped_rules`; `sql` is the composition of the proven steps, and the original text when nothing was proven. `--schema` (also the `schema` of `kumosql.yaml`), `--facts` (the table-facts JSON of `ties --facts`) and `--contracts` (a manifest or saved facts report, as for `prove --contracts`) supply what an `unknown_reason` asks for; facts and contracts authorize the proofs that rest on them and are listed in `assumptions`. `--admit` takes the categories of `minimize --admit`. A rewrite that was found but is not admitted is reported under `unadmitted`, with the missing premises and a check query, and is never part of `sql` ([unadmitted rewrites](rewrite-rules.md#unadmitted-rewrites-and---admit)). See [rewrite with declared inputs and per-rule verification](rewrite-rules.md#rewrite-with-declared-inputs-and-per-rule-verification). For lineage, `opaque` describes output columns that cannot be expanded, such as a star over an unknown schema. `unresolved` lists unresolved references.

For `prove` and `query-containment`, inspect `status`, `reason`, `method`, and `assumptions`. A successful invocation can return `unknown`. Add `--same-tie-breaking` only when both queries break ordering ties identically. This is off by default and appears in `assumptions` whenever requested. Both take `--schema FILE` (column names and types) for the proof, or [`--project DIR`](#declarations-from-a-project). The saved-profile `containment` command remains separate.

`prove`, `prove-backend`, `query-containment`, `metric-proof` and `contracts-withdraw` look for a small database on which the two sides differ. By default they try 300 databases with at most 3 rows per table. When the answer is `unknown`, a difference may need more rows than that: raise `--search-rows` (at most 50) or `--search-trials` (at most 100000). `--search-seed` tries other databases, and the same seed tries the same ones. A larger search can find a counterexample. It never turns `unknown` into a proof. Add `--counterexample` to `prove` or `query-containment` to print the rows that show the difference. They can hold literals of both queries, so they are left out by default. `metrics consistency --prove` takes the search bounds too.

`--timeout-seconds N` (or `--timeout N`) stops each proof attempt after that many seconds, more than 0 and at most 3600. These commands take it: `prove`, `prove-backend`, `query-containment`, `difference`, `rewrite`, `optimize`, `fix`, `semantic-parity`, `model-reuse`, `shared-models`, `change-report`, `ci-check`, `contracts-withdraw`, `report-map`, `replay`, and `metrics consistency --prove`. The limit is for one proof, so a report over many models can take longer in total. A proof that is cut short is `unknown`, never a verdict, and says that it timed out. Because it depends on the machine, a run with a limit can answer `unknown` where another run finds a proof. `metric-proof`, `duplicate-drift`, `incremental` and the refactor commands (`reduce`, `verify` and others) have an option of the same name.

```sh
kumosql prove 'SELECT COUNT(*) > 5 AS big FROM t' 'SELECT FALSE AS big'                    # unknown
kumosql prove 'SELECT COUNT(*) > 5 AS big FROM t' 'SELECT FALSE AS big' --search-rows 9    # not_equivalent
```

`prove --record` does not take these flags, because `replay` searches with the default bounds.

#### Comparing scripts and DML

```sh
kumosql prove "$(cat old.sql)" "$(cat new.sql)" --statements
kumosql prove "$(git show main:definitions/orders.sqlx)" "$(cat definitions/orders.sqlx)" --statements
```

`prove --statements` reads each side as a script and compares the statements one by one. The scripts are `proven` when they have the same number of statements and every pair is equivalent. `INSERT`, `MERGE`, `UPDATE`, `DELETE` and `CREATE` statements must also write the same table. In a SQLX file the `config` block and the operations must be the same text. See [the exact rules](equivalence-contract.md#reading-the-existing-rust-results). For a script of several statements the answer is never `not_equivalent`, because one statement can change what the next one reads.

`--facts FILE` (or `--facts-json JSON`) declares unique keys, `NOT NULL` columns, `FLOAT64` columns without `NaN` (`not_nan`) and functional dependencies:

```json
{"shop.orders": {"unique_keys": [["id"]], "not_null": ["id"], "not_nan": ["score"]}}
```

`ties`, `check`, `rewrite` and `optimize` read the same format, and `--facts` also takes a saved `fd-contracts` report. A proof that uses a declared fact is conditional, and `--admit data` accepts it. When an `unknown` lists a `not_nan` condition, this is the way to state it.

#### Declarations from a project

```sh
kumosql prove "$(cat old.sql)" "$(cat new.sql)" --project .
kumosql optimize - --project . --compiled graph.json < query.sql
kumosql sample-data --project . --rows 50 > rows.json
```

`--project DIR` reads the declarations from a Dataform project instead of a schema you write: the columns of its sources and models, the types that can be derived, and the unique keys and `NOT NULL` columns that its assertions state, those of its tables and the assertion files about its sources. `--compiled FILE` reads the project's compiled graph as well. `prove`, `prove-backend`, `query-containment`, `difference`, `rewrite`, `optimize`, `canonicalize`, `simplify-fd`, `ties`, `sample-check`, `sample-data` and `contracts-withdraw` take both.

- `--schema` can be given too. It adds tables that the project does not know, and columns, types and keys to those it does. A type that it states replaces a derived one.
- A key that an assertion states is a declared fact, so a proof that uses it is conditional and `--admit data` accepts it.
- A model whose full column list is not known, such as `SELECT *` from an undeclared table, gets no column list. Give its source tables in `--schema`.
- `project` in the output says which folder was read. `prove --record` refuses `--project`, because `replay` could not read the same project later.

Every assumption of a `prove`, `query-containment` or `semantic-parity` response is also typed in `assumption_details`: `category` (`universal`, `execution`, `data` or `user`), a stable `code`, a `subject` (table, column or function, or null), its `text` and its `status`. `prove` and `semantic-parity` accept `--admit <CATEGORIES>` (comma-separated, default none) and `--data <refuse|authorize|require_check_sql>` (default `refuse`) to set which assumptions `admission.permitted` (`admission_permitted` in `semantic-parity`) may rest on, for example `--admit universal,execution --data require_check_sql`. The output names the rules that admitted or refused in `admission_rules`. `require_check_sql` refuses data assumptions until you have run their check SQL; rerun with `--admit data` after it passes. When both queries evaluate the same potentially failing expressions over the same rows, the runtime-error assumption is dropped and `error_preservation` says so; when a division or cast moved, it stays and says why. See [assumption categories](equivalence-contract.md#assumption-categories-and-the-admission-policy). `prove` also writes `assumption_sql`: for each data assumption one read-only check query (zero rows or a zero count when it holds; never run by KumoSQL) or an explanation of why none exists, linked by `code`, `subject` and `text`, and a short explanation per execution assumption. `prove --as-of <TIMESTAMP|auto|@as_of>` pins the table reads of those queries to one snapshot, as `reconcile-sql` does. See [check SQL for data assumptions](equivalence-contract.md#check-sql-for-data-assumptions).

`semantic-parity` writes `reconciliation_sql` (read-only, never run). Three optional flags change it: `--as-of <TIMESTAMP|auto|@as_of>` adds `FOR SYSTEM_TIME AS OF` to every base-table read, all sharing one value (`auto` is `CURRENT_TIMESTAMP()`, one value per statement; `@as_of` is a query parameter you bind; a timestamp is `2026-01-31` or `2026-01-31 10:00:00 UTC`); `--key <COLUMNS>` joins the two sides on that business key and reports match, value-differs, missing-left, missing-right, duplicate-key and NULL-key counts, per-column difference counts and a sample of differing keys; `--float-tolerance <abs:V|rel:V|V>` (needs `--key`) compares FLOAT64 and NUMERIC columns within an absolute `ABS(a-b) <= V` or relative `ABS(a-b) <= V * GREATEST(ABS(a), ABS(b))` tolerance, using column types from `--schema` where they are declared (a column of unknown type is compared exactly, and the SQL header comment says which). Without these flags the SQL is unchanged. `reconcile-sql` already has `--key` and float tolerances; it takes `--as-of` as well, which pins both sides the same way. See [reconciliation SQL](equivalence-contract.md#reconciliation-sql). `--known-differences <FILE>` (default: `known_differences` of `kumosql.yaml`) reads a [known-differences file](known-differences.md) on both `semantic-parity` and `reconcile-sql`, with `--old-model` and `--new-model` naming the models its entries are matched against (for `reconcile-sql` the default is the table name of each side). `semantic-parity` then reports `known_difference` when the pair differs only inside column entries, with their ids, `stale` and `unchecked` under `known_differences`; anything outside an entry keeps `broken`. `reconcile-sql` counts the rows an entry accounts for as explained, writes an expected-size check for each entry that has one, and reports entries that can match nothing as `stale`. A file that cannot be read is an input error that names the entry or key, not its contents.

#### semantic-parity: verdicts

| `status` | Meaning |
| --- | --- |
| `equivalent` | Proven, and admitted under the policy. |
| `parity_with_assumptions` | Proven or derived under the listed assumptions. |
| `broken` | A difference is demonstrated: `counterexample` holds a database on which the two sides return different rows, or a `breaks` entry names a structural difference in queries the comparison reads completely (a column or grouping key the replacement does not output and cannot rebuild). A filter, grain or formula that is only written differently needs a counterexample. |
| `known_difference` | The pair differs only inside a [known-differences file](known-differences.md). |
| `unproven` | A difference is suspected and listed in `breaks`, but neither the prover nor the structural comparison demonstrates it. Run `reconciliation_sql` to settle it. |
| `unknown` | The pair could not be compared; `unknown_reason` says why. `reconciliation_sql` is still written when the request is valid and every query parses; for a star specification it joins the star on its declared keys and compares the columns both sides output. |

The comparison reads through CTEs and subqueries in `FROM`: when either query has one and both then read a single table, filters, grain and formulas inside them are compared as if written in one `SELECT`. Before `broken` is reported, the legacy query is also proved directly against the replacement's columns; a proven pair is never `broken`. Nested queries over several tables are not flattened, so there a suspected difference is `unproven` unless the prover finds a counterexample or a legacy column is plainly absent.

#### semantic-parity: wildcards

`semantic-parity` expands the wildcards of the outer `SELECT` of each query (the legacy query, the replacement, and the fact and dimension queries of a star specification) to explicit column lists before it compares them: `*`, `t.*`, and each of these with `EXCEPT (...)` and `REPLACE (expr AS col, ...)`. The columns come from `--schema` in the order the schema declares them, so equal inputs give equal output. `EXCEPT` drops its columns; each `REPLACE` expression takes the position and the name of the column it replaces. An unqualified `*` needs a single table in `FROM`; `t.*` names one source of a join by its alias or table name and writes its columns as `t.col`. Names match case-insensitively. A wildcard is never guessed at:

| Situation | Result |
| --- | --- |
| No schema, or a schema that does not declare the table or its columns | `unknown`, code `missing_schema` |
| `EXCEPT` or `REPLACE` names a column the table does not declare | `unknown`, code `missing_schema`, naming the column |
| `EXCEPT` drops every column, `EXCEPT` and `REPLACE` name the same column, a column is replaced twice, a `REPLACE` entry has no `AS`, the qualifier names no source, or there is no `FROM` | `unknown`, code `invalid_request` |
| `*` over several sources, a wildcard over a subquery, an expression or a `STRUCT` value | `unknown`, code `unsupported_syntax` |

A `REPLACE` that changes a value is a difference like any other: the pair is `broken` with a `formula_drift` break on the column, or `parity_with_assumptions` when the replacement still derives the legacy column. The generated `derivation_sql` and `reconciliation_sql` list the expanded columns. The other inputs that stop the analysis are typed in the same way: a query that does not parse is `parse_error`; several statements, or a statement that is not a query, `statement_mismatch`; an empty query, a column mask that selects no output column and a star dimension without `join_keys`, `invalid_request`; a set operation, `QUALIFY` or `LIMIT`, `unsupported_syntax`. The `unknown_reason` scope says which input (`legacy SQL`, `replacement target`, `star dimension 'name'`, `column mask`), and no reason carries SQL text. See [unknown reasons](equivalence-contract.md).

#### semantic-parity: identical queries

When the replacement is a single query and it is the legacy query, `semantic-parity` decides at once, before it extracts the columns, applies the column mask or synthesizes a derivation. The two are identical when their parsed queries are equal after wildcard expansion: the same text, or text that differs only in layout, comments, the case of keywords and the case of unqualified function names. Identifier and literal spellings count, so `amount > 10` and `amount > 11` are different queries. The report is shaped like any `equivalent` report: `proof_status` is `proven`, `proof_reason` begins `the two sources are identical` (`... are identical after parsing` when the text differs), `admission_permitted` is `true` under every policy, `admission_rules` is `["proof.unconditional"]`, and `assumptions`, `breaks` and `unknown` are empty. `derivation_sql` reads each required column from the replacement by name, and a `--columns` mask is applied to that list (`masked_columns`, `ignored_columns`).

The full derivation and proof still run, unchanged, when the queries differ, for a star specification, and for an identical pair that this shortcut would claim more for than the full path models: a set operation, `QUALIFY` or `LIMIT`; a nondeterministic or run-dependent query (`RAND()`, `GENERATE_UUID()`, `CURRENT_TIMESTAMP()`, an order-dependent aggregate or window, sampling, a routine call); an output column without a name or with a repeated name; a column mask that names a column the query does not output; and a `*` whose columns no schema declares. `prove` states that identical text is the same query but proves a nondeterministic one only under a premise that admission refuses; `semantic-parity` leaves such a pair to the full path rather than state an unadmissible verdict of its own.

#### semantic-parity: models by name

`semantic-parity --model NEW --replaces OLD [--project DIR]` takes both sides from models of a Dataform project instead of SQL arguments (give no SQL and no `--star`). Names resolve as in `reduce`, `consolidate` and `prove-models`: an exact key, or the one key that ends with the name (`orders`, `core.orders`). A name that fits several models is an input error that lists the candidates (never any SQL); a longer name settles it. `ref()` is resolved from the project graph, so each side is the model's query with fully qualified table names. A model whose SQL has an expression the project cannot resolve without compiling (a `${...}` call) is an input error naming the model; give `--compiled FILE` (the output of `dataform compile --json`, default: `compiled` of `kumosql.yaml`), and the compiled SQL of each model is read instead of the raw file. `--project` defaults to `project_dir` of `kumosql.yaml`, else the current folder.

To compare one model across two project states, give `--model NAME` with `--base` and/or `--head`. Each is a folder or a git revision, read like `change-report` reads them (see [comparing git revisions](#comparing-git-revisions); `--repo DIR` names a folder inside the repository; a missing side is the project folder). `--replaces` names the old model when it was renamed. Revisions are read with the local `git` program, read-only: nothing is fetched, written or checked out.

`--inline-left` and `--inline-right` (comma-separated or repeated, model names or `all`) fold intermediate models into the old (left) or new (right) side as `WITH` tables, so both sides read the same upstream tables; `all` is every model that only that side reads, directly or not. Inlining is the view-like substitution of the model's query, so only a plain table or view is folded. A model that is incremental (or whose type cannot be read), runs pre or post operations, has an expression that cannot be resolved, is not a plain query, or returns different rows on different runs (`LIMIT`, `RAND`, a clock) is refused with the reason, and so is a name the side does not read. Nothing is skipped silently.

The report gains `left` and `right`: `model` (the key), `file` (project-relative), `sql` (what was compared, with the inlined models folded in), `revision` (for a git side) and `inlined`. `--old-model` and `--new-model` default to the resolved keys, so [known differences](known-differences.md) with `models` match by name.

The `prove` and `query-containment` responses include `proof_outcome` and `admission`. Check `admission.permitted` before acting on evidence and inspect `admission.reasons` for the decision codes. A proof can succeed under premises the default policy refuses. Containment compares columns by position and never permits substituting one query for the other. It compares neither output names nor types, so `query-containment` admits a proof only with `--columns-by-position`, which says that you rely on positions or have checked the columns yourself. `--contracts` and `--admit universal,data` accept the premises a proof rests on. The `rewrite` response also includes `admission`. An unchanged input needs no proof. See [proof admission](equivalence-contract.md#admission-in-rust).

## Offline guarantee

kumosql has no online mode. It never connects to a warehouse or any other service, sends no telemetry, and writes no files unless you ask: `prove --record FILE` writes one [proof record](proof-records.md), `reduce --proof-cache DIR` and `minimize --proof-cache DIR` keep a cache folder, `--cache` (or `--cache-dir DIR`, or `cache: true` in `kumosql.yaml`) keeps an [analysis cache](analysis-cache.md) folder that `kumosql cache clear` empties, `reduce --resume FILE` and `minimize --resume FILE` write a search state file, `apply-plan --write` writes a proven final state into the project folder (`plan-refactor` never writes), `data-profile --save` writes profiles in the profile folder, `asset-index add` and `refresh` write the index file, `workbook patch` writes a workbook with `--apply` or `--output FILE`, `sqlx-config edit` writes its plan with `--output FILE` and edits `.sqlx` files with `--apply`, `report-dependencies` writes its result with `--output FILE`, and `rename-asset` writes its plan with `--output FILE` and edits the files that name a table with `--apply`. It reads local inputs, including scripts referenced by a job manifest. `--offline` is the default and only mode. The flag is accepted on every analysis command so scripts can state it explicitly. `serve --equivalence` and `serve --synthetic` also run locally, using the built-in prover and evaluator.

## Common flags

| Flag | Meaning |
| --- | --- |
| `--schema <FILE>` | A table schema file in the nested shape (`{"proj.ds.t": {"fields": [{"name": "c", "type": "RECORD", "fields": [...]}]}}`), as a column map (`{"proj.ds.t": {"columns": {"c": {"type": "STRING", "mode": "REQUIRED"}}}}`, see [column maps](pipeline-analysis.md#column-maps)) or as `INFORMATION_SCHEMA.COLUMNS` rows (CSV, a JSON array, or JSON lines). A table object may carry `"column_source"` (`declared`, `snapshot`, `inferred_from_usage`); a snapshot is labeled `snapshot`, and an `inferred_from_usage` list is partial, so it never expands a `*` and is not a table's declared columns in a proof. |
| `--offline` | The default and only mode. Changes nothing. |
| `--pretty` | Indents the JSON. Without this flag, output is one compact line ending in a newline. |
| `--cache`, `--cache-dir <DIR>`, `--no-cache` | Global. Keep an on-disk [analysis cache](analysis-cache.md) of script readings and column traces so a second run re-analyses only what changed: off unless asked, in `DIR` (default: the per-user cache folder), never inside the project. `--no-cache` writes nothing and beats the other two and the config key. Hit and miss counts go to stderr; the JSON is identical with or without the cache. |

## Compiled Dataform input

Most teams already run `dataform compile --json` (or an equivalent compile script) in CI. Pass its file to a project command with `--compiled FILE` (`--compiled-graph` is an alias), and the command reads the exact SQL Dataform will run instead of masking `${...}` expressions and `includes/` helpers:

| Command | Flag |
| --- | --- |
| `actions`, `transforms`, `reduce`, `shared-models`, `overlap`, `rollups`, `consolidate`, `prove-models`, `view-candidates`, `repeated-work`, `advisor`, `table-profile`, `duplicate-drift`, `metric-candidates`, `metric-diff`, `incremental`, `find-expression`, `definition-conflicts`, `policy-tags`, `boundary`, `shared-logic`, `filter-pushdown`, `report-map`, `table-usage`, `workload`, `model-costs`, `measured-savings`, `facts`, `facts-propagate`, `assertions`, `pipeline-graph`, `impact`, `schema-change`, `project-checks`, `column-docs`, `coverage`, `infer-schema`, `duplicates`, `metric-definition`, `metric-proof`, `metrics consistency`, `metrics acknowledge`, `job-lineage-compare`, `equivalence suggest`, `mcp serve` | `--compiled FILE` for `PROJECT_DIR` |
| `untangle` | `--compiled FILE` for `PROJECT_DIR`, `--compare-compiled FILE` for `--compare` |
| `change-report`, `ci-check` | `--base-compiled FILE` for `BASE`, `--compiled FILE` (or `--head-compiled`) for `HEAD` |
| `warehouse-lineage`, `fingerprint-sql`, `check-malloy`, `serve`, `to-sqlx`, `cube-plan`, and the commands that take [declarations from a project](#declarations-from-a-project) | `--compiled FILE` for the folder of `--project` |
| `lineage` | `--compiled FILE` alone, as before with `--compiled-graph` |
| `minimize` | `--compiled FILE` for the graph that defines the columns of the tables `TABLES_JSON` reads but does not define (see [column sources](#reduce-and-minimize-shared-with-tables-and-column-sources)); `--facts FILE` for the `unique_keys` and `not_null` columns of those tables (a step rests on one only with `--admit data`) |

`model-reuse` compares two SQL texts, so it has no project to compile. `table-profile --sql`, `view-candidates --workload` and `incremental --sqlx` run on a query, a workload or a single model instead of a project folder: there `--compiled` (and the `compiled` key of `kumosql.yaml`) is ignored and the output has no `resolution` member. The same holds for the commands of `--project` when that flag is absent, except that a `--compiled` given on the command line without `--project` is then refused (`cube-plan` ignores it). `--compiled` and the `compiled` key work the same on every command in the table: the flag wins over the file, and `--no-config` ignores the file.

A model that only the graph lists (for example one a JavaScript loop publishes) is part of the project for every command in the table, so it shows up in `overlap` and `rollups` targets and candidates, `view-candidates` and `repeated-work` findings, `advisor` and `metric-candidates` entries and `incremental` scans, and `metric-diff` and `consolidate` can name it. `shared-models` proves its patches on the graph's SQL (`Pipeline::compiled_keys`): a model whose `.sqlx` text holds `${...}` expressions that the loader cannot resolve is checked on the compiled query, never on the masked template, while the patch itself still edits the `.sqlx` file as written. A copy of a repeated WITH table in an action that has no `.sqlx` file (a JavaScript-generated one) is listed in its group but marks the group as not extractable, since there is no file to patch.

With a graph, its SQL, targets, dependencies and declarations are the source of truth for every action it lists. `PROJECT_DIR` still supplies the project-relative `.sqlx` paths (reports point at them and patches are written to them) and any action the graph does not list, which stays read from raw files. The graph never replaces file text: a patch from a compiled run edits the original `.sqlx`, and `${...}` expressions and `js` blocks stay byte for byte where it does not edit them.

Every report says how many actions came from each side in a `resolution` object (`from_compiled_graph` and `from_sqlx`; `change-report` and `ci-check` have one for `base` and one for `head`, `cube-plan` and `to-sqlx` have none, `untangle` adds `compare_resolution`). A declaration and an assertion count as actions; `resolution.assertions` (`from_compiled_graph` and `from_sqlx`) counts the assertions among them apart, so the models and declarations are the rest. Without a graph every action counts under `from_sqlx`. The graph is read from the local file only: KumoSQL does not run Dataform.

Without a graph, the loader evaluates a safe subset of `includes/*.js` itself. See [pipeline analysis](pipeline-analysis.md#includes-helpers-without-a-compiled-graph).

`--schema` is used by `malloy resolve` (record paths such as `customer.address.city`), `transforms`, `lineage` (stars, and columns that name no table), `incremental` (the columns of source tables), `project-checks` (partitioned source tables), `change-report`, `mcp call`, `facts` and `assertions` (declared tables), `serve` (column types of base tables and the target) and `prove` (column names and types). `actions`, `malloy`, `containment` and `checks` accept and validate it. A missing or unreadable schema file is an input error there too, but it does not change the report. Asset scans and `mcp tools` take only `--pretty` and `--offline`.

## Project config

An optional `kumosql.yaml` at the repository root supplies the project folder, schema, usage exports and other settings, so commands can run with no arguments. Flags override it; `--config FILE` and `--no-config` choose or skip the file; `kumosql config [--explain]` prints the resolved settings and where each came from. See [config.md](config.md).

## The envelope

Analysis reports and errors start with the same two keys:

```json
{"schema":"kumosql/actions/v1","kumosql_version":"0.4.4", ...the report's fields... }
```

`schema` identifies the document type and its version as `kumosql/<command>/v1` (use `malloy-resolve` for `malloy resolve` and `error` for errors). `kumosql_version` is the version of the binary that wrote the document. `kumosql schema <command>` prints the JSON Schema (draft 2020-12) for each type, without the report envelope. The schemas are also kept in [`crates/kumosql-api/schemas/v1`](../crates/kumosql-api/schemas/v1).

When a config file was used, a `config` member (`path` and `sha256` of the file) follows `kumosql_version`; without one the output has no such member.

Anything kumosql could not read is listed in an `unknown` (or `unread`) array. It is never skipped silently and never causes a crash.

## Repository roots and project discovery

A command that loads a Dataform project accepts a repository root as its project folder. kumosql finds the project below it, so `kumosql untangle .` works from the root of a repository that also holds `node_modules`, generated sites and notebooks.

- A folder is a project when it holds `workflow_settings.yaml`, `workflow_settings.yml` or `dataform.json`, or else a `definitions/` folder.
- If the folder you give is itself a project, it is used and nothing is searched. This is the case for every project folder that worked before.
- Otherwise the folders below it are searched (links are not followed; a found project is not searched further). One candidate is used. **Several candidates are an error** (`bad_input`) that lists them, for example `found 2 Dataform projects (analytics, reporting); give the project folder`: pass the folder you want, or add an `ignore` glob for the other. No candidate is not an error: the folder you gave is read as it is, as a plain folder of `.sql` files.
- `node_modules`, every hidden folder (a name starting with `.`) and every folder matching an `ignore` glob of `kumosql.yaml` are never entered. A glob without `/` matches a folder name at any depth (`legacy_*`); a glob with `/` matches the path relative to the folder you gave (`docs/site`, `**/generated`).

The document of every such command gets a `project` member after `kumosql_version` (`projects`, one entry per folder, for a command that compares two folders):

```json
"project":{"folder":"analytics","ignored":{"count":2,"folders":[{"path":".github","reason":"hidden folder"},{"path":"node_modules","reason":"node_modules"}]}}
```

`folder` is the project folder relative to the folder you gave (`.` when it is that folder). `ignored` lists the skipped folders, sorted by path, with their count; `reason` is `node_modules`, `hidden folder`, `ignore pattern "<glob>"` or `unreadable: <kind>` (a folder that could not be listed). Paths inside the project in other fields (such as an action's `file`) stay relative to the project folder.

A project folder that cannot be read is an error document that names the path, relative to the folder you gave and with forward slashes, and the OS error kind in words, never the raw OS message (which can hold an absolute path), for example `cannot read analytics/workflow_settings.yaml: permission denied`. This covers the given folder itself and a settings file that is there but cannot be read. A folder below it that cannot be looked into during the search is skipped and listed in `ignored` with the reason `unreadable: permission denied`. A source file inside the project that cannot be read does not stop the run: it is listed in `unknown` or `unread` with its path and reason, as before.

## Comparing git revisions

`change-report` and `untangle --compare` take a folder or a git revision for each side, in any mix:

```sh
kumosql change-report --base origin/main --head HEAD
kumosql change-report origin/main HEAD --repo analytics
kumosql untangle HEAD~5 --compare HEAD --repo analytics
kumosql change-report v1.2.0 ./analytics
```

`--base` and `--head` are the same as the two arguments (use one form or the other). The untangle base is its `PROJECT_DIR`.

**Folder or revision.** A value starting with `git:` is a revision (`git:main` is the branch even when a folder `main` exists). Otherwise an existing folder is a folder. Anything else is tried as a revision that names a commit (a branch, tag, remote-tracking branch such as `origin/main`, `HEAD~2`, or a full or abbreviated commit id). A value that is neither is a `not_found` error that says so; nothing is guessed. A branch that shares its name with a folder is reached with `git:<name>` or `refs/heads/<name>`.

**Which repository, and which folder of it.** `--repo DIR` names a folder inside the repository. Without it the repository holding the folder side is used (the first, when both are folders), else the one holding the current folder. The folder the repository is entered at is also the project folder inside every revision: `--repo analytics` reads `analytics/` of each commit. Project discovery then runs below it exactly as for a folder, with the same `node_modules`, hidden-folder and `ignore` rules, so a repository root with one Dataform project works, and one with several asks you to name the folder. A subfolder that does not exist in a commit is an error that names it.

**What is read.** Only committed files: the working tree, the index, and untracked and ignored files are never read, so they cannot leak into a comparison. The files are read with the same filters and limits as a folder (`.sqlx`, `.sql`, `.js`, Dataform settings; 20,000 files and 256 MiB at most, checked before any file is read). Symbolic links (mode `120000`) and submodules (`160000`) are never followed or read: each is reported as a gap (`linked_path`, `submodule_path`) in `diagnostics`. Paths that could not be written safely are skipped as `path_rejected`.

**The output** records where each side came from. `change-report` has `snapshots.base` and `snapshots.head`; `untangle` has `snapshot` and `compare_snapshot`:

```json
"snapshots":{"base":{"kind":"git","ref":"origin/main","commit":"4cb5fca77e3fc1dd7045ae2a974c56f5af943f3d","working_tree_ignored":true},"head":{"kind":"folder","working_tree_ignored":false}}
```

`commit` is the full commit id the revision resolved to; `working_tree_ignored` is `true` for a revision and `false` for a folder (read as it is on disk). A folder side carries no commit.

**Local side effect.** A revision is read by running the `git` program on this computer, read-only: `git rev-parse` resolves the revision, `git ls-tree` lists the commit and `git cat-file --batch` reads the files. This is a local subprocess, not a network call: nothing is fetched, checked out or written, the index is not refreshed (no `git status`), no lock is taken (`--no-optional-locks`, `GIT_OPTIONAL_LOCKS=0`), no credentials are used or prompted for, and missing objects of a partial clone are not downloaded (`GIT_NO_LAZY_FETCH=1`), so a revision not yet fetched is reported as unreadable. `git` must be on `PATH`; without it a revision is a `not_readable` error and folders work as before. The repository is treated as untrusted input: the listing size, file count and total bytes are capped, and no file contents appear in an error.

## Untangle: groups, axes and noise control

`kumosql untangle` scores a project along six **axes**: `complexity`, `duplication`, `depth` (report-on-report chains and excess DAG depth), `wrappers` (reshape-only models), `filter_drift` (diamonds whose branches filter differently) and `orphans` (unused models, with `--usage`). The output's `axes` lists each axis with its `weight`, its `total`, and every model's `score` and `share` of that total. A finding's penalty is split equally over the models it names. `total_score` is the sum of the weighted axis totals; `score_weights` in [`kumosql.yaml`](config.md) multiplies an axis (default 1), and `components` always stays unweighted.

`untangle` and `pipeline-graph` also explain dependency cycles. `untangle` adds a `cycles` object (absent when the project has none) with `true_cycles` and `benign` lists; `pipeline-graph` adds the same as `cycle_details` (`cycles` and `benign`). Each cycle has its `class`, its `edges` in order and every edge's `origins` with `file` and 1-based `line`; `capped` and `limits` say when cycles or edges were left out. It reads the same analysis and changes no score, finding or fingerprint. See [pipeline analysis](pipeline-analysis.md#dependency-cycles).

```sh
kumosql untangle analytics --group-by tag --group-by folder
kumosql untangle origin/main --compare HEAD --group-by tag
kumosql untangle analytics --top 20 --kinds exact_duplicate,repeated_expression --min-nodes 12
kumosql untangle analytics --suppressions untangle-suppressions.yaml
```

**Groups (`--group-by`, repeatable).** `tag` (one group per tag), `tag-group` (one group per entry of `tag_groups` in the config: a model is in the group when it has any of the group's tags, compared case-insensitively), `folder` (the first folder below `definitions`; a file directly in `definitions` is `(root)`) and `schema` (the model's target schema). A model without a group is in `(none)`. `groups` has one entry per grouping with `total_models` and `total_score`, and for each group its model count, `score`, `share` of the total, finding count and weighted score per axis. A model with several tags counts fully in each of its tags and once in the totals, so shares of a grouping can add up to more than 1. Every finding carries `groups`: its groups per grouping. With `--compare`, `diff.group_deltas` lists the change of each group (score, models and axes), largest absolute change first; a group on one side only is compared with an empty group.

**Findings: top N.** The findings are ranked by `impact`, `size x copies x readers`: `size` is the AST node count of the duplicated SELECT or expression (1 for findings without a size), `copies` the number of models the finding names and `readers` 1 plus the models downstream of them. By default only the **top 50** are listed. `--top N` changes the limit; `--top 0` or `--all` lists every finding. The listing never changes the scores. `findings_summary` says how many findings there are and where the unlisted ones went, so nothing disappears silently: `total = shown + hidden_by_filters + suppressed + hidden_by_top`, with the same counts per kind in `by_kind`.

**Filters.** `--kinds a,b` lists only those kinds (`exact_duplicate`, `near_duplicate`, `repeated_expression`, `repeated_case_ladder`, `shared_join_shape`, `wrapper_model`, `report_chain`, `diamond_drift`, `excess_depth`, `orphan_model`). `--min-nodes N` hides duplicate and repeated-code findings smaller than N AST nodes; findings without a size (chains, depth, wrappers, drift, orphans, join shapes) are kept. Hidden findings are counted in `hidden_by_filters`.

**Repeated expressions.** One finding per expression: `sites` lists each model and place (`column name`, `WHERE`, ...; never a line number) with a count. A small expression that only occurs inside a larger repeated one, in the same models and places, is part of that finding (`detail` says how many sub-expressions it covers) and is charged once.

**Diamond filter drift.** A `diamond_drift` finding is one per model and shared ancestor. Its `drift` object counts the `branch_pairs` that meet there and lists each pair whose filters are not provably the same. Filters are compared by meaning with the predicate prover, not as text, so alias, spacing, case and conjunct-order differences never produce a finding. Each drifted pair has a `relation`: `subset` (one branch keeps every row the other keeps, and `narrower` names the stricter one), `disjoint` (no row passes both), `conflicting` (they overlap, but each keeps rows the other drops) or `undecided` (the prover could not settle it, so nothing is claimed). `first_only` and `second_only` list the predicates that differ. For `subset` and `conflicting`, `examples` holds a row of ancestor column values that one branch admits and the other drops (two rows for `conflicting`, one per direction). Every example is evaluated against both filters with the local evaluator before it is reported; when no row can be checked the pair is `undecided` with a `note`, and no row is made up. Where a branch passes through several models, same-named columns are treated as the same term. The finding's `impact` is the drifted pairs times the models times the readers, times one plus the model's query and view counts when `--usage` is given. All of this runs on your machine.


**Fingerprints.** Each finding has a `fingerprint` of 16 hex characters: a digest of the finding kind, the normalized SQL it is about (the canonical form the duplicate and expression analyses use: whitespace, keyword case, comments and operand order do not matter) and the model keys. Never a line number or raw text. Reformatting a model keeps the fingerprint; changing what the duplicated code does, or the set of models, changes it. A near-duplicate finding is identified by its models only, so it stays the same while the copies drift. [`kumosql baseline write`](baseline-gates.md) stores every fingerprint, so a gate can tell a new finding from existing debt.

**Suppressions (`--suppressions FILE`).** A local YAML or JSON file (at most 1 MiB and 10,000 entries) read once, never written:

```yaml
suppressions:
  - fingerprint: 0123456789abcdef      # one finding
    reason: summary mirrored on purpose for two audiences
    expires: 2027-03-01                # optional ISO date
  - models: [shop.orders_exec, shop.orders_ops]   # findings that name both models
    kind: exact_duplicate              # optional: only this kind
    reason: kept identical by design
  - glob: "shop.staging_*"             # findings whose models all match (* and ?)
    reason: staging copies are generated
```

Each entry has exactly one of `fingerprint`, `models` or `glob`, and a `reason`. Names match case-insensitively on the model key. A suppressed finding is not listed; it is counted in `findings_summary.suppressed`. The scores still include it. `suppressions` in the output lists every entry with its `status`: `applied`, `expired` or `unmatched` (a live entry that matches no finding: probably stale), and `matched_findings`. An entry whose `expires` date is before today is **expired**: it is reported and not applied, so its findings are listed again. It still applies on the day it expires. Today is the system date (UTC); `--today YYYY-MM-DD` fixes it for reproducible runs, and `suppressions.today` records the date used. A malformed file is an input error that names the entry's position, never its contents. The `suppressions` key of `kumosql.yaml` sets the file, relative to the config file; the flag wins.

`untangle --stats FILE`, `--dry-run-bytes FILE` and the rate flags add `model_costs` (and `compare_model_costs` with `--compare`): the estimated bytes, slot time and money of each model beside its score, each with its source or the input that is missing. No score, finding or group changes. See [cost estimates](cost-estimates.md).

**Models made for readers outside the project.** `untangle --endpoint MODEL` (repeatable) names a model that a dashboard or another project reads. It may be a plain `SELECT *` over another model, and it ends a report chain. `--generated-model MODEL` (repeatable) marks one model as generated, as `--generated-tag` and `--generated-path` do for a tag or a folder. Both take the model's key, `schema.name` or name, and `baseline write` and `baseline update` take the same flags.

## Exit status

| Status | Meaning | stdout | stderr |
| --- | --- | --- | --- |
| `0` | The report was printed, even if it lists unknown entries | The report | Nothing |
| `3` | A gate flag tripped (`metrics consistency --fail-on new-metric-divergence`, the `untangle` baseline gates, `change-report --fail-on behavior_change`, `report-dependencies` with a table that has no BigQuery name, or a `baseline update` that would record a regression; see [CI gates](baseline-gates.md)): the report was printed in full | The report (or its Markdown or SARIF form) | One line per tripped gate, `kumosql: gate ... failed: ...` |
| `2` | An input error: a missing or unreadable file or folder argument, a bad `--schema` file, an unreadable profiles file, or bad arguments (including a containment selector that matches no profiled column) | A `kumosql/error/v1` document | One line, `kumosql: error: ...` |
| `1` | An internal error, which is a bug in kumosql | A `kumosql/error/v1` document with kind `internal` | One line, then `kumosql: panic at <file>:<line>:<col>` when a panic caused it |

```json
{"schema":"kumosql/error/v1","kumosql_version":"0.4.4","error":{"kind":"not_found","message":"the project folder my_project does not exist"}}
```

`error.kind` is one of `not_found`, `not_readable`, `bad_schema_file`, `bad_input`, `bad_arguments`, or `internal`. Messages refer to files by name only. They never include file contents or SQL. `--help` and `--version` print plain text and exit with status 0.

### Debugging a panic

A panic inside kumosql is a bug. It becomes an `internal` error document, and stderr gets one more line with the place in kumosql's own source where the panic was raised, such as `kumosql: panic at crates/kumosql-analysis/src/model_reuse.rs:1950:33`. The line never includes the panic's message, which could quote SQL or data from your input, and never a folder outside the source tree (a dependency's path starts at its crate folder). Include it when you report the bug.

Set `KUMOSQL_DEBUG_PANIC=1` (or `true` or `yes`) to keep Rust's default panic output instead: the full panic message on stderr, plus a backtrace when `RUST_BACKTRACE=1` is also set. That message can contain SQL, table names or values from your input, so use it only on your own machine and review it before you share it. Any other value, or no value, keeps the default location line. The Python bindings and the MCP server honor the same variable (see [Python](python.md) and [MCP server](mcp-server.md#failures)).

```sh
KUMOSQL_DEBUG_PANIC=1 RUST_BACKTRACE=1 kumosql reduce my_project --keep core.report
```

## Markdown and SARIF output

`change-report`, `untangle` and `project-checks` take `--format json|markdown|sarif` (default `json`), `--json-link URL` (an http or https link to the full JSON, written into the Markdown) and `--max-chars N` (the Markdown's size limit, 200 to 1,000,000, default 60,000). `metrics consistency` has `--format` and `--json-link` too. Markdown is a summary table and collapsible details that never cut a row or a block; SARIF 2.1.0 has the findings at the `.sqlx` file and line, with rule ids and severities. Neither has a JSON Schema, and both are deterministic. See [Markdown and SARIF for pull requests](ci-output.md).

```sh
kumosql change-report origin/main HEAD --format markdown --json-link "$ARTIFACT_URL/report.json"
kumosql untangle origin/main --compare HEAD --format sarif
kumosql project-checks . --format sarif --max-chars 20000
```

## Determinism

The same inputs always produce the same output, byte for byte, on every run and every OS:

- Output has no timestamps and no absolute paths. File paths are relative to the folder you pass (or to the project folder found under it; see `project.folder`) and use forward slashes.
- Object keys follow a fixed order, and lists are sorted as each report specifies (actions by schema, name, and file; Malloy sources by name, then file; transform tables by key). Results do not depend on the order in which files were created.
- Lines end in `\n` on every OS.

`reduce --work-budget UNITS` (and `minimize --work-budget UNITS`) stops the rewrite search after a fixed amount of prover work instead of a time, so equal inputs and an equal budget give equal output except `seconds` ([work budgets](proof-records.md#deterministic-work-budgets)). Time limits can affect long analyses. Each `serve --equivalence` proof attempt has a 20-second limit (`--timeout-seconds`). Column lineage uses the pipeline limits of 60 seconds per model and 600 seconds overall by default. The environment variables `KUMOSQL_LINEAGE_MODEL_SECONDS` and `KUMOSQL_LINEAGE_SECONDS` override those limits. Check `gaps` for `lineage_skipped`.

## Commands

The examples come from the fixtures in [`crates/kumosql-cli/tests/fixtures`](../crates/kumosql-cli/tests/fixtures). Long output is shortened with `...`.

### `kumosql actions <project-dir>`

Loads the Dataform project folder offline. It does not run JavaScript or compile a graph.

```sh
kumosql actions my_dataform_project
```

```json
{"schema":"kumosql/actions/v1","kumosql_version":"0.4.4","actions":[{"name":"orphans","schema":"core","database":"proj","type":"view","file":"definitions/marts/orphans.sqlx","tags":[],"disabled":false,"refs":[],"unresolved_refs":["missing_table"],"assertions":{"unique_key":[],"non_null":[],"row_conditions":[]}},{"name":"summary","schema":"core","database":"proj","type":"table","file":"definitions/marts/summary.sqlx","tags":["daily"],"disabled":false,"refs":[{"database":"proj","schema":"raw","name":"orders"},{"database":"proj","schema":"raw","name":"regions"}],"unresolved_refs":[],"assertions":{"unique_key":[["region_name"]],"non_null":["region_name"],"row_conditions":["revenue >= 0"]}},...],"unknown":[{"file":"definitions/broken.sqlx","code":"sqlx_parse_error","reason":"SQLX error: unterminated SQLX block"}]}
```

#### Generated files

A file whose header carries the generated-file marker (default `-- Generated from {spec}. Do not edit.`, set with `generated_marker` in [`kumosql.yaml`](config.md#generated-files)) is listed in an optional `generated_files` array, ordered by file. The array is absent when no file is marked.

```json
"generated_files":[{"file":"definitions/fct_sales.sqlx","spec":"specs/sales.yaml","action":"proj.core.fct_sales","reasons":[]},{"file":"definitions/dim_shop.sqlx","spec":null,"action":null,"reasons":["name_collision"],"conflicts_with":"definitions/shops/dim_shop.sqlx"}]
```

`spec` is the path the marker names, relative to the project root with forward slashes. It is recorded, never opened. `action` is the key of the action the file defines. `reasons` says why the file is not a live, configured action, as one or more of `no_config_block`, `disabled_action`, `name_collision`, `spec_outside_project`, `spec_not_named`, `unreadable_file`, `outside_definitions`, `in_nested_project` and `defines_no_action`. A file with no `action` always has at least one reason. A spec outside the project (absolute, or climbing out with `..`) gives `spec_outside_project`, `spec: null`, and the path is not echoed.

`reduce` leaves a generated file as written: it is never rewritten, deleted or folded away, and everything it reads stays. `consolidate` refuses a generated target or member. Both name the spec. Pass `--include-generated` to allow the edit. The `reduce` document gets a `generated` array with each generated file and whether the patch edits it (`edited`), and its `removed` and `fixed` entries for a generated file carry `generated_from` with the spec.

### Reduce: the keep-set and the preview

`reduce` deletes or folds every action the kept outputs do not need, so what it keeps decides what disappears. Besides `--keep NAME` (repeatable) it builds the keep-set from these inputs, and writes the set it used to the output:

- `--keep auto` keeps every action that no other action reads. A reader that is an assertion does not count: a table that only assertions read is still an output. A JavaScript file that mentions the table counts as a reader.
- `--usage FILE` (repeatable; also the `usage` config key) takes the tables a usage export names: the CSV or JSON files `untangle --usage` reads, a `kumosql assets` report (its `references`), or any [consumer export](external-consumers.md) (every table a consumer reads). Every action a table name matches is a root. A name that fits several actions (`orders` against `shop.orders` and `ops.orders`) keeps all of them. Names that match no action are listed in `usage_exports.unmatched`.
- `--protect-schema GLOB` and `--protect-name GLOB` (repeatable; also `protected` in the config file) make every action whose schema or name matches a root.
- `--keep-file FILE` reads a keep-set saved from an earlier run: the `keep_set` member of a reduce document, or the whole document. Its entries are used as given, not recomputed. The accepted fields are `explicit` and `auto_roots.{no_readers,usage_exports,protected}`, each a list of action names; a file with none of them, another member under `auto_roots`, or a member that is not a list of names is refused with an error that names the accepted fields.

Any one of these inputs is enough: `kumosql reduce PROJECT --usage views.csv` (or a `usage` or `protected` key in `kumosql.yaml`) needs no `--keep`. With no root at all (no `--keep`, `--keep-file`, `--usage` or protected pattern) `reduce` fails with `bad_arguments`. When the roots given match no action (a usage export whose tables are not in the project, say), it fails with `bad_arguments` saying the keep-set is empty.

A root is never deleted, rewritten away or folded into another action. If only a usage export or a protected pattern keeps an action, `keep_refusals.refused` lists it with the evidence and the flag that would release it. `--allow-delete ACTION` (repeatable) lets one such action go; it is then listed under `keep_refusals.allowed`, and still shows `in_usage_export: true` in its deletion entry. A name given to `--keep` is never released by `--allow-delete`.

The output has `keep_set`: `{explicit, auto_roots: {no_readers, usage_exports, protected}}`. Save that member to a file and pass it back with `--keep-file` to repeat the run with the same roots, or edit it first.

`reduce` removes or folds a table only when it can follow every read of it into a rewrite. A table stays as a table when an action that is kept as written reads it (incremental, operations, pre or post operations, not a single query, expressions that cannot move, project variables as values, pinned or generated), when a surviving model reads it in a way its SQL does not name (a declared dependency, a pre or post operation, a helper), or, with `--compiled`, when the graph shows such a read, including by an action only the graph defines. With `--compiled`, a model holding an expression the files alone cannot expand keeps every table the graph shows it reading. A patch that would still remove a table something reads is reported with `verified: false`. Without a graph that lists it, an action holding an expression that was not evaluated may read any table, so `reduce` and `plan-refactor` then remove and rewrite nothing, and `verify`, `change-report` and `ci-check` do not call it or anything reading it unchanged or proven (see [what is not evaluated is not known](pipeline-analysis.md#what-is-not-evaluated-is-not-known)).

`--preview` plans only: it proves nothing, offers no patch and sets `verified: false` and `preview: true`. `deletion_groups` lists every deletion and fold by reason, each with its evidence: `no_readers` (nothing reads it), `only_assertion_readers`, `unneeded_by_kept_outputs` (read only by actions that also go), `no_longer_read` (an action that read it was rewritten and no longer does), `folded` (merged into another action, found by the rewrite search, so planned rather than proved), `assertion_dropped` and `declaration_unused`. Each item gives its readers and whether a usage export names it. Add `--no-rewrite` to skip the rewrite search: the preview is then instant and lists deletions only. `deletion_groups` is also in a normal run's output.

### Reduce: assertions

An assertion is a guard, so `reduce` keeps every standalone assertion that checks a table a kept action reads: a declared source a kept model joins, a model, or a kept output itself, also when the reduction folds the intermediate in between. Everything such an assertion reads stays with it, and one that reads a table with a declared key or NOT NULL column stays as written. An assertion goes only when it checks nothing a kept action reads. A table with `assertions` in its config that a kept action reads is not folded away, unless its checks go somewhere that still runs them: a table that stays, proved to return the same rows on the checked columns, already states them (`subsumed`), or, with `--migrate-assertions`, they are added to such a table's config or written as new standalone `type: "assertion"` files over the folded table's own query (`migrated`). A table whose checks cannot all be placed stays.

`--keep-assertions strict` never drops any assertion, standalone or in a table's config, and keeps every table with config assertions (`--migrate-assertions` has no effect with it). The bare `--keep-assertions` is the default behaviour.

The output lists what happened to each assertion, additively in `kumosql/reduce/v1`:

- `retained_assertions`: `model`, `path`, `kind`, `handling` (`as_written` or `proved_same_rows`) and `kept_by`, the dependencies that keep it (`checks_kept_input` with the `table` and the actions that `read_by` it, `checks_kept_action`, `config_assertions_on_kept_table`, `named`, `supplies_fact` and `strict_mode`).
- `dropped_assertions`: `model`, `path`, `why`, a `code` (`checks_nothing`, `checks_unneeded_tables`, `table_removed`) and the tables it `checks`.
- `assertion_mode`: `guarding` or `strict`.
- `migrated_assertions`: one entry per check of the config `assertions` of a removed intermediate: `model`, `path`, `check` (`kind` `uniqueKey` with `columns`, `nonNull` with `column`, `rowConditions` with `condition`), `status` (`subsumed` or `migrated`), `target` (`kind` `config` or `standalone`, `model`, `path`), `why` and `reproved` (the rows the check reads re-proved against the patch). `migrate_assertions` says whether `--migrate-assertions` was in effect. See [project reduction](upstream/docs/project-reduction.md).
- `fact_dependencies` (when a source declares a key or NOT NULL column): each fact, who supplies it (`supplied_by`: assertions whose mined fact states it, or the declaration alone), the kept outputs whose proofs may rest on it (`used_by_proofs`), `stripped` with the reason it was `withheld`, how a usable fact was admitted (`admitted_as`), and its `check_sql` under `--data require_check_sql`. A fact stated by an assertion that is dropped or disabled is removed before the search, so no move rests on it. See [refactor admission](#refactor-admission-assertions-assumed-to-pass).

### Two models of one project

`prove` compares two queries; `prove-models` compares two models of a Dataform project and reads the models upstream of them too:

```console
kumosql prove-models PROJECT_DIR daily_sales daily_sales_v2 --schema schema.sql --pretty
```

Upstream models that are proved equal stand for each other (`lemmas`), then the two models are compared (`method: "layers"`). When that is not enough, the upstream models are pasted in as subqueries (`inlined`). Columns are compared by position. A model resolves by its full name or by the last parts of it that name one model.

`status` says what was found, and `admission.permitted` whether one model may replace the other under the flags given:

| `status` | Meaning |
| --- | --- |
| `equivalent` | Proved. `assumptions` lists what the proof rests on; `admission` can still refuse it. |
| `not_equivalent` | `counterexample` holds generated rows of the source tables on which the two return different rows. It is given only when both models can be written over source tables alone. `--search-trials`, `--search-rows` and `--search-seed` bound the search. |
| `conditional` | With `--conditions`: the two are equal if every entry of `conditions` holds. Nothing establishes them, so it is never admitted. |
| `unknown` | Neither. An incremental model, one with pre or post operations and one that may be disabled are not compared, because their rows are not those of their query. |

What the proof may rest on follows [refactor admission](#refactor-admission-assertions-assumed-to-pass), with two more sources:

- `--contracts FILE`: facts the project does not state, such as a key of a source. By default only contracts that an enabled assertion states take part. The others are listed in `excluded_contracts`.
- `--equivalences`: the tables that `kumosql equivalence add --whole` saved as equal, from the KumoSQL data folder or `--data-dir DIR`. They are used only when no admitted proof does without them, and the ones used are listed in `equivalences`. No assertion states an equivalence, so only `--admit data` admits such a proof. Entries for some columns, or for renamed ones, are listed in `skipped_equivalences`.

`--stable-selection`, `--same-tie-breaking`, `--congruence` and `--shared-choice` work as they do for `consolidate` and `reduce`. Nothing is run and nothing is written. From Rust: `kumosql_api::prove_models`.

### Refactor admission: assertions assumed to pass

`reduce`, `verify`, `apply-plan`, `consolidate`, `model-reuse` and `prove-models` may rest a proof on a declared unique key or NOT NULL column when an **enabled, retained** Dataform assertion of the project states it: KumoSQL assumes the assertion passes. The assertion may be in the `config` of a table, or a file of its own, also about a declared source. This is the default. Such a proof is reported with `proof_outcome: "conditional"`, never as unconditional or verified; every fact it rests on is listed in `fact_dependencies` (`admitted_as: "assumed_passing_assertion"`, with the assertion that states it) and in `assumptions` ("assumed to pass: the enabled assertion ... (not checked by KumoSQL)"). `fact_admission` reports what the run allowed: `assume_assertions`, `authorized_facts`, `accept_error_scope`, the facts `assumed`, and the facts `withheld` with a reason.

A fact is never assumed when:

- its assertion is disabled, or its `disabled` is computed (for example from a project variable): `no_running_assertion`;
- the change drops the assertion (`reduce`), the head no longer runs it (`verify`, `apply-plan`), or it belongs to a table being folded away (`consolidate`): `no_running_assertion` or `assertion_not_in_head`;
- only a declaration states it, or the assertion is weaker than the key (a uniqueness check that lets `NULL` keys repeat): `declaration_only`, `weaker_check`;
- a contract given with `--contracts` records a failed check of it: `failed_observation`. Such a fact is removed from every proof, in every mode.

Because the prover cannot say which fact a proof used, the facts that no enabled assertion states are removed from the proof's schema before the assumption is made, and nothing is assumed at all when no fact qualifies.

| Flag | Effect |
| --- | --- |
| (none) | Assume enabled, retained assertions pass (also `refactor_admission: active_assertions` in `kumosql.yaml`). |
| `--strict-admission`, `--no-assume-assertions` | Assume nothing: only an unconditional proof is accepted (also `refactor_admission: strict`). `--assume-assertions` overrides the config file. |
| `--data refuse` | Assume nothing. |
| `--data authorize`, `--admit data` | Admit every declared fact, assertion-backed or not (`admitted_as: "authorized_declaration"`). `--admit data` with another `--data` rule is refused. |
| `--data require_check_sql` | Assume nothing, and give the read-only check SQL of each declared fact a proof would need (`fact_dependencies[].check_sql`, or `fact_admission.checks`). Run it, then rerun with `--data authorize`. |
| `--admit universal` | Also accept a proof that holds wherever both sides run without a runtime error (`proof_outcome: "scoped"`). |
| `--contracts FILE` | A local contract manifest or saved `facts` report: a fact it records a failed check of is never used. `model-reuse` reads no project, so its enabled assertion contracts are the assertions it assumes; a key given only with `--unique-keys` is a declaration. `prove-models` assumes them beside the assertions of the project, and `--admit data` lets its proof use the other contracts too. |

A `USING` join reads as an `ON` join only when both sides hold one type. `--schema` settles it: equal declared types discharge the premise (through `SELECT *` CTEs too), differing ones are never proved. Where a type is not declared, the premise names the columns and comes with a query over `INFORMATION_SCHEMA.COLUMNS` that returns no rows when they match, and `--admit data` (or `--data authorize`) accepts it. Declared facts, `--facts`, `--contracts` and the default assumption of the project's assertions do not.

`reduce`, `verify`, `apply-plan`, `consolidate` and `prove-models` also take `--admit execution` (see their `--help`): a proof that rests on stable-per-query calls (`CURRENT_DATE()`, `CURRENT_TIMESTAMP()`, `SESSION_USER()`) or on float aggregation order is admitted, and the premise is listed in `assumptions` and as an `authorized_premise` reason of `admission`; `model-reuse` refuses it. `plan-refactor` takes `--data`, `--contracts`, `--now` and `--admit` too, but assumes no assertion unless `--assume-assertions` is given. `--admit user` is refused everywhere, as are `--strict-admission` with `--data authorize` or `--admit data`. Library callers get the same policy from `kumosql_api::RefactorAdmission` (`Default` assumes, `RefactorAdmission::strict()` does not); `kumosql_refactor::project_reduction::ReduceOptions` stays strict unless `assume_assertions` is set.

`rewrite`, `minimize`, `reduce`, `verify`, `apply-plan`, `plan-refactor`, `consolidate` and `prove-models` take `--same-tie-breaking` (also implied by `--admit execution`): rows that tie on an ordering are assumed broken the same way before and after, so a `ROW_NUMBER()` or `LIMIT` with ties that an edit left as it was does not block the proof, and the premise is listed in `assumptions`. A changed window, or a change to the rows it ranks, is not proven by it, nor is a choice with no ordering (`ANY_VALUE`, a `LIMIT` or `ARRAY_AGG` without `ORDER BY`), and `reduce` and `minimize` never copy a tie-dependent table into a second reader. It does not replace `--admit universal` where the proof also needs that. When a proof fails only for want of it, `tie_check_sql` holds one query per tie-dependent window that counts the groups tied on `PARTITION BY` and `ORDER BY` (0 means there is nothing to assume). `rewrite` also takes `--congruence`, as `minimize`, `reduce`, `verify`, `apply-plan` and `plan-refactor` do: when the whole-query proof of a step fails, each changed subtree is proved with the rest identical. `consolidate` does not: a fold changes the `WITH` list, so the two queries never share the identical rest it needs.

`contracts-admit --policy active_assertions` (or `--assume-assertions`) admits enabled assertion contracts as conditional facts (`support: "contract"`, `authorized: false`) where `--policy strict` excludes them as `not_verified`; declarations alone, disabled and failed contracts stay excluded. `--data require_check_sql` adds the check SQL of each such fact. `prove --contracts FILE --assume-assertions` lets a proof rest on the facts of enabled assertion contracts under the rule `data.assume_assertion`: the proof stays `conditional`, a declaration alone is still refused, and `--data require_check_sql` still asks for the check first.

### Reduce: composed proofs and resuming

`reduce` proves a move one model at a time. A model that an edit changed (or the reader after a fold) is proved equal to its previous version with every model it reads left as an opaque table that both sides read by name, and a model whose SQL is as given over equal inputs is equal by congruence. A kept output at the end of a long chain is then proved without expanding the chain into it, so a move deep in a chain is no longer refused with "the SQL grew too large". Composition never applies to a model whose output columns (names or order) changed, to a model with nondeterministic SQL (see [execution admission](#reduce-and-minimize-execution-admission) for `CURRENT_DATE`-style calls), to a reader that was edited without its own local proof (a fold changes what the reader reads, so the reader is proved against itself with the folded body inlined), or to a proof that is not admitted; those are proved by inlining as before, or rejected. Local proofs use the same declared facts and admission policy as any other proof, and their assumptions appear in the output.

Each entry of `checks` (additively in `kumosql/reduce/v1`) of a proved output has `proof`: `direct` (one proof against the original) or `composed`, and for `composed` a `chain` of the local proofs it rests on, upstream first: `{model, link: "local_proof" | "unchanged_query_over_equal_inputs", reason}`. An unchanged output has no `proof`.

`--max-attempts CHECKS` limits the search by the number of prover checks (candidate moves checked), over the whole search including a resumed run, and stops with `stopped: "attempt limit"`; the report has `attempt_budget`. `--resume STATE_FILE` continues the search from `STATE_FILE` when it exists and writes the state the search ends in to it. A run stopped after `n` checks and resumed with `--max-attempts m` gives the same patch and report as one run with `--max-attempts m`; the report adds `resume: {resumed, complete}`. The state file is a local side effect, written only with `--resume`: it holds the SQL the search reached (keep it out of version control), is deterministic (sorted keys, no timestamps or absolute paths) and is refused if it belongs to other tables or options. Whatever it holds, the patch is proved against the project on disk. `--work-budget` and `--max-seconds` apply to each run separately: they do not make a resume exact, `--max-attempts` does. Running independent subgraphs in parallel is not done.

`--exclude-move ID` (repeatable) leaves a move out of the rewrite search and `--pin ACTION` keeps an action as written; the document lists each move with its stable id in `move_details` and the fate of each exclusion in `excluded_moves`, and the patch is re-verified as always. `kumosql verify` re-proves any edited state against its base `kumosql apply-plan` proves a stack of steps against the original, and `kumosql plan-refactor` plans such a stack for you: see [stacking transformations](stacked-transformations.md).
`minimize`, `reduce`, `apply-plan` and `plan-refactor` take `--max-sql-bytes BYTES` (also the `max_sql_bytes` key of `kumosql.yaml`; a flag wins), the most bytes of SQL one table may reach while the search runs. A move that makes any table longer than the cap, or whose proof would need a single query longer than it, is rejected with the reason `sql_too_large`. The default is 200000, the limit before the option existed, so a run without it gives the output it gave before; a value from 1 to 67108864 is accepted and anything else is a `bad_arguments` error. A larger cap lets the search try moves that first grow a query before a later move shrinks it, at the cost of larger prover inputs; a smaller one keeps the proofs small. The report echoes the value in effect as `max_sql_bytes`, and a saved `--resume` state of another cap is refused. `reduce` applies the same cap to the final proof of the patch.

Both reports count every rejected move by reason in `rejections`: `{total, by_reason: [{code, count}]}`, most frequent first and then by code, so equal inputs give an equal histogram. `total` equals `rejected` and the sum of the counts, whereas `rejected_moves` keeps its short list of examples with their text. A code holds no SQL, name or data: `sql_too_large`, `table_missing`, `reads_missing_table`, `ambiguous_names`, `output_columns_changed`, `name_captured`, `could_not_expand`, or `proof_` plus the admission code of a proof that was not found or not admitted (`proof_witness`, `proof_inconclusive`, `proof_timed_out`, `proof_external_premise`, ...). A resumed state saved before reasons were counted adds its earlier rejections as `unclassified`. In Rust the options are `MinimizeOptions::max_sql_bytes` and `ReduceOptions::max_sql_bytes`; in Python `max_sql_bytes=` of `minimize` and `reduce`.

**What `reduce` could not prove.** A move tried from the answer that the prover neither proved nor refuted (`proof_inconclusive`), or proved without admission, is not applied, but is listed under `unproven`: its `moves` text, `unproved` (each output and why), the `files` and `diff` it would add on top of the patch, and `checks`, one query per unproven output whose `violations` is 0 when that output has the same rows before and after. At most five moves are listed, none over 64 KiB. A refuted move, one refused for any other reason, and one tried from tables the search has since changed are not listed. Rewrites left out because the patched project did not re-prove are listed there too.

### Minimize: tables and moves to leave alone

| Flag | Effect |
| --- | --- |
| `--pin TABLE[=col1,col2]` | Keep the table exactly as given. Its SQL is not read, so list its columns if another table selects `*` from it |
| `--keep-column TABLE=col1,col2` | Never prune these columns |
| `--check TABLE` | The table may go, but while it exists it must stay proved equal on the columns it keeps |
| `--exclude-move ID` | Leave this move out. `move_details` lists the `id` of every move taken, and `excluded_moves` says what became of each one you excluded |
| `--max-attempts N` | Stop after this many prover checks (`stopped` is then `attempt limit`) |
| `--resume FILE` | Continue the search from this state file when it exists, and write the state it ends in to it, as `reduce` does. The report adds `resume: {resumed, complete}` |
| `--stats FILE`, `--dry-run-bytes FILE` | Add the estimated bytes read (`scan_bytes`) to the axes of each move, from the same files as [`reduce`](cost-estimates.md) |
| `--score-weight AXIS=N`, `--max-axis-worsening N`, `--allow-worsening` | Weigh the moves as `reduce` does, and add `move_ranking` to the report. The config keys `score_weights` and `max_axis_worsening` do not apply to `minimize` |

### Reduce and minimize: execution admission

Whether a model's SQL is nondeterministic is read from the parsed query, not from its text: a column, alias, string or comment that only spells `rand`, `current_date`, `uuid` or `tablesample` does not pin a table. A model that calls a per-row volatile function (`RAND`, `GENERATE_UUID`, `NEWID`, `UUID`), samples (`TABLESAMPLE`), reads a system variable (`@@...`), aggregates approximately (`APPROX_*`), picks an arbitrary row (`ANY_VALUE`), calls `AI.*`, `KEYS.*` or `AEAD.ENCRYPT`, aggregates in an order nothing decides (`ARRAY_AGG` or `STRING_AGG` without an `ORDER BY` on its argument), or limits rows without a total order is never moved, folded, factored or rewritten. `ARRAY_AGG(x ORDER BY x)` and `STRING_AGG(s, ',' ORDER BY s)` are decided by their ordering, as the prover decides them, and move like any other query.

`CURRENT_DATE`, `CURRENT_DATETIME`, `CURRENT_TIME`, `CURRENT_TIMESTAMP`, `SESSION_USER` and `CURRENT_USER` are stable per query: one value for the whole run. A proof that rests on two runs seeing the same value carries the `execution` assumption `stable_query`. By default it is refused, and the move is rejected with a reason that says `stable_query` requires execution admission. `--admit CATEGORIES` on `minimize`, `reduce`, `verify`, `apply-plan` and `plan-refactor` takes a comma list of `universal` (runtime-error scope), `data` (declared facts) and `execution` (`stable_query`, `same_tie_breaking`, ...); `user` is refused, and the default admits nothing. With `--admit universal,execution`, a model reading `CURRENT_DATE()` can be moved, composed and factored, and every proof, move and final check that rests on it lists the `stable_query` text in its `assumptions` (`apply-plan` labels such an output `proven_with_assumptions`). In Rust the options are `MinimizeOptions::admit_execution`, `ReduceOptions::admit_execution` and `ReduceKeepArgs::admit`; in Python `admit=` of `minimize`, `reduce`, `verify` and `apply_plan`.

### Reduce and minimize: superset merges and near-duplicate factoring

**Subsume.** Besides `merge` (a table whose columns and reads are the same as another's), the search offers `subsume <table> into <superset>`: an unprotected table that another table answers through a proved thin query (a filtered subset, a column subset, computed columns, a lookup, a shared CTE, or an additive `SUM`/`COUNT` rollup of a finer grain) is removed, and each reader reads the superset through that query. The thin query comes from `model-reuse` (`kumosql_analysis::model_reuse::rewrite_over_model`); a reader the superset answers by itself (a rollup of a rollup) reads it directly, and ` (thin)` and ` (unsimplified)` variants keep the thin query as written. Only supersets that share a read with the table are tried, at most four per table, most shared reads first and then by name, so the search stays deterministic. A non-additive rollup (`COUNT(DISTINCT ...)`), a filter the superset does not keep, a column it lacks and nondeterministic SQL never subsume. The move is no exception to the search's rule: the state it gives is kept only when every protected table is proved and admitted under the run's policy, so `--admit`, `--max-sql-bytes` and `--exclude-move` apply as to any move.

**Factor a superset.** With `--factor` (and in `reduce`), WITH tables, derived tables and whole tables that are near duplicates of each other (an extra column, an extra filter, a different constant) are replaced by thin callers over one new shared table, `factor superset <name> out of <readers>`, planned as `shared-models --near-duplicates` plans it. The variant whose superset keeps the disjunction of the constants comes first; ` (disjunction)` and ` (unfiltered)` variants keep the filters another way when the first cannot be proved.

### Reduce, verify and apply-plan: stand-in contracts

`--stand-ins PATH` (repeatable) on `reduce`, `verify`, `apply-plan` and `plan-refactor` names [`kumosql/stand-in/v1`](contracts.md) contract files (JSON or YAML) or folders of them. A header-less equivalence file (`version: 1` and a `contracts` list, see [header-less contract files](contracts.md#header-less-contract-files)) is read too, one contract per entry. A folder is read one level deep; a `.json`, `.yaml` or `.yml` file in it with another `schema` (or none), or a header-less FD spec, is skipped, while a file named directly must be a stand-in contract or an equivalence file. Contract table names resolve through the project's Dataform naming settings (`datasetSuffix`, `namePrefix`): `core.orders` names the `core_dev.orders` a suffix builds; a name in another dataset is not taken. In `kumosql.yaml` the `stand_ins` key lists the same paths, and a stand-in contract among `semantic.contracts` is read too. Two contracts with one `id` must be equal.

A contract says that its `canonical` table returns the rows of its `stand_in` table on its `keys` and `column_map`. That is a data assumption, so it is used only with `--admit data`. With it, every model that reads the stand-in and only reads its `keys` and mapped columns is rewritten to read `canonical` in its place: the table read points at the canonical model (`${ref(...)}`), each mapped column is renamed in `SELECT`, `WHERE`, `JOIN ... ON`, `GROUP BY`, `HAVING`, `QUALIFY`, `ORDER BY` and window specs, qualified or not, and a renamed bare output column keeps its name (`AS ord_id`). A contract that maps a column to an expression, names a key differently on each side (`{stand_in, canonical}`), declares a `canonical_scope`, or aggregates its canonical side (`grouped: true, grouped_side: canonical`) is rewritten another way: the reader reads a derived table over the canonical table, `(SELECT <canonical expression> AS <stand-in column>, ... FROM canonical WHERE <preconditions> AND <canonical_scope> [GROUP BY <keys>]) AS <alias>`, and its own SQL is otherwise unchanged. The reader's `WHERE` must then imply the `preconditions` and the `stand_in_scope`; it may filter on a column that only the scope reads, and that filter is dropped because the derived table applies the scope. A stand-in that nothing kept reads any more is then dropped by the reduction, with whatever only it reads. The rewrite is proved like every other move against the rewritten project, and the contract carries it from the original: each move, proof and output that rests on it lists the assumption text (`stand-in contract ID: ...`), and its outputs are `proven_with_assumptions`.

Only an `equivalent` contract with `key_coverage: exact` and no non-zero tolerance replaces a table exactly. Everything else is refused, and each refusal is listed in `stand_in_checks` with typed `reasons` (`{code, detail}`; the detail names columns but never values), its `status` (`refused`, `unverified` or `not_applicable`), and the `reader` it concerns (a refusal of the whole contract names none):

- `data_not_admitted`: the run lacks `--admit data`;
- `key_coverage_unverified` (`subset` or `superset`), `tolerance`, `consistent_values_unverified` (a `consistent` contract with a reader that reads more than the keys);
- `preconditions_unverified`: the reader's `WHERE` does not imply the contract's `preconditions` (checked by the predicate prover over the keys and identity-mapped columns) or, for a derived-table rewrite, its `stand_in_scope`, or the reader joins the stand-in through an outer join;
- `scope_column_read`: the reader reads a column that only the contract's scopes or preconditions name anywhere except in a filter the scope implies;
- `function_stand_in`, `pivot_not_rewritten`, `grouped_stand_in_finer`: the contract is a `stand_in_function`, a `pivot`, or `grouped` on its stand-in side; it is checked (`sql`) but never rewritten;
- `consumer_not_compliant`: the reader reads `SELECT *` or a column outside the contract (`unmapped_columns`, `uses_select_star`);
- `rewrite_not_supported`, `reader_kept_as_written`, `excluded`, `canonical_not_in_project`, `no_readers`, `unknown_reader`, `stand_in_not_in_project`, `invalid_contract`.

Every entry carries the contract's check query in `sql`: a read-only query that returns no rows when the contract holds. KumoSQL never runs it. `stand_in_rewrites` lists each rewritten reader with its `file`, the renamed `columns`, the move `id` and the `assumption`.

`verify --stand-ins PATH --admit data` proves a head whose readers already read the canonical table: an output that does not hold against the base is proved against the base with its stand-in readers rewritten, and is `proven_with_assumptions`. `apply-plan` takes a `replace_stand_in` step, and its `reduce` steps move readers too; `plan-refactor` plans that step (see [stacking transformations](stacked-transformations.md#replace_stand_in)). Both prove the final state through the contracts they applied. In Rust the options are `ReduceOptions::stand_ins`, `ReduceKeepArgs::stand_ins` (`reduce`) and `StackArgs::stand_ins` (`verify`, `apply-plan`, `plan-refactor`), and `load_stand_in_contracts` reads the files; in Python `stand_ins=` of `reduce`, `verify`, `apply_plan` and `plan_refactor`.

### Reduce and minimize: shared WITH tables and column sources

**Shared WITH tables.** When a fold inlines a table into a reader that reads it more than once, the reader gets one `WITH <name> AS (...)` table that every read uses, in place of a copy of the body at each read. The rule is fixed: a reader that reads the table once keeps the inline derived table, and a reader that reads it twice or more may get the shared table (a reader with `WITH RECURSIVE` keeps copies). The name is the folded table's last name part in lower case, or that with `_2`, `_3`, ... when the name is taken; it is compared case-insensitively against every name the reader and the body mention, so it cannot capture or shadow one. It goes first in an existing `WITH`, so it comes before any table that reads it. The search tries the shared form as a separate move labelled `fold A into B (shared WITH)` (and `fold every unprotected table into its readers (shared WITH)`) next to the inline one, and keeps the cheaper one that is proved: every candidate is proved as before, so no equivalence check is weaker. Excluding `fold A into B` (`--exclude-move`) also excludes its shared form. Because the set of moves changed, the saved `--resume` state digest changed: a state saved by an earlier version is refused as belonging to other tables or options, and the search starts again.

**Column sources.** A table the search reads that has no `--schema` entry can still have a column list. The precedence is: the schema you pass, then the compiled graph, then names the project's own SQL infers (a model's output columns, or the columns a script defines). `reduce` and `minimize` report where each table's list came from as `column_sources: {declared, compiled, inferred, unknown}`, counts of the tables the search read; `unknown` tables have no list and keep the earlier behaviour. Only names move: an inferred or compiled list is never a declared key or NOT NULL column, so no proof rests on a key or non-null fact it did not state, and a declared list still is the only source of those. The proofs assume each such list is complete, and a reduction with compiled or inferred lists says so in `notes`. `minimize --compiled FILE` (`--compiled-graph`; Python `compiled=`) reads the graph the same way as the project commands; a graph that cannot be read is a `bad_input` error. The members are documented in `minimize.schema.json` and `reduce.schema.json`.

### Reduce: axes, ranking and refusal

The rewrite search lowers one number, the structural complexity. Folding an intermediate into its readers lowers it and can still copy the folded query into each reader, which is a new group of duplicate SELECTs. `reduce` therefore measures every move on separate axes and ranks the moves (`move_ranking` in `kumosql/reduce/v1`, additive; the moves and the proofs are the same as without it).

Axes, each as `{before, after, delta}` per move and for the whole search (`totals`): `complexity` (the structural score the search lowers), `duplication` and `depth` (the totals of those two axes of [`untangle`](#untangle-groups-axes-and-noise-control), the same names `score_weights` uses), `duplicate_groups` and `duplicate_sites` (groups of exact or near-duplicate SELECTs and the places they sit in), `max_depth` (the longest chain of actions) and, with `--stats` or `--dry-run-bytes`, `scan_bytes` (estimated bytes read, from `kumosql_analysis::cost`: the axis is absent unless every table the queries read has statistics or a dry-run entry; `--slot-ms-per-gb` and the other rates, and the `cost_rates` config key, apply as for `untangle`). Each move carries typed `flags`: `creates_duplicate_group`, `adds_duplicate_sites`, `deepens_graph`, `increases_scan_cost`.

Moves are listed best first by `score = benefit / (1 + risk)`, ties by move id, so equal inputs rank equally. `benefit` is minus the weighted change of `complexity`, `duplication` and `depth` (`sum(weight * delta)`, a weight not set counts 1). `risk = downstream_readers + usage_appearances + assumption_categories`: actions that read, directly or through other actions, a table the move changes or removes; tables the move touches that a usage export (`--usage`) names; and distinct assumptions the move's proof rested on. Every input is in the move's `score_inputs`. The `moves` list of the report stays in the order the moves were taken; `move_ranking.moves` is the ranked order.

`--score-weight AXIS=N` (repeatable; the `score_weights` config key; only `complexity`, `duplication` and `depth` apply) turns on the weighted objective: the search takes a move only when the weighted change is below 0. `--max-axis-worsening N` (config `max_axis_worsening`) refuses a move that improves one of those axes while worsening another by more than N in weighted units; `--allow-worsening` takes such moves anyway (they stay flagged). Without weights and without a limit nothing is refused. A refused move is left out like an `--exclude-move`: the search goes on from the state before it, the result is proved as always, and `move_ranking.refused` lists the move with its id, reason, axes and flags. Both options change which moves the search takes, so a `--resume` state saved without them is refused.

### Malloy from text or stdin

For `malloy`, `malloy resolve` and `serve`, replace the folder or file with `--text TEXT` or `--stdin` (UTF-8). The main document defaults to `main.malloy`. Set `--name` to match its filename on disk. Repeat `--buffer NAME=TEXT` to supply other documents.

```sh
model="source: orders is bigquery.table('demo.ds.orders')"
kumosql malloy --text "$model"
kumosql malloy resolve --text "$model" orders amount
printf '%s\n' 'import "shared/orders.malloy"' 'run: orders -> { aggregate: n is count() }' |
  kumosql serve --stdin --buffer "shared/orders.malloy=$model" --target order_counts \
    --target-sql 'SELECT COUNT(*) AS n FROM demo.ds.orders' --equivalence
```

Use unique relative `.malloy` names with `/` separators. Imports resolve relative to the importing buffer and never read disk. Model reports include all supplied buffers. Serving follows imports from the main document only. Missing imports appear in `unknown`. Without a schema, a table column can remain `unverified`. Without target SQL, a requested proof can remain `unknown`. The same v1 documents and `--schema FILE` option apply in both modes.

Each buffer and the target SQL may contain up to 1,000,000 UTF-8 bytes. Supply up to 500 documents for models or 200 for serving, including the main one. Command-line arguments can appear in shell history or process listings. Prefer stdin for sensitive Malloy text.

`--target-sql` also works with a run file. Give a logical target name with `--target`. The SQL is analyzed locally. `--project` requires file mode and cannot be combined with `--target-sql`.

### `kumosql malloy <models-dir>`

Reads every `.malloy` file under the folder. Imports are followed only to files inside that folder. Each source lists its table or SQL query, the source it extends, and its dimensions, measures, joins, and filters, including inherited ones (`inherited_from` names the source that defines each one).

```json
{"schema":"kumosql/malloy/v1","kumosql_version":"0.4.4","sources":[{"name":"orders","file":"orders.malloy","table":"proj.raw.orders","sql":false,"extends":null,"primary_key":"id","dimensions":[{"name":"region_name","expression":"regions.name","line":6,"file":"orders.malloy","inherited_from":null}],"measures":[...],"joins":[{"alias":"regions","target":"regions","target_type":"source","target_file":"shared/base.malloy","kind":"one","on_columns":["region_id"],"inherited_from":null}],"filters":[],"views":[],"sql_columns":null,"sql_columns_unknown":null,"unknown":[]}],"files":["dangling.malloy","orders.malloy","shared/base.malloy"],"unknown":[{"file":"dangling.malloy","what":"import \"not_here.malloy\"","reason":"the imported file is not among the files read; sources it defines are unknown"}]}
```

### `kumosql malloy resolve <models-dir> <source> <path>...`

Resolves each path from the source. A path such as `ALIAS.ALIAS2.FIELD` follows joins at any depth. A path such as `RECORD.CHILD` follows the records of the source's table in `--schema`. Each result has a status: `ok`, `unverified` (the reason says why the path cannot be confirmed), or `missing` (the reason says what is missing). A source with `rename:`, `accept:`, `except:` or an `include` block (or one that extends such a source) only confirms its own dimensions, measures and joins; its columns and inherited fields are `unverified` with reason `fields_reshaped`. To read a models folder that is literally named `resolve`, write `./resolve`.

```sh
kumosql malloy resolve models orders regions.region_label customer.zip --schema schema.json
```

```json
{"schema":"kumosql/malloy-resolve/v1","kumosql_version":"0.4.4","source":"orders","results":[{"path":"regions.region_label","status":"ok","reason":null,"detail":null,"resolved_to":{"source":"regions","file":"shared/base.malloy","table":"proj.raw.regions","field":"region_label","kind":"dimension"}},{"path":"customer.zip","status":"missing","reason":"no_such_field","detail":"customer of source orders (table proj.raw.orders) has no field zip","resolved_to":null}],"unknown":[]}
```

### `kumosql lineage --compiled-graph FILE [--jobs PATH]`

`kumosql lineage --project DIR` gives the same report from a project folder, without a compiled graph. SQL built by JavaScript cannot be read that way and shows up in `gaps`; add `--compiled-graph FILE` to read the compiled SQL.

Use `--compiled-graph` without positional SQL. This mode skips stdin and reads a local `dataform compile --json` result with at least one action list (`tables`, `assertions`, `operations` or `declarations`). KumoSQL does not run Dataform or execute the SQL. Supply `--schema` to expand stars over declared sources.

Try the [synthetic fixtures](../crates/kumosql-cli/tests/fixtures/lineage) from the repository root.

```sh
cd crates/kumosql-cli/tests/fixtures/lineage
kumosql lineage --compiled-graph graph.json
kumosql lineage --compiled-graph graph.json --jobs history.json --pretty
kumosql schema lineage
```

In the first report, `proj.core.totals.revenue` depends on `proj.stage.paid.amount`. The second adds the writer of `proj.stage.paid`, so you can follow `amount` back to `proj.raw.orders.amount`. The `node_identities` map names the writer as job `paid_orders`, step 1.

`--jobs` accepts a saved job history (JSON, JSON lines or CSV), a manifest (YAML or JSON), or a folder containing `jobs.yaml`, `jobs.yml` or `jobs.json`. Use trusted manifests. The loader reads each script relative to its manifest. The example folder `jobs/` gives the same lineage as `history.json`. Failed jobs and dry runs are skipped, and `jobs_read` counts what was read and left out. Multiple writers for a declaration leave it unresolved.

A manifest names one SQL script per job:

```yaml
defaults: { project: my-project, dataset: mart }  # what table names without them mean
jobs:
  - job_id: daily_orders
    script: daily_orders.sql
  - job_id: totals
    script: totals.sql
    dataset: finance                    # for this job only
    destination: finance.order_totals   # where a script that ends in a plain SELECT writes
```

Each statement that writes values into a table is a step. To choose them yourself, give a job `steps`, each with its number (`step`), its `destination` and, when two statements write that table, which `statement` of the script it is. An error names the job by its position and the key that is wrong. It does not quote the values of the manifest.

`--procedures PATH` (repeatable, also in `impact` and `warehouse-lineage`) gives the stored procedures that the jobs call and do not define. A `CALL` is then read as [the procedure's body](pipeline-analysis.md#scripts-and-stored-procedures), so the tables it writes are traced. Without it, such a `CALL` is the gap `job_call_not_inlined`. `PATH` is a `.sql` file or folder with `CREATE PROCEDURE` statements, or a saved result (JSON, JSON lines or CSV) of this query:

```sql
SELECT routine_schema, routine_name, ddl
FROM `my-project.region-us.INFORMATION_SCHEMA.ROUTINES`
WHERE routine_type = 'PROCEDURE'
```

```sh
kumosql lineage --project . --jobs jobs.json --procedures routines.json
```

When two paths define the same procedure, the first one is used. A path that defines no SQL procedure is refused. Nothing is run or fetched.

The `kumosql/lineage/v1` document lists `column_lineage` rows in node and column order. Each row gives its direct `sources`, `transform`, `status` (`traced`, `constant` or `unknown`) and whether its entire upstream trace is `complete`. An unknown row can include a `reason`. Expressions, filters and intermediate steps can contain SQL and literal values. Treat the report as sensitive.

`--model MODEL [--column C] [--depth N]`, `--summary` and `--format ndjson` ask narrower questions of the same graph and write far less: see [targeted lineage and column impact](targeted-lineage.md). `kumosql schema lineage` also describes the NDJSON records.

Three options say how the tables themselves are produced. Add `--summary` to leave out the rows.

- `--root TABLE` names a table that lineage is meant to end at, such as `proj.raw.orders` or `'proj.raw.*'` (repeatable). A row is then `complete` only when each trace ends at a root, a declared source or a constant, and `roots_reached` lists the roots. Use it with the rows or with `--table-statuses`.
- `--table-statuses` lists every table the project references with its `status`: `produced` by a model or job, `declared`, `root`, `no_writer_in_window` (read, but nothing loaded writes it), `writers_untraced`, `opaque_view` and others, with its `writers` and `readers`. With `--model` it lists the traced models and the tables that the model and its ancestors read.
- `--writers TABLE` (with `--jobs`) lists every job statement that writes one table, each with its own column lineage, run count and run times, and the writers that could not be traced with the reason.

```sh
kumosql lineage --project . --root 'proj.raw.*'
kumosql lineage --project . --jobs jobs.json --summary --table-statuses --writers mart.orders
```

Check the top-level `complete` flag for compilation errors or gaps that block lineage. It is false when something loaded could not be followed, even when every row is `complete`: an operations file that writes a table (`untraced_operation`), a table function without its definition (`table_function_unread`) or a `CALL` without its procedure (`job_call_not_inlined`) can hide rows. `gaps` counts issues by code, including informational gaps, and `gap_details` names the model, table or file of each one. `coverage` has the same list. Partial results still exit with status 0. An unusable graph or job input returns an error document and status 2.

### `kumosql column-docs <project-dir> [--table NAME] [--docs DIR]... [--column-attributes FILE] [--schema FILE]`

Reports each table's documented columns and the coverage. A description, timezone, unit or scale that is a plain reference to an `includes/` property, such as `columns: { id: docs.order_id }`, is read without running the project. It is not read when the file may bind that name to something else (a `js` block or `.js` file that declares `docs` or takes it as a parameter). Every other value that is not a plain string, including a whole `columns: docs.orders` block, a call, a spread and a string built from parts, is left out and listed under `unread` with code `column_doc_unread` (or `config_unreadable` when the whole config block could not be read). A reference is named there; other expressions are not quoted.

Two options add documentation kept outside the project. `--docs DIR` (repeatable) reads the Markdown pages of a folder: a table with a column named `Column` and one named `Description`, below a heading or in a file that names the project table. A description that the project declares is kept. `docs` in the report counts the pages, the descriptions used and the rows that matched no table. `--column-attributes FILE` reads a JSON or YAML object such as `{"orders.amount": {"description": "Gross", "unit": "EUR"}}`, and its values replace the declared ones. An entry that names no table or column of the project is listed in `unmatched_attributes`.

### `kumosql transforms <project-dir> [--table NAME]`

For each table built by a query, sorts every output column into a transform class: `passthrough`, `rename`, `cast`, `unpivot`, `unnest`, `pivot`, `lookup_label`, `aggregate`, `window`, `derived_expression`, `literal`, or `unknown`. A column of a set operation that is a constant in one branch and an input value in another is a `derived_expression`; it is a `literal` only when every branch is. The report also gives the `reshape_only` verdict, the row filters, and the input tables. `unknown` lists any `--table` names that could not be summarized. `unread` lists project files that could not be read.

```json
{"schema":"kumosql/transforms/v1","kumosql_version":"0.4.4","tables":[{"table":"proj.staging.stg_orders","name":"stg_orders","schema":"staging","file":"definitions/staging/stg_orders.sqlx","columns":[{"column":"order_id","class":"rename","sources":[{"table":"proj.raw.orders","column":"id"}],"expression":"id","reason":null},{"column":"amount","class":"cast","sources":[{"table":"proj.raw.orders","column":"amount"}],"expression":"CAST(amount AS NUMERIC)","reason":null},...],"reshape_only":true,"breaking_columns":[],"row_filters":{"filters_rows":true,"conditions":[{"kind":"where","condition":"status != 'test'","scope":"main","incremental_only":false}],"complete":true},"inputs":{"data_inputs":["proj.raw.orders"],"label_lookups":[]},"unknown":[]}],"unknown":[],"unread":[]}
```

### `kumosql check-malloy <path> [--project <dir>] [--schema <file>] [--models-root <dir>]`

Checks a `.malloy` file or folder offline for structural issues (`join_without_key`, `join_many_with`, `join_cycle`, `duplicate_name` (after `rename:` declarations are applied), `undefined_source`, `undefined_field`) and checks keys, joins, columns, and ratio measures (`primary_key`, `join_fan_out`, `missing_column`, `ratio_measure`) against optional `--project` and `--schema` evidence. Imports are bounded by `--models-root` when provided, else an enclosing `--project`, else the file or folder itself. Synthetic `concat(...)` `primary_key` dimensions are unpacked to their underlying physical columns for multi-column grain and `join_one ... with` checks, top-level `export { ... }` declarations distinguish canonical exported sources from non-exported duplicates across files, and `malloy_ignore` globs in `kumosql.yaml` exclude matching paths from directory discovery.

```sh
kumosql check-malloy models/ --project . --schema schema.json
kumosql check-malloy models/ --project . --assume-grain mart.orders=order_id --profiles profiles/
```

With `--project`, the keys of a model come from its assertions and from its SQL (a `GROUP BY` names the grain). More options say what the project does not:

| Option | What it adds |
| --- | --- |
| `--assume-grain TABLE=COL[,COL]` | Columns that identify a row of a table, on your word |
| `--column-attributes FILE` | Units, scales and time zones of columns, for the ratio measures |
| `--docs DIR` | Markdown docs that describe tables, their keys and columns |
| `--profiles DIR` | Saved data profiles (`data-profile --save`), which show whether a key repeats. Also works without a project |

### `kumosql serve <run-file> [--target <TABLE>] [--target-sql <SQL>] [--target-grain <COLUMNS>] [--project <dir>] [--models-root <dir>] [--equivalence [--timeout-seconds N]] [--synthetic [--seeds N]]`

Compiles the file's `run:` statements (including inline `run: <source> extend { ... } -> { ... }` extensions) to BigQuery SQL, stacks them, and compares the result with the target table. Supported Malloy constructs include `timezone:` directives on sources, inline `extend` blocks, and queries (applying non-UTC timezones to naive `@YYYY-MM-DD HH:MM:SS` literals and typed `::date`/`::timestamp` casts, while refusing casts with unknown operand types), `|` alternations (`IN` / `COALESCE(NOT IN, TRUE)` for `=`/`!=` and `OR` for boolean conditions), `~`/`!~` pattern matches (`LIKE`, `r'...'` via `REGEXP_CONTAINS`, and `|` combinations), and `@YYYY-MM-DD` / `@YYYY-MM-DD HH:MM:SS` literals. See [supported Malloy constructs](#supported-malloy-constructs-in-serve) for `pick`, `?`, `now`, temporal filter literals, timeframes (`x.month`, `month(x)`, `x + 7 days`, `days(a to b)`), and aggregates over `join_many` and `join_cross`. The comparison covers columns, types, grain, additivity, and layout. Imports are resolved relative to the importing file and bounded by `--models-root` when given, else an enclosing `--project` directory, else the run file's own folder (never escaping that boundary). When `--target-sql` is given without `--target`, the target label defaults to `target_sql`. `--project` cannot be combined with `--target-sql` (use `--models-root` to anchor imports with `--target-sql`). With `--project`, the target is a model of that Dataform project, which supplies its SQL, output columns, and grain. With `--schema`, column types come from the schema file. When the target's SQL does not show its grain, `--target-grain region,month` states it (`target_status` is then `declared`); a grain that the SQL shows is used in its place. `--equivalence` attempts a static proof, and `--synthetic` compares results on seeded synthetic data. `--timeout-seconds N` sets the limit of each proof attempt (20 by default) and `--seeds N` the number of synthetic datasets (8 by default, at most 1000). Only the prover can report `proved`. The report includes the compiled SQL so you can check it.

In the `equivalence` part of the report:

- A `refuted` comparison always carries `counterexample`: the rows of a small database on which the two queries differ.
- When the runs and the target have different column lists (say the target adds a load timestamp), only the shared columns are compared, and `columns` lists `shared`, `only_in_runs` and `only_in_target`. Equality is then `proved_on_shared_columns`, never `proved`; `refuted` means the shared columns differ. A column is dropped from a select list only where that cannot change the rows; otherwise the query is wrapped in a subquery. A dimension that only the runs group by still adds rows.
- `check_sql` is BigQuery SQL that compares the same two results as bags, duplicates included; `equivalent` is `TRUE` when they match. With no shared column it counts each side's rows. When the target has no SQL, it reads the target table. KumoSQL does not run it. It is `null` when a run was not compiled or the target's SQL cannot be embedded.

```sh
kumosql serve models/runs.malloy --target proj.core.summary --schema schema.json
```

#### Supported Malloy constructs in `serve`

- **`pick`.** `pick v when c ... else e`, chained. Without `else`, a value that no arm picks is NULL.
- **`?` (apply).** `x ? 'a' | 'b'` compiles to `IN`. Partial comparisons such as `x ? > 5 & < 10` take `&` (and), `|` (or), and brackets. Also supported: `x ? 1 to 10` (`>= 1` and `< 10`), `x ? ~ 'a%'`, `x ? r'...'`, and `x ? null`. The applied pick is `x ? pick 'low' when < 5 pick when 'a' else 'other'`, where `pick when` picks `x` itself. Without `else`, an unmatched `x` stays itself. This form is refused when the type of `x` differs from the type of the picked values.
- **`now`.** Compiles to `CURRENT_TIMESTAMP()`. Casts work too: `now::date` gives `DATE(CURRENT_TIMESTAMP(), tz)` under a non-UTC `timezone:`. The report lists an assumption that results depend on when the query runs.
- **Temporal filter literals.** `x ~ f'...'` and `x !~ f'...'` work on DATE and TIMESTAMP values. Supported forms:
  - Literals: `2024`, `2024-Q2`, `2024-03`, `2024-03-10-WK`, `2024-03-10`, `2024-03-10 09`, `2024-03-10 09:30`, and an exact `2024-03-10 09:30:15`.
  - Relative times: `now`, `today`, `yesterday`, `tomorrow`, `this`/`last`/`next <unit>`, `last`/`next N <units>`, `N <units>`, `N <units> ago`, `N <units> from now`, and weekday names (`monday`, `next friday`).
  - Ranges and comparisons: `X to Y`, `X for N <units>`, `before`, `after`, `starting`, and `through`.
  - Other forms: `null`, `not null`, `none`, and `not`/`and`/`or` with brackets.

  Ranges are half-open. `last 7 days` excludes today, `N <units>` includes the current unit, and weeks start on Sunday. Relative times use BigQuery's clock in the query timezone (UTC when none is set). Bounds are written as `DATETIME` arithmetic and converted with `TIMESTAMP(..., tz)`; DATE values use `DATE` functions. Filter literals on strings or numbers, on values of unknown type (pass `--schema`), and unknown forms are refused. The reason names the construct, never the literal's text.
- **Timeframes.** These work on DATE and TIMESTAMP values. Column types come from `--schema` (or the project's declared sources). A value of unknown type is refused with a reason that asks for a schema.
  - Truncation: `x.year`, `x.quarter`, `x.month`, `x.week`, `x.day`, and on timestamps also `x.hour`, `x.minute` and `x.second`. The result keeps the value's type, and weeks start on Sunday. An unnamed `group_by: x.month` is named `x`, as in Malloy.
  - Extraction: `year(x)`, `quarter(x)`, `month(x)`, `week(x)`, `day(x)`, `day_of_week(x)` (Sunday is 1), `day_of_year(x)`, and on timestamps also `hour(x)`, `minute(x)` and `second(x)`. The result is INT64.
  - Offsets: `x + 7 days` and `x - 1 month`. The count must be a whole number. A DATE moves only by days, weeks, months, quarters or years.
  - Interval measurement: `days(a to b)`, with both values of one type. `seconds` to `days` count elapsed time, rounded down (FLOAT64). `weeks` to `years` count whole calendar periods and work between DATE values only (INT64).
  - Ranges with `?`: `x ? a for 3 days`. `x ? y.month` (a truncated time alone on the right of `?`) means "within that month". `=`, `<` and the other comparisons, explicit `? =`, and `|` alternatives compare with the truncated value itself.

  Truncation, extraction and offsets by days or longer read a TIMESTAMP in the query `timezone:` (UTC when none is set), as Malloy's BigQuery dialect does. For example, `created_at.month` under `timezone: 'America/Chicago'` compiles to `TIMESTAMP(DATETIME_TRUNC(DATETIME(created_at, 'America/Chicago'), MONTH), 'America/Chicago')`. Offsets by hours, minutes or seconds are exact durations. DATETIME values, units a DATE does not have, and granular time literals such as `@2024-03` are refused.
- **`join_many` and `join_cross`.** A cross join without `on` compiles to `LEFT JOIN ... ON TRUE`. Aggregates follow Malloy's locality:
  - `sum(x)`, `avg(x)`, `count()`, and `source.sum(x)` are computed at the grain of the source they are written in.
  - `j.sum(x)` and `j.count()` are computed at join `j`'s grain.
  - `j.f.sum()` is computed at the grain of `f`'s source. A measure of a joined source is computed at that source's grain.

  When the run's joins repeat the rows of that grain, the aggregate uses the keyed (symmetric) form on the grain's `primary_key`. Rows repeat after a `join_many` or `join_cross` anywhere in the run, or after a `join_one` above the grain. The keyed sum is `SUM(DISTINCT hash + value) - SUM(DISTINCT hash)`, where the hash is a 64-bit `FARM_FINGERPRINT` and values are rounded to 9 decimal places. The keyed count is `COUNT(DISTINCT key)`, and the keyed `avg` is their ratio. Otherwise the plain aggregate is used, for example at the leaf of the only `join_many` path.

  These cases are refused with a reason:
  - a grain without a `primary_key`;
  - `sum(j.x)` across a `join_many` (Malloy's error; write `j.x.sum()`);
  - a keyed sum of a BIGNUMERIC value.

  `count(x)`, `min`, and `max` are the same at any grain.

```json
{"schema":"kumosql/serve/v1","kumosql_version":"0.4.4","target":"proj.core.summary","target_model":null,"runs":[{"index":0,"source":"orders","line":3,"status":"compiled","reason":null,"compiled_sql":"SELECT ...","output_columns":[{"name":"region_name","type":"STRING","kind":"dimension","additivity":null},{"name":"revenue","type":"FLOAT64","kind":"measure","additivity":"additive"}],"outputs_complete":true,"group_by":["region_name"]}],"stacked_sql":"(...)","columns":{"target_columns":["region_name","revenue","order_count"],"missing_in_target":[],"missing_in_runs":[],"type_mismatches":[],"per_column":[...]},"grain":{"runs":[{"index":0,"keys":["region_name"]}],"union_keys":["region_name"],"target":null,"target_status":"unknown","target_reason":"no target SQL to read a grain from"},"layout":[],"equivalence":null,"assumptions":["join_one `regions` matches at most one row of proj.raw.regions per row, as Malloy assumes"],"unknown":[],"unread":[]}
```

### Checks on local rows

`data-profile`, `key-check`, `reconcile` and `rules-check` read rows, not only SQL. Each generates one read-only query, the same one the library sends to a warehouse, and runs it on your machine: in memory for data files, or on a DuckDB database.

```sh
kumosql data-profile orders.csv customers.json
kumosql key-check orders.csv --key order_id --join lines.csv
kumosql key-check orders.csv --key order_id --join lines.csv --split left:region
kumosql reconcile --left old.csv --right new.csv --key order_id --ignore loaded_at
kumosql reconcile --table o=orders.csv --left "SELECT id, SUM(qty) AS qty FROM o GROUP BY id" --right totals.csv --key id
kumosql reconcile --duckdb warehouse.duckdb --left main.orders_v1 --right main.orders_v2 --key order_id
```

- **Data files** are `.csv`, `.tsv` and `.txt` (comma separated) with a header line, `.json` (an array of objects) and `.jsonl` or `.ndjson`. Types are inferred from the rows and an empty field is NULL. A file is read whole into memory, up to 256 MB. Its table is named after the file (`orders`); `NAME=FILE` in `data-profile` and `--table NAME=FILE` elsewhere choose the name.
- **A side** of `key-check`, `reconcile` and `rules-check` is a data file, a table, a `.sql` file or a `SELECT` over the tables of `--table`.
- **`--duckdb FILE`** reads tables of a local DuckDB database instead. It runs the `duckdb` program you installed (`--duckdb-cli`, `KUMOSQL_DUCKDB_CLI`, else `duckdb` on `PATH`) with the database opened read-only and external access off.

**Rows a warehouse returned.** `profile-sql`, `key-check-sql` and `reconcile-sql` write queries for you to run. `--results FILE` reads what came back and prints the document of `data-profile`, `key-check`, `reconcile` or `rules-check`, so the later steps (`containment`, `--fail-on`, `kumosql mcp serve --reconcile-results`) work on warehouse tables too. Nothing is run.

```sh
kumosql key-check-sql shop.orders --key order_id --schema columns.csv > check.json
# run its `sql` in the warehouse and save the rows, for example with
#   bq query --use_legacy_sql=false --format=json --max_rows=10000 "$(jq -r .sql check.json)" > rows.json
kumosql key-check shop.orders --key order_id --schema columns.csv --results rows.json

kumosql profile-sql shop.orders --schema columns.csv > queries.json
kumosql data-profile shop.orders --schema columns.csv --results answers/
```

- Give the same `--schema` and the same options as you gave the command that wrote the query: they say what the numbers mean, and a different `--where` or `--key` cannot always be seen in the rows. For `rules-check`, write the query with `reconcile-sql --rules RULES --standalone`. For `profile-sql --approximate`, add `--approximate`.
- `--results` takes one file per query, repeated in any order, or a folder of them. A file is CSV, TSV, JSON (an array, or the answer of BigQuery's API) or JSON lines. Prefer JSON: a CSV cannot tell an empty text from NULL.
- A file that does not have the columns of a query, a file that no query needs, and a list of common values that was cut off are errors. `bq query` prints 100 rows unless `--max_rows` says otherwise.
- `data-profile --results` takes one table at a time.

**What is printed.** A profile holds values of your data. `--no-values` leaves out the minimum and maximum of text columns and the most common values. The other checks print counts and column names; `--include-samples` adds key values, and `key-check --split` lists the values of the column you name. An error message never quotes a value.

**Which rows find no partner.** `key-check --join` counts the rows without a match on each side. `--split left:COLUMN` groups the unmatched rows of the first table by one of its columns, and `right:COLUMN` those of the joined table. `join.split.unmatched` lists the values with the most unmatched rows, `--top` of them (5 by default), each with the number of its rows and how many of those have no match.

**Profiles.** The document can be given to `kumosql containment` as it is: `kumosql data-profile orders.csv customers.csv > profiles.json`, then `kumosql containment profiles.json orders.customer_id customers.id`. `--save` writes each profile as `TABLE.json` in `data-profiles` of the KumoSQL data folder, or in `--profiles DIR`, where [`kumosql mcp serve`](mcp-server.md) finds it.

**Profiles of a warehouse table.** `kumosql profile-sql PROJECT.DATASET.TABLE --schema columns.csv` writes the queries of `data-profile` for you to run. Nothing is run; `data-profile --results` then builds the profile from the rows. The schema file lists the columns, for example an `INFORMATION_SCHEMA.COLUMNS` export. The options that choose columns, rows and values are those of `data-profile`, and `--approximate` counts distinct values with `APPROX_COUNT_DISTINCT`. Write the table name as BigQuery spells it, because its table names are case-sensitive.

- A `statistics` query returns one row: `rows_total` and the figures of each column, such as `c0_n` (values that are not NULL), `c0_d` (distinct values), `c0_min` and `c0_max`. The number is the `index` of the column in `columns`.
- A `common_values` query returns the most common values: `kumo_col` (the `index`), `kumo_v` (the value) and `kumo_n` (its rows).
- A table that requires a partition filter needs `--where`. `--sample-percent` reads fewer bytes. Views cannot be sampled.

**Differences you expect.** `--known-differences` takes the [same file](known-differences.md) as `reconcile-sql`. `--rules` takes named rules, and the first one that holds explains a row:

```yaml
- name: repriced
  predicate: l.region = 'US' AND l.amount IS DISTINCT FROM r.amount
  verified_at: 2026-01-31
  verified_count: 120
```

`rules-check` flags a rule that no longer explains any row, or that explains more than both `--growth-factor` times its `verified_count` and `--min-growth` rows over it. `--map` says which left column is which right column: a crosswalk file, or `saved` for the entries of `kumosql equivalence`.

**Contracts against rows.** `contracts-check` runs the check query of each contract in a manifest (or a saved `facts` or `mine-facts` report) on the rows you give, under the table names of the manifest:

```sh
kumosql mine-facts 'select id from shop.orders group by id having count(*) > 1' > facts.json
kumosql contracts-check --contracts facts.json --table shop.orders=orders.csv --fail-on violated
```

`holds` means that no given row breaks the contract. Other rows still can. `not_checked` has a `reason`: `table_not_given`, `no_check_query` or `query_failed`. The report counts rows and shows none. `mine-facts` reads one check query, which returns the rows that break a rule, and lists the facts it states (`facts`), the parts it cannot use (`declined`) and a contract `manifest`.

**Gates.** `--fail-on` exits with status 3: `unexplained` for `reconcile`, `flagged` for `rules-check`, `problems` for `key-check`, `difference` for `compare-outputs`, and `violated` or `not-checked` for `contracts-check`.

**Tables in a warehouse.** `fingerprint-sql` writes checksum queries that you run yourself. `--where PREDICATE` limits both sides, for example to one partition; with `--project`, `--model-where MODEL=PREDICATE` sets another predicate for one model. `--key COLUMN` adds `diff_sql`, the query that lists the rows that differ; a model without the key column gets the diagnostic `key_not_in_columns`. Save the rows as CSV or JSON and `compare-outputs` reads them: those of `compare_sql`, or those of `before_sql` and `after_sql` as `--before` and `--after`. A column that looks like a load time is listed in `audit_columns` with the flag that leaves it out (`fingerprint-sql --ignore-column loaded_at`). It is never left out for you. `--previous` gives an earlier run, which raises the confidence when both propose the column. `audit-columns` finds such columns from two or more exports of one table.

With `--project`, say where the tables of each side are: `--after-dataset NAME` when one dataset holds them all, or `--after-dataset-suffix`, `--after-table-prefix`, `--after-table-suffix` and `--after-gcp-project` for a Dataform development run. Each has a `--before-` form. `--after-project FOLDER_OR_REV` gives the edited project when the change adds, removes or moves models or columns: `only_before` and `only_after` list the columns that one state lacks. Such a column counts as a difference in `compare-outputs`, and `--ignore-column` leaves it out. `--one-query` adds `one_query`, a single query for all tables, whose rows `compare-outputs` reads like the others:

```sh
kumosql fingerprint-sql --project main --after-project . --after-dataset-suffix _dev --one-query
```

### `kumosql containment <profiles> <TABLE.COLUMN_A> <TABLE.COLUMN_B>`

Answers from saved data profiles, which `kumosql data-profile` makes from local files: either one JSON file (a single profile, a list, or `{"profiles": [...]}`) or a folder of them. The result is `contained`, `not_contained`, or `unknown`, with a reason. Only a complete value set can prove containment, and only a complete value set for B can disprove it.

```json
{"schema":"kumosql/containment/v1","kumosql_version":"0.4.4","a":"sales.country","b":"regions.code","status":"not_contained","reason":"2 value(s) known to occur in A are not in B's complete value set","missing_examples":["DE","FR"],"nulls_in_a":0,"comparison":"text","a_values":2,"b_values":3}
```

### `kumosql to-sqlx [<sql-file>] [--project DIR] [--conventions FILE] [--documented-keys PATH]...`

Converts SQL, such as a workbook, a scheduled job's script, or a mix of `CREATE TABLE ... AS SELECT`, views, `INSERT`, `UPDATE`, `MERGE` and `CALL` statements, into Dataform SQLX files. The SQL is read from the file, or from standard input when the file is `-` or left out. The conversion is done by `kumosql_pipeline::to_sqlx::convert`.

kumosql writes nothing to disk. Each file comes back in `files` with its project-relative `path` (under `definitions/`, ending in `.sqlx`) and its `contents`; write them yourself where you want them. `warnings` lists what the conversion could not carry over exactly. It takes `--pretty` and `--offline` but not `--schema`.

```sh
kumosql to-sqlx workbook.sql
cat job.sql | kumosql to-sqlx -
```

Input can also be JSON or newline-delimited JSON: ordered `cells`, `queries` or `statements`, SQL notebooks, BigQuery REST query jobs, or `INFORMATION_SCHEMA.JOBS` rows. Supply records in execution order. Filter failed runs, dry runs and repeated exports first. Conversion does not execute SQL, validate warehouse objects or reproduce scheduling. The result contains source SQL; treat it as sensitive.

```sh
echo '{"cells":["CREATE TABLE ds.t AS SELECT 1 AS id", "INSERT INTO ds.t VALUES (2)"]}' | kumosql to-sqlx --pretty
```

- Supported `CREATE TABLE ... AS` and `CREATE VIEW ... AS` become models with explicit target config. Plain `CREATE` now allows rebuilds: review warnings before deployment. Qualify targets or set matching Dataform defaults.
- Actions depend on the preceding action. Direct qualified `FROM` and `JOIN` references to earlier models can become `ref` calls. Other names, including DML targets, remain literal: review project overrides, prefixes and suffixes before running.
- Standalone queries without a destination, DML and calls use `operations`. Script state, unsupported DDL and self-reads can require preserving the original SQL as operations. No incremental strategy is inferred.
- A named query destination requires an explicit supported `WRITE_TRUNCATE` job. Ambiguous writes, conflicting models and reserved SQLX input syntax fail the conversion rather than returning a partial project. The error says which of these it was, without quoting the SQL. A `${` inside a SQL comment (`--`, `#` or `/* */`) is not refused: it is written `$ {` in the output, with a warning, so Dataform cannot read it as an interpolation.
- Comments before a statement stay with it. For a `CREATE ... AS` model they are written right after the `config` block, above the query, so every file still opens with `config {`. Dash banners (`-- -----`, `--------`) are ordinary comments. Only a line holding just `---` is rejected as an SQLX separator, and `---` inside a string literal or a block comment is plain text.

In Rust, `kumosql::pipeline::to_sqlx::convert(input)` returns the files and warnings without the CLI envelope.

#### Following a project (`--project`)

`--project DIR` names a Dataform project the generated models should join. Without it nothing below happens and the output is what it always was. `--conventions FILE` (or `conventions` in `kumosql.yaml`) and `--documented-keys PATH` (or `documented_keys`; repeatable, files or folders) name the convention file and the documentation pages; both need `--project`. The project folder, the convention file and the pages are read locally and nothing is written. The SQLX files carry the changes; the new `project_changes` object of the document explains them.

- **References.** A table the project declares (a declaration, or a model that builds a table) and the SQL reads by name becomes `${ref(...)}`, including the tables of a comma join and of subqueries. The style is the project's own: `ref("name")` or `ref("schema", "name")`, whichever its models mostly write (`project_changes.reference_style`, with the evidence; with no `ref()` at all the two-part form is used because it is never ambiguous). A one-part `ref` is used only when the name is unique among the declared tables, and a table of another project gets `ref("project", "schema", "name")`. A table the project does not declare, or that several models match, stays raw and is listed in `undeclared_tables` (per model and for the whole conversion). A model never refers to itself, and a read of an earlier generated model keeps its two-part `ref`.
- **Config.** `config` of each model lists every field the project filled in, with `sources` saying where each value came from: `docs_page` (a documented key or description), `proved_fact` (the grain KumoSQL derives from the query, or a column the `WHERE` clause rejects `NULL` for), `convention` (the required tags and, when a description is required, one listing what the query reads) or `input_sql` (a description already in the `OPTIONS`). `uniqueKey` and `nonNull` come only from a documented key or a proved fact, never from a guess. A documented key of the table the query reads is carried to the model only when the query just selects its columns (renamed or not) and filters its rows: a join, grouping or set operation drops it. Convention rules the new model breaks (naming pattern, schema for its prefix, missing tag or description) are reported in `convention_violations` and as warnings; the target is never renamed, because later statements may read it. Documentation pages may carry a `descriptions` mapping beside `keys` (see [assertion audit](assertion-audit.md)).
- **Reuse.** `reuse` lists existing models of the project that already hold the query, each with the prover's verdict. `equivalent` means the query equals a projection of the model. `containing` means the query equals itself with a table it reads replaced by the model: the model holds every row the query needs, and `proposed_query` is the query reading it. Only a proof the default admission policy accepts (no authorised facts, no error-scope relaxation) is reported. A model that differs by one predicate, lacks a column the query needs, or whose containment the prover does not show is not reported. The generated file itself is not rewritten: the choice is yours.

In Rust, `kumosql::refactor::sqlx_project::convert_for_project` does the same given a loaded project, and `kumosql_api::to_sqlx_in` reads the files. In Python, `kumosql.to_sqlx(path, project=..., conventions=..., documented_keys=[...])`.

```json
{"schema":"kumosql/to-sqlx/v1","kumosql_version":"0.2.1","files":[{"path":"definitions/001_orders_clean.sqlx","contents":"config {\n  type: \"table\",\n  name: \"orders_clean\",\n  schema: \"analytics\"\n}\n\nSELECT id AS order_id, ..."},{"path":"definitions/002_order_totals.sqlx","contents":"config {\n  type: \"view\",\n  ...}\n\nSELECT order_id, SUM(amount) AS total\nFROM ${ref(\"analytics\", \"orders_clean\")}\n..."}],"warnings":[]}
```

A missing file is `not_found`, a folder is `not_readable`, and input that is not UTF-8 or that cannot be converted is `bad_input`. The error message names the file only and never quotes the SQL.


### Scan local assets

```sh
kumosql assets tableau sales.twb
kumosql assets notebook sales.ipynb
```

Pass one file or a folder to scan recursively for `.twb` and `.twbx` workbooks or `.ipynb` notebooks. Both commands return `kumosql/assets/v1`. Check `files` for the number of matching files and `unknown` for files, sources or cells the scanner could not read. Each entry in `references` gives the table, relation (`reads` or `writes`), relative file, actor (data source or one-based cell), origin and confidence.

Notebook SQL can leave out the project or dataset of a table. `--project` and `--dataset` complete such names. A workbook names both, so `assets tableau` refuses the options.

Folder scans skip symbolic links. You can pass a linked file explicitly. Tableau scans cover declared relations and custom SQL. Notebook scans inspect code cells beginning with `%%bigquery` or `%%sql`. Other code, markdown and outputs do not count as SQL references. The scanner builds a temporary index in memory. It never executes cells or SQL, opens a data connection, edits a workbook or saves an index.

### Compare two Dataform snapshots

```sh
kumosql change-report base head --pretty
```

Supply two Dataform project states, each a local folder or a [git revision](#comparing-git-revisions). An optional `--schema` applies to both. The `changes` array lists added, removed and modified models by key. A rename appears as a removal and an addition. Each change includes a verification label and check outcomes, downstream consumers and whether the reader list is complete. `consumers` lists the `models` and the `assertions` that read the changed model apart; when `complete` is `false`, `incomplete_reasons` says why, as sorted `{code, affected}` entries (a diagnostic code such as `parse_error` or `unknown_reads`, or `low_confidence_edge`, with the actions it concerns by name, never SQL). With a compiled graph a model is verified on the graph's SQL, not on its `.sqlx` text, and an action the graph lists with its dependencies does not make the list incomplete when only its SQL could not be parsed. A changed output contract can also list added, removed or reordered columns, changed lineage and changes in table reads. `definition_changed` names execution settings that changed besides the full-refresh query, such as `disabled` or an incremental table's `incremental_query` and `merge_key`, without their SQL; such a change is never labelled proven. Each modified model also has a `class` (`config_only`, `refactor`, `behavior_change` or `unclassified`) with its `class_evidence`; see [change classes](cost-and-change-reports.md#change-classes). Without cost input each `cost` is unavailable and says so in `missing_input`; `--costs FILE` supplies the figures you have (see [cost figures](cost-and-change-reports.md#cost-figures)). With `--stats FILE` (repeatable), `--dry-run-bytes FILE` or the rate flags `--slot-ms-per-gb`, `--usd-per-tb` and `--usd-per-slot-hour` (defaults from `cost_rates` of `kumosql.yaml`), each change also has a `cost_estimate` with the bytes, slot time and money of the model `before` and `after`, each with its source or the input that is missing; see [cost estimates](cost-estimates.md). A verification labelled `unproven` carries an `unknown_reason` (a typed code, where, and what would settle it; fragments never include literals). Check `diagnostics` for the snapshot, asset and diagnostic code before relying on an empty change list. `--usage FILE` (repeatable, or the `usage` key of `kumosql.yaml`) adds [readers outside the project](external-consumers.md): each change lists the BI workbooks, scheduled jobs and warehouse readers it reaches as `external_consumers`, with the columns they read, and `unmatched_external_consumers` lists readers of tables neither snapshot has. Each change also has the project-relative `file` of the model and, when both files could be read, the `line` of the first difference in it. `--overlaps` also compares each added or modified model (at most 25) with the other tables of the head and lists the ones that already compute the same thing, as `overlap` does for one query. Tables that the head removes are compared too and marked `retiring`, so a rename shows which table the new one replaces. The command excludes raw diagnostic text, proof details and timestamps. It applies no edits. `--format markdown` prints a pull request comment (a table of changed models with class, verification, consumers including external ones and changed lineage columns, then details) and `--format sarif` code scanning annotations; see [Markdown and SARIF output](#markdown-and-sarif-output). A git revision is read read-only from the object store; see [Comparing git revisions](#comparing-git-revisions).

A file under `definitions/` can have an include or a package define actions, which are not read without running it. When the JavaScript or settings of the two states differ (or a file requires a package), `diagnostics` names each such file with the code `unread_definitions`, and `ci-check` does not pass. Compiled graphs of both states settle it.

The metric comparison in each change (`metric_consistency`) follows the `metrics` section of `kumosql.yaml`: `abbreviations`, `candidate_threshold` and `split_threshold`.

`ci-check` makes the same comparison and prints a comment without SQL. It takes the same cost input (`--costs`, `--stats`, `--dry-run-bytes` and the rate flags) for the comment's Cost column, `--usage FILE` (or the `usage` key of `kumosql.yaml`) for the readers outside the project in the Consumers column and in `external_consumers`, and `--overlaps` for a list of tables that already do what a changed model does.

```sh
kumosql ci-check origin/main HEAD --stats table_storage.csv --usd-per-tb 6.25 --overlaps
```

### Serve MCP to an agent

```sh
kumosql mcp serve dataform --schema schema.sql
```

Runs the [MCP server](mcp-server.md) over stdin and stdout until stdin closes. It loads the project once, reloads it after an edit, and answers one question per call. `PROJECT` is a Dataform folder, a folder of `.sql` files or the JSON of `dataform compile --json`; without one (and without `project_dir` in `kumosql.yaml`) the server answers questions about inline SQL and serves the saved data profiles. A server that cannot start prints one line on stderr and exits with status 2, and stdout stays empty. See [inputs, files it touches and client setup](mcp-server.md#start-the-server).

### Discover and call local MCP tools

```sh
kumosql mcp tools
kumosql mcp call dataform list_tables
kumosql mcp call dataform describe_table --arguments describe.json
```

For the last example, `describe.json` contains `{"table":"summary","max_bytes":1000}`. The file must contain a JSON object (a leading UTF-8 BOM is stripped). Omitting it supplies `{}`. Each entry in `tools` includes an `inputSchema` with accepted arguments. The available offline tools are `describe_table`, `trace_column`, `impact`, `find_existing`, `find_tables`, `compare_queries`, `check_query`, `profile_table` (inline `data` only), `list_tables`, `clean_query`, `rewrite_query`, `fix_query`, `format_query`, `convert_to_sqlx`, `project_checks`, `join_profile` (inline `left_rows` and `right_rows` only), `rows_filtered`, `deployed_status`, `writers`, `readers`, `freshness`, `owner`, `where_defined`, `check_malloy` (inline `text` only), `metric_consistency`, `reconcile_summary` (inline `result` only), `rules_list`, `references`, `crosswalk_lookup`, `check_fd_contracts`, `check_stand_ins`, `semantic_coverage` and `cube_plan`. The asset tools (`writers` to `where_defined`) answer from the project's own code. Without `--asset-index` they have no job history, and say so. `shared-core`, `suggest-tests` and `report-map` are commands of their own. The semantic tools read the `semantic:` paths of `kumosql.yaml` when a call names no input, and their path arguments may name files inside the project folder or the configured paths (see [semantic tools](mcp-server.md#semantic-tools-and-kumosqlyaml)). Unsupported tools, invalid arguments and unresolved requests return an input error with a structural reason and without echoing private SQL, identifiers or file contents.

The `result` object contains the tool's answer, with tool-specific fields, counts and next steps. The tool bounds the compact answer to about 2 KB by default. Use `max_bytes` (1,000–20,000; the answer never exceeds it) to change the size bound. A cut answer has `truncated: true` and a `cursor`; pass it back in `--arguments` as `cursor` (not with `offset`) for the next page. Answers cite project-relative files and action keys under `references`. Successful answers may contain expressions from the project. Treat them as project data. Suggestions in an answer can mention other server tools. Only the tools listed by `mcp tools` are callable here.

`mcp call` takes the [input flags of `mcp serve`](mcp-server.md#start-the-server), with the same meaning: `--compiled`, `--schema-snapshot`, `--assume-grain`, `--column-attributes`, `--docs`, `--malloy`, `--boundary`, `--job-sql`, `--asset-index`, `--principals`, `--rules`, `--reconcile-results`, `--data-dir`, `--profiles`, `--contracts` and `--contracts-policy`. `references` needs `--asset-index`, and its answer names the folders of the index by their absolute paths. `crosswalk_lookup` needs `--data-dir`.

```sh
kumosql mcp call dataform readers --arguments table.json --job-sql old-jobs
kumosql mcp call dataform rules_list --rules known-differences/
```

Each call uses the given Dataform project in memory. It starts no server or external program and writes no cache or logs. It reads saved profiles, the crosswalk and the saved catalog only with `--data-dir` or `--profiles`. Warehouse calls, DuckDB execution and tool-specified file access are unavailable. `mcp serve` reads files and DuckDB databases inside the project folder.

### Facts, proofs and checks

The [offline walkthrough](prove-and-checks.md) shows how to extract assertions, prove a grouping rewrite under a functional dependency, and generate SQL and Dataform checks. Both `prove --contracts` and `checks` accept a contract manifest or a saved `facts` report. `checks --identity orders=order_id` returns each bad row with those columns in place of a count, and `--table orders=project.shop.orders` makes the violation query read that path. Read the proof status and assumptions even when the exit code is zero.

### Proof records and replay

Every `prove` report carries a `record`: the version and commit, the rules that fired, the facts used with their source, the assumptions and the fingerprints of the two normalized queries. `prove --record FILE` also writes it, with both queries and the declarations, to a file that `kumosql replay FILE` re-checks offline. A record file contains SQL, so it is written only when asked. See [proof records](proof-records.md).

### `kumosql business-checks [REQUEST]`

Reads one `kumosql/business-checks-request/v1` JSON file (or `-`, the default, for stdin; up to 1 MiB) and returns one zero-row BigQuery query per check: join match counts, disjoint keys, effective period overlaps, invoice reconciliation and calendar checks of period columns, each also as Dataform assertion text. Nothing is run, and the document says so (`"executed": false`). See [business checks](business-checks.md#one-request-from-the-cli-python-or-a-rust-host) for the request format, a complete example and the strictness rules. Errors name the check by position and the field by its schema name, never the request's values.

### `kumosql cube-plan [REQUEST] [--outputs SPEC --model DIR] [--project DIR [--from-models] --existing-schema GLOB ...]`

Reads one `kumosql/cube-plan-request/v1` JSON file (or `-` for stdin; up to 1 MiB) listing output cubes (fact table, joined dimensions, group-by columns, filters and measures), optional pinned and existing cubes, table statistics and cost overrides. Returns the shared intermediates worth materializing, the source and a SQL sketch for every output, the planned cost against computing every output from its base tables, and the reasons roll-ups were refused. Nothing is run (`"executed": false`). See [cube planning](cube-plan.md) for the request format, the roll-up rules and the cost model. `--stats`, `--dry-run-bytes` and the rate flags add `stats_applied` (row and distinct counts that came from statistics) and a `cost_estimate` of bytes, slot time and money for the plan against the naive plan; see [cost estimates](cost-estimates.md). Errors name the field by position, never the request's values.

`--project DIR` with `--existing-schema GLOB`, `--existing-name GLOB` and `--existing-tag TAG` (each repeatable; a model matching any is a cube) reads the selected aggregate models of a Dataform project as existing cubes (grain, filters, joins and measures parsed from their queries) and plans against them. The plan gains a `delta` that separates `reuse` (outputs an existing cube answers, each with a roll-up proof), `extend` (existing cubes that should gain a measure or grain column, with the impact on their current readers) and `new` (outputs that need new cubes, with the reason each existing cube was not used); models that could not be read as cubes are listed in `delta.unread` with a code. `existing_cubes` of `kumosql.yaml` supplies the selection (and `project_dir` the folder). The project is read from local files; nothing is written. See [existing cubes](cube-plan.md#existing-cubes-as-the-baseline).

`--project DIR --from-models` needs no request: every aggregate model that the project builds a table from is an output, apart from the existing cubes. `derived` holds the request it made and, in `not_outputs`, the models that are no output with the reason. See [plan a project's own models](cube-plan.md#plan-a-projects-own-models).

`--emit-sqlx` (needs `--project DIR`; the existing-cube flags are then optional) writes the plan as SQLX: a `sqlx` section with a patch (`files`, each with its full `contents`, and a unified `diff` that `git apply` accepts, relative to the project folder), the generated cubes, one verdict per output that names a model of the project, the late joins, and the `build_order`. A model is moved onto a cube only when the rewrite is proved; every other model is left as it is and listed with a typed reason. `--conventions FILE` (default: `conventions` of `kumosql.yaml`) gives names, tags, schemas and the `partition_by` and `cluster_by` columns, `--schema FILE` (default: `schema`) the column types that pick partition columns, `--documented-keys PATH` the documented keys, and `--schedule TAG=WHEN` (default: `schedules`) when tags run. The files of the project are read; nothing is written and no SQL runs. See [writing the plan as SQLX](cube-plan.md#writing-the-plan-as-sqlx).

`--outputs SPEC --model DIR` plans the outputs of a `kumosql/output-spec/v1` YAML or JSON file over the Malloy sources in `DIR`, instead of (or, with a request file, together with) a hand-written request. The plan gains a `semantic` section: the share of the spec's measures that were planned, a typed reason for each one that was not, the checked join plan of every nested path, and how families merge; a flat spec adds its products (`semantic.products`), and `--emit-sqlx` writes each as a model. See [semantic inputs](cube-plan.md#semantic-inputs-malloy-models-and-output-specs) and [flat output specs](cube-plan.md#flat-output-specs). `--outputs` is repeatable and takes folders too (a folder's files that declare `spec: kumosql/output-spec/v1`, or `version: 1` with `measures`); the specs are planned together, and with several the `semantic` section sums their measures. `--outputs` and `--model` default to `semantic.output_specs` and `semantic.models` of `kumosql.yaml`; the request file is then optional. `--schema FILE` works on its own: it tells nested `STRUCT.field` paths from join aliases in the specs and gives `--emit-sqlx` its column types.

Which input is read: `--outputs` (or, with no `REQUEST`, configured output specs) plans output specs; otherwise `REQUEST` is read (`-` for stdin). With no `REQUEST`, no output spec and standard input a terminal, or with `--project`, `--existing-*` or `--emit-sqlx` given on the command line, the command stops at once with a usage error instead of waiting for input. Standard input that is not a terminal (a pipe) is still read when nothing else is given.

### `kumosql cache clear [--cache-dir DIR]`

Empties the [analysis cache](analysis-cache.md) folder (`--cache-dir`, else the per-user default) and prints one `kumosql/cache-clear/v1` document (`existed`, `entries_removed`, `bytes_removed`). It removes only what the cache wrote and refuses a non-empty folder that is not a cache. It is the one command that deletes files.

### `kumosql catalog import <path>...`

Reads OpenMetadata entity documents (`.json`, `.yaml`, `.yml` files; folders are read recursively in sorted order) and prints one `kumosql/catalog-import/v1` document whose `catalog` member is a `kumosql/catalog/v1` catalog. Nothing is fetched over the network and nothing is written; save the catalog with, for example, `kumosql catalog import om/ | jq .catalog > catalog.json`. See [importing OpenMetadata](semantic-catalog.md#importing-openmetadata) for what is mapped.

### `kumosql catalog check <path>...` and `kumosql catalog export <path>...`

Both read [`kumosql/catalog/v1`](semantic-catalog.md) files (`.yaml`, `.yml`, `.json`) and folders of them, and merge all of them into one catalog first, so a table in one file may name a domain in another. `check` prints the `findings` (names used twice, references to entries that are not there) and how many entries of each kind there are; `--fail-on findings` exits with status 3. With `--malloy DIR` (repeatable), a `source_ref` that is not a measure of the `.malloy` files is a finding (`missing_source_ref`). With `--project DIR`, a table that the Dataform project neither builds nor declares is one (`missing_table`), and a `source_ref` may also be a column of a project table. `sources` says what was compared and which files could not be read. `export` prints the catalog as OpenMetadata entities and refuses an invalid one. Nothing is sent to a server.

### Script lineage

```sh
kumosql script-lineage load.sql --schema schema.json
kumosql script-lineage nightly/ --schema schema.json --definitions routines/ --definitions views.json --project shop
kumosql script-lineage --jobs jobs.json --job-id script_job_123 --table mart.orders --column total
```

`script-lineage` interprets every statement of a script: `DECLARE`, `IF`, loops, exception handlers, `MERGE`, temporary tables, `CALL` and `EXECUTE IMMEDIATE`. For each column of each table the scripts write it lists:

- `sources`: the columns, constants and functions the values are computed from, with the branches they come through.
- `conditions`: what decides which values or rows it holds, such as filters, join keys and branch conditions.
- `hops`: each write the values flow through.

Several scripts run one after another, each in its own session. A folder runs its `.sql` files in path order. `--job-id` without a script reads the script from the job history.

**The lineage is whole or absent.** When a record is missing, `complete` is false, `tables` is empty and `problem` names the record and the option that supplies it. `--fail-on incomplete` then exits with status 3.

| Option | Supplies |
| --- | --- |
| `--schema FILE` | The columns of tables that exist before the scripts run, for `SELECT *`, for `INSERT` without a column list and for telling which table a column belongs to. A `DEFAULT` that the file states (in DDL, `defaultValueExpression` in JSON, `column_default` in an `INFORMATION_SCHEMA.COLUMNS` export) is the source of a column that an `INSERT` leaves out; a column without one gets `NULL` |
| `--definitions PATH` | Views and routines that exist before the scripts run: `.sql` files or folders with their `CREATE` statements, or an `INFORMATION_SCHEMA.VIEWS` or `ROUTINES` export (JSON, JSON lines or CSV). Repeatable |
| `--jobs FILE`, `--job-id ID` | What `EXECUTE IMMEDIATE` ran when its text depends on table data, from the child jobs of that job (`parent_job_id` and `query`). A script with several such statements also needs the line each child job ran at (`script_statistics` in `INFORMATION_SCHEMA.JOBS`, `statistics.scriptStatistics` in the API). Failed jobs and dry runs are not used. `--jobs` repeats, and a job that two files hold counts once |
| `--file-columns FILE` | The columns of files that `LOAD DATA` reads without a schema: `{"gs://bucket/x*.csv": ["a", {"name": "b", "type": "INT64"}]}` |
| `--project NAME`, `--dataset NAME` | The project and dataset of names written without them |

A table that no record describes is read as a table with its own columns. That includes a view that is not in `--definitions`: its lineage stops at the view. The report can include constants written in the SQL.

### Unused columns

```sh
kumosql unused-columns .
kumosql unused-columns . --jobs jobs.json --table mart.orders
```

`unused-columns` lists the columns of each table that no model of the project reads. Columns that the table's own config names (assertions, partitioning, clustering, keys) count as read. With `--jobs` (repeatable), the queries of a job history are readers too. A table that no model reads is then checked when the history has queries of it. `--procedures` gives [the procedures that jobs call](#kumosql-lineage---compiled-graph-file---jobs-path).

A column is listed only when every known reader of its table could be read. The other tables are in `not_checked`:

| `reason` | Meaning |
| --- | --- |
| `no_reader` | Nothing known reads the table |
| `unread_reader` | A model or query that reads the table, or may, could not be read |
| `unknown_columns` | The table's own columns are not all known; give `--schema` or `--compiled` |
| `unread_config` | The table's config names columns in a way that could not be read |

`history` counts the distinct queries that were read and not read. `complete` is true when every table with a known reader was checked and nothing went unread. A reader outside the project and the history is not known, so check dashboards and exports before you drop a column.

### Schema changes

```sh
kumosql schema-change . --before before.json --after after.json --rename raw.orders.note=remark
```

`schema-change` compares two schema snapshots and lists the models that each change breaks or affects.

- `effects` has one entry per changed column: dropped, added, retyped or renamed. A snapshot cannot show that a column was renamed, so without `--rename TABLE.OLD=NEW` (repeatable) it is a dropped and an added column.
- `tables` has the tables that only one snapshot lists. A removed table comes with its `readers`.
- `nested_fields` has the changed fields inside `STRUCT` and `ARRAY` columns, by path. The entry of the whole column in `effects` lists its readers.

### Functions defined outside the project

Lineage follows a call of a scalar SQL function [through its body](scalar-udfs.md). `--functions PATH` (repeatable) gives the functions that the project calls and does not define: `.sql` files or folders with `CREATE FUNCTION` and `CREATE TABLE FUNCTION` statements, or an `INFORMATION_SCHEMA.ROUTINES` export with its `ddl` column. Without it, the value of a scalar function is traced to every argument of the call, and a [table function](scalar-udfs.md#table-functions) is a gap.

`lineage`, `impact`, `unused-columns`, `schema-change`, `warehouse-lineage`, `job-lineage-compare`, `change-report`, `ci-check`, `metric-definition`, `metric-diff`, `metric-candidates`, `metrics consistency`, `mcp serve` and `mcp call` take the option. The `functions` key of [`kumosql.yaml`](config.md) reaches every command that loads a project. Only lineage reads the bodies, so a command that proves or plans changes gives the same answer with and without it. The functions are read, never run.

### Views defined outside the project

A trace stops at a view that the project reads and does not define, and a view that reads the project's tables is a reader the project does not show. `--views PATH` (repeatable) gives their definitions: `.sql` files or folders with `CREATE VIEW` statements, or an `INFORMATION_SCHEMA.VIEWS` export (JSON, JSON lines or CSV; a `TABLES` export with its `ddl` column works too).

```sh
bq query --format=json --max_rows=100000 'SELECT * FROM `region-us`.INFORMATION_SCHEMA.VIEWS' > views.json
kumosql impact . --target shop.orders.amount --views views.json
```

A view is used when it reads a table that the project (or a job of `--jobs`) builds or reads, or when the project reads the view. Either can be through other views. The rest of the file is left out, so an export of the whole warehouse is fine. A model of the project wins over a view with the same name. A name without a project means the project's default. A view in legacy SQL is not read, and a trace that reaches it stops as `opaque_view`.

These views appear in the answer like models. `lineage` and `impact` give their edges the source `views`, and `impact` marks them `owned: false`. `change-report` and `ci-check` list them as consumers, never as changes, and `unused-columns` counts them as readers and does not check their own columns.

The commands of the last section take the option, except `job-lineage-compare`, which compares the project's own reads. `prove-models` and `metric-proof` take it too: a model that reads the view is compared with the query of the view in its place. The `views` key of [`kumosql.yaml`](config.md) reaches the same commands. Commands that plan changes, such as `reduce`, do not use it.

### Lineage you state

A Spark or Python job or an outside tool can build a table between two models. No SQL says where its columns come from, so `impact` misses every model behind it. `--known-lineage FILE` (repeatable) states it:

```yaml
tables:
  acme.ml.scores:
    columns:
      user_id: [acme.shop.orders.user_id]
      score: [acme.shop.orders.amount, acme.shop.orders.day]
      model_version: []              # reads no column
    all_columns: true                # optional
    filters:                         # optional
      - condition: status = 'paid'
        columns: [acme.shop.orders.status]
```

```sh
kumosql impact . --target shop.orders.amount --known-lineage lineage.yaml
```

The file is YAML or JSON. A CSV file, a JSON array or JSON lines with `table`, `column`, `source_table` and `source_column` works too, with one row per source. Rows have no filters. A name without a project means the project's default. Sources are top-level columns.

KumoSQL does not check what you state, so the answer says what it used. `known_lineage` lists each table with the number of stated columns. `read: false` means that nothing loaded reads the table, so check its spelling. `in_project: true` means that the project or a loaded job builds the table. The stated columns then replace what its SQL says, and its other columns keep their lineage. Edges that you state have the source `known_lineage`.

What you leave out stays unknown. A column that you do not state is `not_stated`, a `SELECT *` from the table does not shrink to the stated columns, and `impact` lists the table under `unknown` when a column that it may read changes. `all_columns: true` says that the table has no other columns, and `--schema` can list them. Without `filters`, the table's columns have the reason `filters_unknown`.

`lineage`, `impact`, `unused-columns`, `schema-change`, `change-report`, `ci-check`, `mcp serve` and `mcp call` take the option. The `known_lineage` key of [`kumosql.yaml`](config.md) reaches the same commands. A command that proves or plans changes does not use it.

### Job history reports

```sh
kumosql table-usage . --jobs jobs.json --table mart.orders
kumosql workload . --jobs jobs.json
kumosql model-costs . --jobs jobs.json --usd-per-tb 6.25
kumosql measured-savings . --jobs jobs.json --changes changes.json --window-days 14 --fail-on regression
```

These four read a saved `INFORMATION_SCHEMA.JOBS` export (JSON, JSON lines or CSV). They print counts, table names and column names. Query text, job ids and the names of people stay out of the reports.

`--jobs` repeats, and a job that two files hold counts once. `--from TIME` and `--to TIME` keep the jobs created at or after the first time and before the second (`2026-11-01` or `2026-11-01T06:00:00Z`). They need a `creation_time` in every row. `advisor` and `repeated-work` take the same options.

- `table-usage` counts readers, not runs: a person, a `reader` label or a destination table counts once. `confidence` is `low` with few readers or when most of them could not be examined. `not_read` lists the tables that no record reads, which is not proof that nothing reads them.
- `workload` splits jobs into builds of a table and reads of it, per day. Reads with the same query text are one entry of `templates`. `excluded` counts the jobs left out: cache hits, dry runs, failed jobs, scripts whose child jobs are present and jobs without a measurement.
- `model-costs` gives the whole cost of each job to one place: the table it wrote, else the table that one of its labels names (`--label KEY`, by default `target` and `action_target`), else, when it wrote no table, the one model it read. The rest is `unattributed`, with the reasons, so `attributed` and `unattributed` add up to `total`. `unattributed_jobs` lists the most expensive of those jobs with their reason, 20 by default (`--unattributed-jobs N`). Figures are bytes billed, or slot milliseconds with `--compute editions`. With `--usd-per-tb`, or `--compute editions --usd-per-slot-hour`, they are money.
- `measured-savings` compares the cost per day of the jobs that write or read a change's tables, in equal windows before and after it. A window ends early at a revert, at the next change to the same tables, and where the job history begins or ends. `jobs.without_unit` counts the jobs left out because they have no value for `--unit`. Everything else that changed in the window counts too, so read a small saving with care. A change log is a list of records:

```json
[{"id": "c1", "title": "Prune columns", "deployed_at": "2026-11-06T00:00:00Z", "nodes": ["mart.orders"], "predicted_saving": 500000000}]
```

With `predicted_saving` (per day, in `--unit`), `prediction_score` says how well the predictions ranked and sized the measured savings. `--fail-on regression` exits with status 3 when a change costs more after than before.

### As-of joins

```sh
kumosql asof-check --table proj.pricing.prices --key product_id --start valid_from --end valid_to --probe-time ordered_at
```

An as-of join (`p.valid_from <= o.ordered_at AND o.ordered_at < p.valid_to`) returns one version per row only when the periods of an entity do not overlap. `overlap_check.sql` is the query that checks it. Run it yourself, then record the result in a file and pass it with `--runs`:

```json
[{"check": {"table": "proj.pricing.prices", "entity": ["product_id"], "start": "valid_from", "end": "valid_to", "null_start": "invalid", "null_end": "unbounded"},
  "result": "passed", "snapshot": null, "observed_at": "2026-11-01T06:00:00Z"}]
```

`check` repeats `overlap_check.check` of the report. With a passing run of the same rule, `matches` is `at_most_one`, and a `LEFT` as-of join keeps exactly one row per joined row. A run on live data counts for `--max-age-seconds` (a day by default); with `--snapshot ID` only runs on that snapshot count. A row can still match no period, so `coverage` is never established. `--fail-on unknown` exits with status 3 without a conclusion.

### Checking contracts

[Contracts](contracts.md) are files in your repository that state facts about your tables. These commands check the files against the project and say what each contract is worth. None of them reads a warehouse.

```sh
kumosql fd-contracts . --fail-on invalid --fail-on unresolved --fail-on ties
kumosql stand-ins . --fail-on non-compliant
kumosql semantic-coverage . --min-coverage sqlx_to_malloy=0.8 --fail-on catalog
kumosql contracts-admit manifest.json --policy contractual --nonempty shop.orders --fail-on conflicts
kumosql contracts-withdraw manifest.json --contract orders_key --schema schema.sql --pairs pairs.json
```

- `fd-contracts` finds the tables of each contract in the project and lists the models that read a column it covers. For a `pick` contract, `ties` says whether the tie-breaker always picks the same row, from the unique keys of the project and `--facts`. `check_sql` returns the rows that break the contract. KumoSQL prints the query and does not run it. `assertion` is the same check as a Dataform assertion: a `file_name` and the `source` to save in `definitions/`. `table_facts` is what the `entity` contracts state: save the report and give it to `prove --facts` or `simplify-fd --fds`.
- `stand-ins` lists every model that reads a stand-in table. A reader is `compliant` when the contract covers each column it reads, and `reduce --stand-ins` can then rewrite it. `checks` has, for each contract, the query that returns the rows that break it (`check_sql`) and the same check as a Dataform `assertion`. A contract is only as good as this check: run it before you rely on `compliant`.
- `semantic-coverage` gives a covered share per layer, such as `sqlx_to_malloy`. `--min-coverage LAYER=RATIO` sets the least share of a layer, and `--fail-on catalog` fails when the catalog names a table or metric that does not exist.
- `contracts-admit --nonempty TABLE` says that a table has rows. Contracts that no row can satisfy together are then `conflicts`. Without it they are `only_when_empty`, because an empty table satisfies them. The search covers common contradictions only, so an empty list does not prove that the contracts agree.
- `--trust-checks CONTRACT` and `--trust-enforcement CONTRACT` of `contracts-admit`, `contracts-withdraw` and `facts-propagate` say that a claim in the file is true: that its recorded checks passed, or that BigQuery enforces it. Name a contract by label or fact id, or give `all`. A file cannot vouch for itself, so the `strict` and `snapshot` policies admit nothing without these flags. KumoSQL does not repeat the check. See [claims and authorization](contracts.md#claims-and-authorization).
- `--policy snapshot --snapshot ID` admits only facts that a trusted check verified on that table snapshot. The ID is the `snapshot` of the recorded check.
- `--now SECONDS` is the moment to judge at. `--trust-checks` needs it, and so does a contract with an `expires_at`: without it such a contract is not used. KumoSQL does not read the clock. Every command that proves something with `--contracts` takes it.
- A contract that a command did not use is listed with the reason: in `excluded` (`contracts-admit`), `excluded_contracts` (`prove`, `prove-models`, `semantic-parity`, `facts-propagate`) or `unused_contracts` (the others). It says what the contract states, never a value it compares with.
- `prove --contracts` lists in `skipped_joins` each join that a `column_agreement` contract could have removed and the premise that is missing.
- `facts-propagate` says in `facts` what each fact id states, for the contracts and for what follows from them in each model. `--without CONTRACT` lists the facts that are `lost` when you drop that contract.
- `contracts-withdraw` proves each pair of queries twice, with all contracts and without the named one. `changed` means that the verdict rests on the contract. `trusted_claims` says what each claim you trusted did for the contract: `relied`, `shared` (another trusted claim would do), `superseded` (another one is stronger), `not_applicable` or `unattributed`. `--pairs` takes a JSON list of `{"name", "left", "right"}`, at most 16. For one pair, use `--left` and `--right`.

`fd-contracts`, `stand-ins` and `semantic-coverage` take their files from the `semantic` section of [`kumosql.yaml`](config.md) when you give none. A document of another kind in the same folder is skipped and counted.

### Readers from job history and reports

```sh
kumosql impact . --table reporting.fct_sales --jobs exports/jobs.json --reports dashboards.json
kumosql impact . --target reporting.fct_sales.amount --folder definitions/finance
kumosql pipeline-graph . --jobs exports/jobs.json
```

A job history export says which tables a job read (`referenced_tables`) and wrote (`destination_table`). Query text is not needed.

- `impact --jobs` lists the tables that jobs built from the target in `observed`, when the project's own SQL does not show them. `queried` counts the jobs that read the target or an affected model and wrote no table.
- `pipeline-graph --jobs` adds these reads as edges with `observed: true`, `first_seen`, `last_seen` and `observed_count`. `observations` counts the reads that add no edge and the tables that are not in the project. `--jobs-where user_email=etl@example.com` (repeatable; every one must match) uses only the jobs whose field has that value and counts the rest in `observations.filtered`. `observations.unattributed_samples` shows the first reads that add no edge, each with its reason: `missing_destination` or `no_references`.
- `impact --reports` takes [report dependency files](report-dependencies.md), for example from `kumosql report-dependencies`. `reports` lists each dashboard or report that the change affects, with the columns it uses.
- `impact --select`, `--tag` and `--folder` choose the models to list. The other readers are counted in `out_of_scope`. `external_consumers` and `queried` still cover every affected model.

A BigQuery script records one job per statement, and the statements pass data through temporary tables. Every `--jobs` option for recorded reads (`impact`, `pipeline-graph`, `shared-logic`, `filter-pushdown` and `coverage`) follows these tables, so the reader is the table that the script built. An export is a record of the jobs that ran, not of every reader.

### Checking a query against a schema

```sh
kumosql types - --schema schema.sql --functions udfs.sql < query.sql
kumosql check - --schema columns.csv --fail-on findings --fail-on ties < query.sql
kumosql check - --project . --fail-on findings --fail-on cautions < draft.sqlx
kumosql snapshot-check columns.csv --max-age-days 7
kumosql snapshot-check columns.csv --project . --fail-on drift
```

`types` lists each output column with its GoogleSQL type and `required` (true when it can never be NULL). `findings` are errors that BigQuery would raise, such as an unknown column or operands without a common type. What the schema does not settle is listed under `unknown` and never guessed. `--qualify` also prints the query with a table alias on every column.

With `--schema` or `--functions`, `check` adds the same result as `types` and knows more in its own checks:

- which columns can be NULL, for `NOT IN`;
- which columns a table has, for name clashes;
- how a table is partitioned, for filters that BigQuery cannot use to skip partitions. Partitioning is read from `PARTITION BY` in DDL, from `is_partitioning_column` in a column export, or from `tables.get` answers.

A table that the schema lacks is a gap. With `--complete-schema` it is an `unknown_table` error. `--functions` takes `CREATE FUNCTION` statements (`.sql` files or folders, or an `INFORMATION_SCHEMA.ROUTINES` export), so calls to your own functions have a type.

`--facts FILE` or `--facts-json JSON` declares keys, `NOT NULL` columns and functional dependencies, in the [format of `prove --facts`](#comparing-scripts-and-dml). A window or `LIMIT` that orders by a declared key does not depend on ties. `--contracts FILE` adds the facts of a contract manifest or of a saved `facts` report, and `unused_contracts` lists those it could not use (`ties` and `simplify-fd` take it too). KumoSQL trusts these facts and does not check them. A `PRIMARY KEY` in the DDL of `--schema` is not used, because BigQuery does not enforce it.

With `--facts` or `--project`, `check` also looks at every join. A join whose other side can have several rows per key repeats rows, and a `SUM` or `COUNT` after it counts them twice. That is a finding. When no key of a table is known, the join is listed under `gaps`.

`cautions` are not errors, but the number may be wrong: a ratio that is averaged or summed again, or a date taken in the default time zone, UTC. `assumptions` lists what the answer rests on, such as a declared key that nothing has checked.

`--project DIR` reads the tables of a Dataform project, or of a folder of `.sql` files:

- `ref("name")` in the query names a table of the project, and `--self-table` says what `${self()}` stands for. Any other template expression is refused.
- The models give the columns, types, keys and partitioning. `--compiled` uses the compiled graph. `--schema-snapshot` adds the deployed columns, and `check` then reports a column that the deployed table lacks.
- `check` also takes `--assume-grain TABLE=COL[,COL]`, `--column-attributes FILE` (time zones, units and scales), `--docs DIR`, `--malloy DIR` and `--profiles DIR` (which say what is known about keys and columns).

`check` and `types` exit with status 0 when they find something. `--fail-on findings` makes that status 3, and `check --fail-on ties` and `check --fail-on cautions` do the same for results that depend on ties and for cautions.

A query that cannot be parsed is an input error. The message gives the line and the column, in the SQLX file when the input is SQLX, and never the text of the query.

`snapshot-check` counts the tables and columns of a column export, the rows it skips and the types it cannot read. The age comes from an `exported_at` column, or else from the file's modification time. `--max-age-days` fails the `stale` gate when the export is older or its age is not known.

`snapshot-check --project DIR` compares each table that the project builds with the export: missing and additional columns, types, partitioning and clustering. `deployed.tables` lists only the tables that differ, that the export lacks (`not_in_snapshot`) or that could not be compared, with the reason. A missing and an additional column of the same type are a `possible_renames` entry when their names are close. `--fail-on drift` and `--fail-on missing` make that exit status 3.

### Checking a project

```sh
kumosql project-checks . --schema columns.csv --fail-on findings
kumosql project-checks . --check loader_diagnostics
kumosql project-checks . --check zones --column-attributes attributes.yaml
```

`project-checks` runs every check, and `--check NAME` only one. An unknown name is an input error that lists them all. `--fail-on findings` exits with status 3 when a finding is listed.

- `loader_diagnostics` lists the files, references and queries that KumoSQL could not read in full. Every other report leaves those out. An `actions.yaml` of Dataform 3 is one of them (`actions_yaml_not_read`): give the compiled graph (`--compiled`) for a project that declares its actions there.
- `definition_conflicts` lists column names that are computed differently in several tables. `kumosql definition-conflicts` shows each definition.
- `ratio_reaggregated` lists models that average or sum a ratio from another model, and names the numerator and the denominator.
- `zones` and `scale` compare the time zones and scales that the project declares for its columns, or that `--column-attributes` or `--docs` declares.
- `time_zone_default` lists dates taken in the default time zone, UTC. Many projects do this on purpose, so it runs only with `--check time_zone_default`.
- `query_rules` runs the static rules of [`check`](#checking-a-query-against-a-schema) over the query of every model: a branch of a `CASE` that is never reached, `NOT IN` over a column that may be `NULL`, a `LIMIT` without `ORDER BY` in a CTE that is read twice, and the others. Each finding ends with the name of its rule. It runs only with `--check query_rules`.

`--assume-grain`, `--malloy` and `--profiles` say more about keys, as in `check`. `not_checked` says what a check could not decide.

### Comparing and simplifying queries

```sh
kumosql optimize - --schema schema.sql --facts facts.json < query.sql
kumosql difference "SELECT id FROM t WHERE x > 10" "SELECT id FROM t WHERE x > 20"
kumosql sample-check - "$(cat new.sql)" --schema schema.sql < old.sql
kumosql sample-data --schema schema.sql --rows 50 > rows.json
kumosql eval "SELECT COUNT(*) FROM mart.orders" --tables rows.json
```

- `optimize` proposes simpler forms with relational rules and single deletions, and the prover decides. `sql` is the query as given unless a form is proven. `--facts` and `--contracts` are your word that the keys hold, so a proof may rest on them; `assumptions` lists what it rests on. `--candidates` prints every form that was tried with its `source` (`rules`, `deletions` or `simplify`) and why it was not used. `rewrite` applies the named, layout-preserving rules instead.
- `canonicalize` prints the form that the prover compares. Equal `fingerprint` values mean equal rows, up to `assumptions`. Different ones mean nothing.
- `difference` answers "the same, except on rows where P holds". `surface.predicate_sql` is verified: without such a row the queries agree. `surface.check_sql` counts these rows; run it yourself. `rule` is the predicate as a known-difference rule, and `--save-rule FILE` writes it to a new file for `reconcile --rules`.
- `certificate` covers three rewrites only: a filter that a stronger one implies, a `LEFT JOIN` to grouped rows that nothing reads, and `GROUP BY` of one key against `DISTINCT`. The simpler query comes second. `--save FILE` writes the certificate to a new file, and `--check FILE` replays it on the queries and the schema given now: `still_holds`, `invalid` or `unsupported`. See [proof certificates](proof-certificates.md).
- `sample-check` runs both queries with the built-in evaluator on tables made from a seed. `different` is a real counterexample. `equivalent` means only that the samples agreed, so `proof` is always false.
- `sample-data` prints the rows themselves. The same seed gives the same rows, and declared keys, NOT NULL columns and foreign keys hold in them. It makes `INT64`, `FLOAT64`, `NUMERIC`, `STRING`, `BOOL` and `DATE` columns and arrays of them. Without a query it needs `--schema` or `--project`, and a project gives the tables whose columns all have a known type.
- `prove-backend` asks one prover. `prove` remains the command that decides whether a change is admitted.

| `--backend` | What it does |
| --- | --- |
| `algebraic` (default) | The built-in constraint prover, with `--exact-arithmetic` and `--extended-syntax` |
| `congruence` | Matches the unchanged parts and proves only the changed ones, listed in `congruence.subtrees` |
| `shared-templates` | Reads a SQLX expression spelled the same on both sides as one unknown value |
| `z3` | Runs your `z3` program (`KUMOSQL_Z3`, or `z3` on `PATH`) |
| `sqlsolver` | Runs your SQLSolver JAR (`KUMOSQL_SQLSOLVER_HOME`) with your Java (`KUMOSQL_JAVA`, a `jre` folder in that home, `JAVA_HOME` or `PATH`) |
| `auto` | `algebraic`, then `sqlsolver` when that decides nothing |

`z3`, `sqlsolver` and `auto` start a program on this computer and give it both queries in a temporary folder that is removed afterwards. Nothing is downloaded. When the program is missing, the status is `unknown` and `reason` says so.

These reports hold your queries, or rows with constants from them. `prove` leaves both out, so use `prove` where a log is shared.

### Config blocks and schedules

```sh
kumosql sqlx-config show shop 'labels.team, tags where type in (table, view)'
kumosql sqlx-config edit shop 'labels.team = "finance" where type in (table, view)'
kumosql sqlx-config edit shop 'tags += "daily" where file like "definitions/staging/**"' --output plan.json
kumosql sqlx-config edit shop --plan plan.json --apply
```

**Edits** are `PATH = VALUE`, `PATH += VALUE`, `PATH -= VALUE` and `delete PATH`, joined by `;`. `labels.` is short for `bigquery.labels.`. A **condition** compares `type`, `name`, `file` or any path of the block with `in`, `not in`, `=`, `!=`, `~ "regex"`, `like "glob"` or `has`, joined by `and`, `or` and `not`. `--files GLOB` narrows the files by path first.

`edit` prints a diff per file and writes nothing without `--apply`. Everything an edit does not touch stays the same, byte for byte: line ends, indentation, quotes and comments. Assertion files are `skipped` unless the condition names their type. A file whose edit would touch a value that only Dataform can compute, such as `bigquery: constants.OPTIONS`, is `refused`, and the exit status is then 3. A plan saved with `--output` can be applied later with `--plan FILE --apply`; a file that changed since is left alone and reported. In Windows PowerShell 5.1, use single quotes inside the command (`"labels.team = 'finance'"`).

**Schedules.** `schedules` reads the workflow configurations of a Dataform repository from a file, as the Dataform API lists them (`workflowConfigs`), or the same list in YAML. For each production schedule it lists the models it runs, by tag, by name or all of them, with dependencies or dependents when the schedule includes them. `unscheduled` lists enabled tables, views and operations that no schedule runs.

```sh
kumosql schedules shop --workflows workflows.json --releases releases.json --fail-on unscheduled
```

A release can rename the tables it builds (`schemaSuffix`, `tablePrefix`, `defaultSchema`), so give the release configurations with `--releases` when it does. Without them a release is read as one without overrides, and `releases_assumed` is true. A table name that matches no model, or several, is reported and selects nothing. `--fail-on unresolved` exits with status 3 for such a schedule.

### Workbooks and notebooks

```sh
kumosql workbook view sales.twbx --format text
kumosql workbook find sales.twbx "Net revenue"
kumosql workbook tables sales.twbx --table mart.orders
kumosql workbook patch sales.twbx rename-field "Net revenue" "Revenue (net)"
kumosql workbook patch sales.twbx swap-datasource Orders --table mart.orders=mart.orders_v2 --output new.twbx
kumosql notebook timeline analysis.ipynb --errors-only --format text
```

`view` lists data sources, fields with their formulas, custom SQL, parameters, sheets and dashboards; `--sheet` or `--datasource` shows one with what belongs to it. `find` says which sheets, filters and dashboards use a field, directly or through other calculated fields. `tables` lists the warehouse tables each data source reads, custom SQL included. `--format text` prints a short text form for a terminal or an agent.

`patch` has four changes: `rename-field`, `swap-datasource` (BigQuery connections), `set-color` and `set-format`. Each edits only the XML it must, parses the result again and compares it with the original. The document shows the diff. Nothing is written without `--apply` (change the workbook itself) or `--output FILE` (a new file; an existing one is never replaced). A change that cannot be made safely is `refused` with the reason, and the exit status is 3.

These reports hold what the file holds: custom SQL, formulas, filter values, cell sources and cell outputs.

### The asset index and renames

An asset index is one local JSON file that knows who writes, reads, owns and names each table.

```sh
kumosql asset-index add --dataform shop --sql-jobs jobs --workbooks reports --docs docs
kumosql asset-index add --job-history jobs.json --covers my-project
kumosql asset-index ask readers mart.orders --since 90d --outside-project
kumosql asset-index ask where-defined net_revenue
kumosql asset-index refresh
```

- **`add`** reads sources into the index: Dataform projects or compiled graphs, folders of scheduled SQL, job history exports, Tableau workbooks, notebooks, [boundary files](external-consumers.md), folders of docs and [report dependency files](report-dependencies.md). A source that is there already is replaced. All sources are read first and the file is written once, so a source that fails leaves the index as it was.
- **`refresh`** reads every source again. A source that is gone keeps what it said before and is counted in `kept`.
- **`show`** lists the sources and the `gaps`: what could not be read, and why.
- **`ask`** answers one of `writers`, `readers`, `freshness`, `owner`, `where-defined` and `references`. An answer is limited to `--max-bytes` and names what the index cannot see as `unknown`, for example a project without job history. `--strict-freshness` refuses to answer from job history that ended more than two days ago.

The file is `asset-index/assets.json` in the KumoSQL data folder, or `--index FILE`. It holds file paths, table and column names, and the identities in job history. It never holds query text. Answers show people as pseudonyms unless you pass `--principals show`; `--hash-principals`, for a new index, stores them hashed. `add` asks `git` in the source folders when each file last changed and by whom, unless you pass `--no-git`. [`kumosql mcp serve --asset-index FILE`](mcp-server.md) answers agents from the same file.

**Reports from a catalog.** `report-dependencies` turns saved OpenMetadata responses into a file for `asset-index add --reports`. See [the format of its input](report-dependencies.md#import-saved-openmetadata-responses).

**Renaming a table.** `rename-asset` finds every reference to a table with the index, reading the folders again so that recent edits count.

```sh
kumosql rename-asset mart.orders orders_v2 --format text
kumosql rename-asset mart.orders orders_v2 --output plan.json
kumosql rename-asset --plan plan.json --apply
kumosql rename-asset --plan plan.json --check
```

Without `--apply` it only prints the plan: the edits by file, the references it leaves for you with the reason, and the workbooks that read the table. `--apply` writes all edits, or none when a file changed since the plan was made, and then searches again. It exits with status 3 while an old name is left; `--check` runs that search alone. Generated files are listed to regenerate (`--edit-generated` edits them), and workbooks change only with `--edit-workbooks`. The tables in the warehouse are not renamed.

### `kumosql config [--explain]`

The resolved settings of `kumosql.yaml` after flags are applied, as `kumosql/config/v1`; `--explain` adds each setting's origin (`file`, `flag` or `default`). See [config.md](config.md).

### `kumosql assertions <project-dir> [--documented-keys PATH]... [--contracts FILE]`
 When documents were scanned but none holds a `keys:` block, the report adds a `hints` entry (`no_documented_keys`, with the number of files scanned and the expected block shape); with at least one block it has no `hints`.
Reads the Dataform project and reports what became of each assertion it declares, whether the table keys written in documentation have assertions, and how the checks KumoSQL would generate compare with the declared ones. `--documented-keys` names Markdown files (with YAML front matter) or YAML files holding a `keys` mapping, or folders of them, and may repeat; without it the `documented_keys` list of `kumosql.yaml` is used. `--contracts` adds the enabled unique, not-null and row-predicate facts of a contract manifest as expected checks. Only local files are read and nothing is written. See [assertion audit](assertion-audit.md) for the formats, the reason codes and what `weaker` means.

### `kumosql usage <file>...`

Reads one or more usage exports and prints the consumers they describe (who reads which tables and columns, when last seen, how often) as `kumosql/usage/v1`. The same files are what `--usage` takes on `change-report`, `impact`, `reduce` and `untangle`. See [readers outside the project](external-consumers.md) for the format, the accepted exports and how each command uses them. Only the named files are read.

### `kumosql repeated-work <project-dir> [--min-nodes N] [--similarity X] [--min-readers N] [--jobs FILE]... [--from TIME] [--to TIME]`

Finds work that repeats across the models of a Dataform project: identical logic, similar logic (Jaccard similarity of at least `--similarity`, default 0.7, for SELECTs of at least `--min-nodes` nodes, default 12) and tables read by at least `--min-readers` models (default 3). Each finding carries `certainty` (`identical_text`, `similar` or `same_source`) so similarity is never mistaken for identity. Detection only: without a job history it does not say how often something runs or what it costs.

`--jobs FILE` adds what the repeated work costs. Each finding then has `measured`: the bytes, slot time and cost of the jobs that built its models, how many jobs that is, how many of its models no job built (`models_without_jobs`) and how many tables read them, directly or not (`downstream_tables`). The most expensive finding comes first. A job counts for the table it writes, or for the table its label names (`--label`, default `target`, then `action_target`); a query that only reads a model does not count. The cost is of building the whole models, not only the repeated part, so it is an upper bound of what one shared model saves. It is in bytes billed, or in slot milliseconds with `--compute editions`; `--usd-per-tb` or `--usd-per-slot-hour` (or `cost_rates` of `kumosql.yaml`) makes it money. The top-level `measured` names the unit, the rates and the time window of the history.

```sh
kumosql repeated-work dataform --jobs jobs.json --usd-per-tb 6.25
```

A `repeated_join` finding is the same join of several tables read in several models (or twice in one): the same set of base tables joined on the same keys, whatever the aliases, the order of the tables or the side of each equality. Its cluster key is the sorted table set plus the normalized join predicates (`join_keys`, one `table.column = table.column` each); only inner and cross joins of plain tables count, and a cluster whose places are all already reported as identical or similar logic is not reported again. Single-table scans (`repeated_scan`) are unchanged.

### `kumosql find-expression <project-dir> --expression SQL`

Finds every place in the project that computes an expression: `kumosql find-expression . -e "amount - discount"`. Copies are matched after normalization, so aliases, layout and the order of equivalent terms do not matter. `variants` groups the copies: the group that is exactly yours has `same_as_yours`, and the others say in `differs` which constant or `CASE` branch is not the same. For a `CASE`, `related` lists the ones that contain, extend or overlap it. A model that could not be searched is in `not_searched`, so an empty answer is never mistaken for "nowhere". A bare column or constant is refused as too small to search for. Pass `-` to read the expression from stdin.

### `kumosql definition-conflicts <project-dir> [--malloy DIR]... [--term NAME]... [--variants] [--include-keys] [--limit N] [--data-dir DIR]`

A term is an output column name. The command compares what each model means by it (source columns, aggregate, row filters, grain) and lists the terms with two or more definitions, computed ones first, with one sentence per difference. `--malloy` adds the dimensions and measures of a folder of `.malloy` files. `--term` reports named terms even when their definitions agree. `--variants` treats names that differ in a unit or total affix (`revenue`, `total_revenue_usd`) as one term. Keys and housekeeping columns are skipped unless `--include-keys` is given. With `--data-dir`, conflicts that a saved crosswalk already records are `acknowledged`; no crosswalk is read without it.

### `kumosql policy-tags <project-dir> [--table NAME]...`

Lists the `bigqueryPolicyTags` that Dataform configs declare, per column and nested field (`payload.email`). A tag built by code is `unresolved` with a reason, never treated as "no tag". These are declarations: the command does not say that BigQuery enforces them, and columns derived from a tagged one do not inherit its tags.

### `kumosql boundary <project-dir> --file FILE [--table T [--column C]]`

Reads a boundary file: a YAML or JSON list of the jobs outside the repository that build a declared source (`producers`) and of the dashboards, notebooks and semantic models that read project tables (`consumers`).

```yaml
producers:
  - table: shop.raw.orders
    by: {kind: scheduled_query, id: load-orders}
    sql: external/load_orders.sql
consumers:
  - {name: weekly_dashboard, kind: dashboard, sql: external/weekly.sql}
  - {name: sales_model, kind: semantic, path: "malloy/*.malloy"}
```

The report traces each producer's SQL and lists the tables each consumer reads. `--table` (and `--column`) adds who outside the project reads that table or column, and how that is known: `reads (SQL)`, `reads (Malloy)` or `reads (by text)`. A consumer whose files cannot be read is `unknown`, never "no reader". Paths are relative to the boundary file, and nothing it names is contacted.

### `kumosql shared-logic <project-dir> [--jobs FILE]... [--min-nodes N] [--threshold X] [--no-verify] [--verify-limit N]`

Proposes a shared model for each SELECT that repeats, exactly or nearly, across models. A proposal has the `shared_sql`, the `sites` to replace, the filters a site still needs (`residual_filters`), every model that reads an edited one, and the proof of each edit: it is `ready` only when every edited model is proven equal or unchanged. `--jobs` counts the tables that job history reads as consumers. `shared-models` covers repeated `WITH` tables and writes patches; this command looks at every SELECT and writes none.

### `kumosql filter-pushdown <project-dir> [--jobs FILE]...`

Finds filters that every reader of a model applies, so the model could apply them once. Models whose readers do not agree, or cannot all be read, are in `refusals` with a reason. Proposals are advice and are never `ready`: a reader outside the project would lose rows, so pass `--jobs` to count the readers that job history shows.

### `kumosql report-map <project-dir> --report MODEL [--models DIR] [--top N]`

Maps each output column of a SQL report onto the measures and dimensions of a Malloy model. A column is `proven` when the field has the same table, aggregate, columns and filters, `likely` when part of that evidence is missing, and `no_measure_yet` otherwise; a similar name alone never proves anything. The report also has Malloy to add for what the model lacks and `draft_malloy`, a query that keeps the report's filters and grain. `--models` defaults to `semantic.models` of `kumosql.yaml`. Give `--schema` when the report reads undeclared columns.

The answer also compiles the draft as `serve` does (`draft`), writes one read-only query comparing the report's rows with the draft's (`reconciliation`; it needs `--schema`) and lists `next_steps`. Nothing is run or written. [Mapping a SQL report onto a Malloy model](report-map.md) has a worked example, the labels and the limits.

### `kumosql equivalence list|add|remove|suggest`

```sh
kumosql equivalence suggest dataform --left legacy --right mart
kumosql equivalence add mart.orders legacy.orders order_id=id amount=total --verified-at 2026-12-01
kumosql equivalence add mart.orders legacy.orders_net net=total --status differs --explanation "net of tax"
kumosql equivalence add - legacy.audit_log --status missing
kumosql equivalence list --table legacy.orders
kumosql equivalence remove legacy.orders
```

The crosswalk records how the tables of two versions of a project correspond. An `equal` entry says `RIGHT` holds the same values as `LEFT`, in the listed column pairs or, with `--whole`, in every column. It is a declaration, not a proof: any proof that reads `RIGHT` may assume it, so check it first. `differs` and `missing` entries are records only and never enter a proof. `metrics consistency` and `definition-conflicts --data-dir` treat a `differs` entry as acknowledged.

`add` and `remove` write `equivalences.json` (`equal`) or `crosswalk.json` (`differs`, `missing`) in the KumoSQL data folder (`KUMOSQL_HOME`, else the platform's) or in `--data-dir`. They write nothing else, and they refuse to write when either file cannot be read as a whole. An entry that repeats or contradicts a saved one is refused; remove the old one first.

`suggest` compares every table `--left` names with every table `--right` names. Each takes tables, datasets, project folders, name prefixes or globs. Columns match on the source column, aggregate or expression behind them, whatever they are called, and a shared name alone never makes a suggestion. Each suggestion has a `score`, what to `review`, and a `command_hint` that would save it. It proposes `equal` only when the grain and the row filters of both tables agree. Nothing is saved.

### `kumosql overlap <project-dir> (--model MODEL | --sql SQL) [--min-coverage RATIO] [--select GLOB]... [--tag TAG]... [--folder DIR]...`

Compares the target with every other table of the project. A column whose lineage or type is unknown no longer rules a table out: the known columns are compared and each match carries `coverage` (`known_columns`, `total_columns`, `ratio`) and `unknown_columns` (names only). A match that holds for the known columns of a partly known target has the kind `known_columns_match` (confidence `low`), never `same_meaning` or `contains`, and sorts after both. `--min-coverage` (0 to 1, default 0.5) is the smallest share of the target's columns that must be known; a table under it, or a target with no known column, is skipped as `incomplete_lineage` and counted in `skipped`.

By default the target is compared with every model. `--select`, `--tag` and `--folder` narrow that to the models that match each of the flags you give; the others are counted in `skipped` as `outside_scope`. `--role TABLE=dimension|fact|bridge` and `--sizes FILE` tell the command about table roles, which each match reports. `rollups` takes the same five flags.

### `kumosql rollups <project-dir> (--model MODEL | --sql SQL) [--mapping CHILD=PARENT[,fixed][,complete]]... [--min-coverage RATIO]`

Finds tables at a finer grain that can answer the target. `--mapping` states that one column determines another, each written with the full name of its table: `--mapping col:shop.core.stores.store_id=col:shop.core.stores.region`. A result that rests on it lists two conditions: a child never changes its parent, and every child has one. Add `,fixed` or `,complete` to state them.

The same fallback for finer-grain sources: coverage counts the target's non-key columns (a measure a hidden-column table cannot supply is unknown), each result carries `coverage` and `unknown_columns`, and `--min-coverage` (0 to 1, default 0: at least one known column) skips a table as `incomplete_lineage` below it. The summary counts the tables compared on the known columns only.

### `kumosql view-candidates [<project-dir> | --workload FILE] [--min-support N] [--max-tables N] [--budget N]`

Mines the join shapes that several queries share. Non-recursive `WITH` (each CTE body is mined on its own), window functions, `QUALIFY` and `LIMIT` are accepted. A query that uses `WITH`, windows, `QUALIFY` or `LIMIT` still supports the candidate, but a rewrite of it on top of the view cannot be proven, so none is proposed: the candidate's `rewrite_limits` names the features per query. Every query that is still skipped has a typed entry in `skip_reasons` (`query`, `code`; no SQL), `skipped_by_code` counts them by code, and `queries` is the number looked at. `outer_join` is a `RIGHT` or `FULL` join (a `LEFT JOIN` is mined for its inner-join part). Codes: `parse_error`, `not_a_single_query`, `recursive_cte`, `set_operation`, `pipe_syntax`, `no_from`, `outer_join`, `using_join`, `derived_table`, `subquery`, `unnest`, `star`, `unresolved_columns`, `grouping`, `named_window`.

### `kumosql advisor <project-dir> [--jobs FILE]... [--from TIME] [--to TIME] [--sizes FILE] [--usd-per-tb N] [--workflows FILE] [--min-readers N] [--max-per-kind N] ...`

| Flag | Effect |
| --- | --- |
| `--usd-per-tb N`, or `--compute editions --usd-per-slot-hour N` | Costs and savings are money in place of bytes billed or slot milliseconds. `cost_rates` of `kumosql.yaml` sets the default rates |
| `--usd-per-gb-month N` | Counts the storage a new table adds |
| `--workflows FILE` | The production schedules, as [`schedules`](#config-blocks-and-schedules) reads them, with `--releases`, `--production-release` and `--repository`. Tables that the same schedules refresh are judged as refreshed together. Without it only the build times in `--jobs` show that. `unresolved_schedules` lists the schedules that could not be used in full, as in `shared-models` |
| `--sizes FILE` | A JSON object with one entry per table: `rows`, and optionally `bytes`, `columns` (the bytes of each column) and `types`. A file of another shape is an input error |
| `--changed-fraction X` | The share of a table's partitions that change per run (above 0, at most 1), for the cost of an incremental build. The default is one day of a year |
| `--late-spread X` | How many partitions of a table one changed parent partition touches when the two are partitioned by different columns (default 2) |
| `--key-span X` | How many partitions hold the old and new rows of the changed keys, for a build by key (default 3) |

Besides the materialization and incremental-fit advice, the report has `static_advice`: advice read from the project alone, each item marked `evidence.basis: "static"` (job-history advice is a different basis) and returned with or without `--jobs`. It reuses the project analyses and collects nothing: `unread_model` (a leaf table nothing reads), `view_could_be_table` (a costly, deterministic view with at least `--min-readers` readers, default 3), `repeated_join` and `repeated_logic` (from `repeated-work`), `missing_partition` (an incremental table with a date- or time-named output column and no `partitionBy`) and `missing_cluster` (an incremental table with a merge or unique key and no `clusterBy`). Confidence is `low` or `medium`, never higher, because a static signal does not know how often anything runs. `--max-per-kind` caps the items of each kind (default 100); `summary` counts them in full and `truncated` says how many were left out.

### `kumosql shared-models <project-dir> [--group-id ID] [--name NAME] [--kind view|table] [--min-nodes N] [--conventions FILE] [--tiers] [--near-duplicates [--similarity RATIO] [--conditions]] [--admit CATEGORIES] [--workflows FILE]`

Lists the CTEs repeated across models and, with `--group-id`, a dry-run patch that moves one into a new model (nothing is written). The patch's config follows the project: schema, tags, description, `uniqueKey` and `nonNull` from the consumers and the query, and two-part `ref()` when the project writes them. `--conventions FILE` (or `conventions` in `kumosql.yaml`) names a YAML file of rules (name prefix and pattern, required tags, required description, schema per prefix) the new model is linted against. The patch also reports an existing model that already holds the query (`reuse`, with every consumer proved against it) and a view-or-table recommendation with its evidence (`materialization`). `--workflows FILE` (with `--releases`, `--production-release` and `--repository`, as `schedules` takes them) adds the production schedules: readers that run at different times make it a view. See [shared models](refactor.md#shared-models-conventions-reuse-and-materialization).

Every patch and every `--group-id` check names the route that proved it (`proved_by`: `by_construction`, `congruence` or `prover`) and, when it is not proved, a typed `unknown_reason` and the `unlockers` that would settle it. `--tiers` also proves each extractable group (up to 25) and returns the groups proved first, then conditional ones ranked by their unlockers, then unknown and refuted, with a `tiers` summary. `consolidate` adds the same `tier`, `proved_by`, `unknown_reason` and `unlockers` to its result. See [proof routes, tiers and unlockers](refactor.md#proof-routes-tiers-and-unlockers).

`--near-duplicates` adds `near_duplicate_groups`: a shared superset model for each near-duplicate cluster that `duplicates` finds, with a thin caller per variant. A cluster's `kind` says how its variants differ (`extra_columns`, `extra_filters`, `extra_columns_and_filters`, `literal_parameters`, `conflicting_columns`, `distinct_rows`, `grouped_filters`, `unabsorbable_filters`, or `mixed` when the FROM source, joins, GROUP BY keys or other clauses differ), and `reason` says what stops it. The superset is planned again from the variants themselves (the cluster's suggested SQL is never used): it keeps the FROM clause and the filters every variant has, returns the union of their columns plus every column a variant's own filters read, and, when every variant has its own filter (`status = 'paid'` against `status = 'refunded'`), keeps their disjunction (`widened_filter`). Each caller is `SELECT <its columns> FROM <superset> WHERE <its own filters>`, and each is proved equal to its variant with the superset inlined. When two variants define one column name differently (`conflicting_columns`), the superset keeps each definition under a generated name (`label_1`, `label_2`) that no variant already uses, and each caller selects its own back under the original name. A group is `proven` only when every caller is proved and admitted, and only a proven group carries `shared_sql` and the callers' `sql`; any other group keeps its `status` (`proven_with_assumptions`, `unproven` or `unsupported`), a `reason_code` and a reason that names no SQL. A `proven_with_assumptions` or `unproven` group in which no caller differs also carries `candidate_shared_sql` and per caller `candidate_sql`, which are **not** proved safe, and `check_sql`: one row, `violations`, counting the rows the variant and the candidate do not return equally often (0 means they agree on the data it ran on). A definition that can raise a runtime error (arithmetic, a cast) is `proven_with_assumptions`, because the shared model computes it on rows where one caller alone did not. Variants that differ in DISTINCT, or are DISTINCT over different columns or filters (`distinct_rows`), share the rows before deduplication and each DISTINCT caller keeps its `DISTINCT`. Aggregated variants that differ in their filters or HAVING (`grouped_filters`, `literal_parameters`) share a model that groups by their keys and also by every column their own filters read. A caller whose filters fix each extra column to one value only filters; any other filters and combines the finer groups: SUM of SUM and of COUNT, MIN of MIN, MAX of MAX, `SAFE_DIVIDE` of a summed sum and count for AVG, `COALESCE(..., 0)` for a count in a variant without GROUP BY. HAVING moves to the callers. Combining with SUM rests on premises (the finer sums can overflow; a FLOAT64 sum or an AVG added again can differ in its last digits), and grouping by a column whose values may not compare exactly (a string without a known collation, an unknown type) rests on that too, so such groups are `proven_with_assumptions` or `unproven`. COUNT or SUM of DISTINCT values, STRING_AGG and ROLLUP cannot be combined again (`not_reaggregable`) unless every extra column is fixed. Windows, QUALIFY, ORDER BY or LIMIT, and nondeterministic variants are never planned. Without the flag the output is as before. Each absorbable cluster costs a proof per variant.

`--similarity` (0 to 1, default 0.7) sets how alike a variant must be to the one its cluster is built on. `--conditions` adds two lists to each caller that is not proven: `conditions`, the facts it would hold under, each with a query that counts the rows breaking it, and `unlockers`, what would settle it. It changes no status.

`--admit` lets a proof rest on assumptions, as it does for [`minimize` and `reduce`](#reduce-and-minimize-execution-admission): `universal` (runtime errors are not modeled), `data` (declared keys and `NOT NULL` columns) and `execution` (near duplicates only). It applies to the patch, the tiers and the near duplicates. A caller that rests on an assumption lists it in `assumptions`. The default admits none.

### `kumosql model-reuse [<query>] [<model>] [--query-file FILE] [--model-file FILE] [--schema FILE] [--unique-keys JSON] [--not-null JSON]`

Looks for a replacement of `query` that reads `model` (named `mv0`, or `--model-name`) and returns it only when the prover proves that it equals the query with the model's own SQL substituted for its name. Pass either inline SQL (or `-` for stdin on one side) or local UTF-8 SQL files with `--query-file` and `--model-file` (useful for large queries that would exceed OS command-line limits); file flags conflict with the positional SQL argument for that side, and errors never echo SQL text. Every candidate goes through that proof, so a shape the reader now accepts only widens what is proposed: a candidate the prover cannot prove stays `no_rewrite`, and a proof that rests on a declared key or on both queries succeeding is reported as `proven_not_admitted`, with its `assumptions`, unless the key is stated by an enabled assertion contract of `--contracts` (assumed to pass, see [refactor admission](#refactor-admission-assertions-assumed-to-pass)) or `--data authorize` / `--admit universal` admits it.

The reader accepts these shapes, in the query and in the model:

| Shape | How it is read |
| --- | --- |
| Non-recursive `WITH` | Each CTE that is a plain select-project-join (inner, cross and `LEFT` joins over base tables, a filter, no grouping, `DISTINCT`, window, `LIMIT` or subquery) is spliced into the select that reads it, once per reference, under fresh table aliases. Two references are two independent copies, which is what reading the CTE twice means. A CTE read on the nullable side of a `LEFT JOIN` must be one table read through plain columns, and its filter becomes part of the join's `ON`. Queries that differ only in how they use a CTE are read as the same block. |
| `LEFT JOIN` spine | A query and a model that join the same tables on the same keys (aliases and the order of an `=` do not matter) read as one spine. A lookup the query adds over the model is joined over the model on its own keys. A lookup the model carries and the query does not is dropped only when its `ON` pins every column of a key declared in `--unique-keys`: such a lookup matches at most one row, so it neither adds nor removes rows. The prover discharges that with the declared key and the declared types of the join columns, so `--schema` should give the types; without them the proof stays `unknown`. A lookup of a CTE or derived table needs no declared key when it has one row per joined key by construction (`GROUP BY` or `DISTINCT` over columns the `ON` pins with `=`, no `ROLLUP`, `CUBE` or `GROUPING SETS`); `--schema` must still give the key types. Such a proof merges derived tables, so it needs `--admit universal`. A lookup that is read by nothing and not proven unique gives an `unproven` member instead of `sql` (see below). An inner join written after a `LEFT JOIN` of the same chain is not read. |
| `QUALIFY` | A query's `QUALIFY` is carried onto the replacement, over the model's columns. A model's `QUALIFY` is used only for a query with the identical `QUALIFY` (same predicate, same window specification) over the identical rows. A deduplicating window must order by a declared unique key to be proven, as ties are otherwise broken arbitrarily. |
| Shared CTE | A CTE that cannot be spliced (it aggregates, deduplicates or unions) is read as one opaque relation when the query and the model each define one whose bodies the prover proves equivalent (output names may differ; columns align by position). A body with a volatile, order-dependent, approximate or sampling call, or a window or `LIMIT` whose order can tie, is never shared. The result adds the sharing assumption and the body proofs' assumptions, and the `strategy` ends in `+shared-cte`. |
| Rollup | A model grouped at a finer grain answers a coarser query when every aggregate is additive: `SUM` of `SUM`, `SUM` of `COUNT` or `COUNTIF` (`COALESCE(SUM(...), 0)` for a global total), `MIN` of `MIN`, `MAX` of `MAX`. `AVG`, `COUNT(DISTINCT)` of a non-key, `STDDEV` and `MEDIAN` are never rolled up. The rollup is proven like every other candidate. |

What is still refused says why in `reason_code`, a stable code next to the `reason` text (the text names no SQL). The status is `unsupported` when the query or model was not read and `no_rewrite` when both were read and the model cannot answer.

| `reason_code` | Meaning |
| --- | --- |
| `recursive_cte` | `WITH RECURSIVE` |
| `cte_not_inlinable` | A CTE that aggregates, deduplicates, uses a window, a set operation, `LIMIT`, a derived table or its own `WITH`, or that is `LEFT JOIN`ed other than as one table through plain columns, and that no CTE of the other side was proven equivalent to (the reason then says so) |
| `cte_nondeterministic` | A CTE that calls a nondeterministic function and is read more than once |
| `left_join_not_unique` | The model carries a lookup the query lacks, on a key not declared unique |
| `left_join_unmatched` | The model filters, groups or deduplicates on a lookup the query does not read |
| `left_join_over_aggregate` | The query adds a lookup the aggregating model lacks |
| `left_join_order` | An inner join after a `LEFT JOIN` in one chain |
| `unsupported_join` | `RIGHT`, `FULL` or `NATURAL` join, or a `LEFT JOIN` without `ON` |
| `using_join` | A `USING` join |
| `qualify_differs` | Different `QUALIFY` predicates or window specifications |
| `qualify_missing_in_query` | The model has a `QUALIFY` the query lacks |
| `qualify_filter_conflict` | The query filters or joins rows the model's `QUALIFY` already chose among |
| `qualify_over_aggregate` | `QUALIFY` together with `GROUP BY` or an aggregate |
| `limit_or_offset`, `unsupported_query_form`, `derived_table`, `star_projection`, `unsupported_grouping`, `unsupported_expression`, `named_window` | Other shapes the reader does not accept |
| `parse_error`, `not_a_query`, `name_clash`, `unresolved_column` | Input problems |

The field is absent when a candidate was simply not proven. The output is deterministic, the command makes no connection, and `kumosql view-candidates` mines the inner-join part of queries that also `LEFT JOIN`, so a workload that shares a spine yields a view over its inner join. See [proof admission](project-proof-admission.md) for the default policy.

**Replacements you may not apply.** Every `proven_not_admitted` result carries an `unproven` member: the candidate `sql`, its `inlined_sql`, the `premise` it lacks and, in `missing`, each refused premise with the `--admit` category that grants it (`admit: null` when none does, as for the order of an `ORDER BY`), and `checks`, a read-only query whose `violations` counts the rows the query and the replacement do not return equally often. `sql` stays `null`. When the model `LEFT JOIN`s a table, CTE or derived table that the query does not read, and nothing establishes that it matches each row at most once, the replacement is still printed under `unproven`: its `sql`, the `premise` it rests on, its other `assumptions`, `not_admitted` when the rest needs more flags, and `checks`. Each check returns a `violations` count of the rows the lookups add to the model, and zero means they add none on the current data. The top-level `status` is not `rewritten` and `sql` stays `null`, so nothing applies it for you. An `INNER JOIN`, or a model that filters or groups on the joined columns, gives no `unproven` member.

### Incremental: which sources change

`kumosql incremental` runs each incremental model on small made-up tables, changes the sources between runs and compares the result with a full refresh. By default every source may change. `--changing-table TABLE` (repeatable) names the only ones that do, so a join to a dimension that never changes can be `safe`. `--schema FILE` gives the made-up tables the columns and types of the real ones; without it they are read from the query.

The made-up rows are only as good as what is known about the sources. State what the names do not show, and the search leaves out the rows that cannot occur:

- `--assume-grain TABLE=COL[,COL]`: these columns identify a row of the source. Without it, a column named `id` is taken as the key.
- `--event-time TABLE=COL`: the time column that new rows move forward. Without it, a `TIMESTAMP` named `ts` or `*_at` is taken.
- `--ignore-column COLUMN`: an output column that may differ from a full refresh, such as a load time.

Each can be given more than once. `assumptions` lists what you stated: nothing checks it, and the verdicts rest on it.

`--seeds N` sets how many random sequences are tried (default 20) and `--batches N` how many changes each has (default 4). The search stops after 30 seconds for each model and kind of change; `--timeout-seconds N` (at most 3600) changes that. A search cut short has the outcome `timeout`, and its `detail` says how many of the sequences were tried.

```sh
kumosql incremental . --changing-table raw.orders --schema schema.sql
kumosql incremental . --assume-grain raw.orders=order_no --event-time raw.orders=changed_on --ignore-column loaded_at
```

### `kumosql infer-schema <project-dir> [--schema FILE]`

Reads a Dataform project (or a folder of SQL) and, for every table the models read that no model writes and no schema lists, derives the columns the project reads from it (select lists, filters, joins, grouping). Each source carries `column_source: "inferred_from_usage"`, `complete: false`, a `confidence` (`high` when every reading names its columns and every column resolved, `low` when a `*` or an unresolved column makes the list partial), the models that read it, and `existence_check_sql`: a read-only query over the dataset's `INFORMATION_SCHEMA.COLUMNS` that returns the expected columns the table lacks (an empty result means all exist). Run it yourself, where you choose; the command runs nothing and contacts no warehouse. `inferred_schema` repeats the lists in the `--schema` shape, marked `inferred_from_usage`, so a later run reads them back as partial. `--schema` names tables already known (a declaration or a snapshot); they are not inferred. See [column lists](pipeline-analysis.md#column-lists-from-a-snapshot-or-from-usage).

### `kumosql capabilities`

Prints one `kumosql/capabilities/v1` document that lists what this binary has, so scripts need not parse `--help`:

- `features`: the optional Cargo features compiled in (`lsp`).
- `commands`: every command that prints a report, with its `invocation`, `schema` id and `schema_version`, the `kumosql_api` function (`api_function`) and library module that run it, and the `inputs` it accepts (ids described in `input_formats`).
- `other_commands`: `schema`, `mcp serve`, and `lsp` with `available` set from the build.

The list is generated from the registry the commands are built from, and `docs/command-map.md` repeats it in a table that a test keeps equal, so neither can drift. The document is stable across patch releases: a patch release never removes or renames a command, an input format id or a field, and for one feature set only `kumosql_version` differs between releases. `kumosql schema capabilities` prints its schema.

### `kumosql schema <command>`

Prints the JSON Schema for the named command or `error` exactly as shipped. The `lineage` schema covers both inline SQL and compiled graph reports.

## Schema versioning

- **Additive changes keep `v1`.** A new field, a new enum value, or a new kind of `unknown` entry keeps the `schema` value. The shipped v1 schema is updated in the same release. Schemas mark closed objects with `additionalProperties: false`, so validate each document against the schema of the binary that wrote it (`kumosql schema <command>`).
- **Breaking changes move to `v2`.** Removing or renaming a field, or changing its type or meaning, bumps the version (for example, to `kumosql/actions/v2`). The new schema ships next to the old one, and the v1 schema stays in `schemas/v1` and in this guide.

## Use the commands from Rust

Each command is a library function in the `kumosql_cli` crate that returns a typed envelope. Other front ends, such as language bindings, can therefore run exactly the same code:

```rust
use std::path::Path;

fn main() -> Result<(), kumosql_cli::CliError> {
    let doc = kumosql_cli::actions(Path::new("my_dataform_project"), None)?;
    print!("{}", kumosql_cli::render(&doc, false));
    Ok(())
}
```

`kumosql_api::run(&Request, pretty)` returns the exact stdout, stderr, and exit status the binary would produce. The [Python bindings](python.md) call it, so their dicts equal these documents. The underlying analyses are also available directly as library functions: `kumosql::pipeline::actions::load_actions`, `malloy_model::{read_malloy_dir, resolve_fields}`, `transforms::transform_summary`, `kumosql::analysis::malloy_serving::check_serving_path`, `value_containment::check_containment_file`, and `kumosql_pipeline::to_sqlx::convert`. The CLI re-exports this API. `kumosql_api::to_sqlx(&SqlInput::File(path))` or `to_sqlx(&SqlInput::Text(sql))` returns the `to-sqlx` document.
