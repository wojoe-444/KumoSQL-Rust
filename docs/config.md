# Project config: `kumosql.yaml`

A `kumosql.yaml` at the repository root holds the settings a project passes to every run, so
commands need no arguments and every user and CI job gets the same results.

```yaml
project_dir: .
ignore: [docs/site, "legacy_*"]
compiled: build/compiled.json
schema: semantic/schema_snapshot.json
usage: [exports/bi_workbooks.json, exports/job_history.json]
generated_marker: "-- Generated from"
tag_groups: { reporting: [TAG_A, TAG_B] }
protected: { schemas: ["reporting_*", "*_published"], names: ["fct_*"] }
score_weights: { complexity: 1, duplication: 1, depth: 1 }
suppressions: docs/untangle_suppressions.yaml
known_differences: docs/known_differences.yaml
documented_keys: [docs/tables]
metrics: { abbreviations: { rev: revenue }, candidate_threshold: 0.45, split_threshold: 0.6, acknowledgement_max_age_days: 180 }
conventions: docs/model_conventions.yaml
cost_rates: { slot_ms_per_gb: 1500, usd_per_tb: 6.25, usd_per_slot_hour: 0.04 }
generated_header_lines: 60
cache: true
existing_cubes: { schemas: ["agg_*"], names: ["fct_*"], tags: [shared_cube] }
schedules: { DAILY: "06:00", NIGHTLY: "30 2 * * *" }
semantic: { models: semantic/models, output_specs: [semantic/specs], contracts: [semantic/contracts], catalog: semantic/catalog, logical_tables: [semantic/sources], ignore: ["comparison/**"] }
stand_ins: [contracts/stand_ins]
```

Every key is optional. An empty file is valid.

## Finding the file

- `kumosql` looks for `kumosql.yaml` in the current folder, then in each parent up to and including
  the first folder that holds `.git`. With no `.git` above, only the current folder is searched.
- `--config FILE` reads that file instead. `--no-config` ignores any file.
- Paths in the file are relative to the folder of the file, not to where the command runs.
- The file is read from disk only: no network access is involved. Nothing is written, unless the file sets `cache: true` (see the `cache` key below).

## Precedence

A flag or argument on the command line beats the file, and the file beats the built-in default
(no value). A flag replaces the whole value: `--usage x.csv` replaces the file's whole `usage` list.

An invalid `ignore` glob is an input error that names the key. An unknown key is an input error (exit status 2, `kumosql/error/v1`) that names the key, for
example ``the config file kumosql.yaml is not valid: unknown key `project_dri` ``. The same goes for
a value of the wrong type or a negative or non-finite `score_weights` entry. A broken file stops
every command except `schema`, `--help` and `--version`; `--no-config` skips it.

## Keys and who reads them

| Key | Type | Read by |
| --- | --- | --- |
| `project_dir` | path | the `PROJECT_DIR` argument of every command whose last required argument it is (`actions`, `transforms`, `facts`, `untangle`, and the parity and refactor commands that take one project folder). Commands with another required argument after it, or where the folder is an alternative to another input, still need it on the command line. It is also the project of `mcp serve`. |
| `ignore` | list of globs | the project scan of every command that loads a Dataform project: folders left out on top of `node_modules` and hidden folders (see [Repository roots](cli.md#repository-roots-and-project-discovery)). Globs are relative to the project folder the command is given. |
| `malloy_ignore` | list of globs | `malloy`, `malloy resolve`, `check-malloy`, and `--malloy` of `metric-candidates` and `metrics consistency`: `.malloy` paths excluded during directory discovery (for example `["comparison/**", "scratch/*.malloy"]`). Globs with `/` match relative POSIX paths (and directory prefixes); globs without `/` match any path segment. Omitted from `kumosql config` when empty. |
| `semantic` | `{models: path, output_specs: [paths], contracts: [paths], catalog: path, logical_tables: [paths], ignore: [globs]}` | Optional semantic layer paths: Malloy models directory, output-spec paths/directories, FD and stand-in contract files/directories, semantic catalog file/directory (`kumosql/catalog/v1`), logical table mapping files/directories (`{source, table}` docs or name-to-table mappings), and Malloy ignore globs merged with top-level `malloy_ignore`. Read by `malloy`, `check-malloy`, `serve`, `cube-plan`, `reduce`, `verify`, `apply-plan`, `plan-refactor`, `report-map`, and the semantic MCP tools of `mcp call` and `mcp serve` (see [semantic paths](#semantic-paths)). `kumosql config` prints the key only when the file sets it. |
| `schema` | path | `--schema` of `actions`, `transforms`, `untangle`, `facts`, `serve`, `rewrite`, `optimize`, `types`, `check`, `report-map`, `mcp call` and `mcp serve` |
| `usage` | list of paths | `--usage` of `untangle` (the exports are read as one table), `reduce` (every table an export names stays), `verify`, `apply-plan`, `plan-refactor` (every table an export names is a keep root, enough without `--keep`), `consolidate` (a folded table an export names is refused unless `--allow-delete` names it), `change-report`, `ci-check` and `impact` (the consumers a change reaches are listed), `metric-candidates` and `metrics consistency` (a reader that names a metric's column counts among its readers); every export is read in the [consumer usage format](external-consumers.md) |
| `compiled` | path | `--compiled` of `actions`, `transforms`, `untangle`, `reduce`, `shared-models`, `overlap`, `rollups`, `consolidate`, `prove-models`, `view-candidates`, `repeated-work`, `advisor`, `table-profile`, `duplicate-drift`, `metric-candidates`, `metric-diff`, `incremental`, `find-expression`, `definition-conflicts`, `policy-tags`, `boundary`, `shared-logic`, `filter-pushdown`, `report-map`, `table-usage`, `workload`, `model-costs`, `measured-savings`, `fd-contracts`, `stand-ins`, `semantic-coverage`, `facts`, `facts-propagate`, `assertions`, `pipeline-graph`, `impact`, `schema-change`, `project-checks`, `column-docs`, `coverage`, `infer-schema`, `duplicates`, `metric-definition`, `metric-proof`, `metrics consistency`, `metrics acknowledge`, `job-lineage-compare`, `warehouse-lineage`, `fingerprint-sql`, `check-malloy`, `serve`, `to-sqlx`, `cube-plan`, `equivalence suggest`, `types`, `check`, `snapshot-check`, `mcp call`, `mcp serve`, `change-report` and `ci-check` (their head project), when the flag is absent: the flag wins. Also `lineage`, with `--project` or when it gets neither a query nor `--compiled-graph` (pass `-` to read a query from stdin) |
| `generated_marker` | string | the project scan of every command that loads a Dataform project, and `reduce` ([generated files](#generated-files)) |
| `tag_groups` | map of name to tags | `untangle --group-by tag-group`: one group per name; a model is in the group when it has any of its tags (compared case-insensitively). Without `--group-by tag-group` it is not used. |
| `protected` | `{schemas: [globs], names: [globs]}` | `reduce`, `verify`, `apply-plan`, `plan-refactor`, and `change-report` `--protect-schema` and `--protect-name` (for `change-report`, the protected outputs of `--fail-on behavior_change`, see [CI gates](baseline-gates.md)), when the flags are absent: an action whose schema or name matches a glob (case-insensitive, `*` and `?`) is a keep root and is never deleted or folded away (enough without `--keep`). A flag replaces the whole list. |
| `score_weights` | map of axis to number | `untangle`: a multiplier per score axis, `complexity`, `duplication`, `depth`, `wrappers`, `filter_drift` or `orphans` (default 1 for an axis not listed). The weighted axis totals add up to `total_score`; an unknown axis name, a negative or a non-finite weight is an input error. `reduce --score-weight`: the weights of `complexity`, `duplication` and `depth` of its objective and move ranking (see [axes, ranking and refusal](cli.md#reduce-axes-ranking-and-refusal)). |
| `suppressions` | path | `untangle --suppressions`, when the flag is absent: the flag wins. A local YAML or JSON file of finding suppressions (see [Untangle](cli.md#untangle-groups-axes-and-noise-control)). |
| `known_differences` | path | `--known-differences` of `semantic-parity`, `reconcile-sql` and `reconcile` (see [known differences](known-differences.md)); the flag wins |
| `documented_keys` | list of paths | `assertions --documented-keys`, when the flag is absent: the flag replaces the whole list. Each path is a Markdown file (YAML front matter), a YAML file or a folder of them, read for a `keys` mapping of table names to key columns (see [assertion audit](assertion-audit.md#documented-keys)). Nothing is written. |
| `metrics` | `{abbreviations: {word: expansion}, candidate_threshold: 0..1, split_threshold: 0..1, acknowledgement_max_age_days: integer}` | `metric-candidates` (`--abbreviation`, `--candidate-threshold`, `--split-threshold`; see [candidate discovery](metric-consistency.md#candidate-discovery)) and `metrics consistency`, which also reads `acknowledgement_max_age_days` (`--max-age-days`; an acknowledgement older than that is stale and no longer suppresses, see [acknowledging a known difference](metric-consistency.md#acknowledging-a-known-difference)). `change-report` compares metrics with the same abbreviations and thresholds. An abbreviation is one word that expands to words; `split_threshold` is not below `candidate_threshold`. |
| `conventions` | path | `shared-models --conventions` and `plan-refactor --conventions`, when the flag is absent: the flag wins. A local YAML file of rules a new model must follow (see [convention file](refactor.md#convention-file)). |
| `cost_rates` | `{slot_ms_per_gb, usd_per_tb, usd_per_slot_hour}`, each a number not below 0 | `--slot-ms-per-gb`, `--usd-per-tb` and `--usd-per-slot-hour` of `change-report`, `ci-check`, `untangle` and `cube-plan`; a flag wins rate by rate. With a rate set, those commands add cost fields even without `--stats`: each names the statistics it is missing (see [cost estimates](cost-estimates.md)). `advisor`, `model-costs` and `repeated-work --jobs` report money with the rate of their `--compute` and pass over a rate of 0. `kumosql config` prints the key only when the file sets it. |
| `cache` | boolean | the [analysis cache](analysis-cache.md) of every command that loads a project: `true` is `--cache` (the folder is `--cache-dir`, else the per-user default, never inside the project). `--no-cache` wins. Off when absent. A run with the cache on writes files in the cache folder. `kumosql config` prints the key only when the file sets it. For `mcp serve` it saves the server's [project index](mcp-server.md#files-it-reads-and-writes) instead. |
| `generated_header_lines` | integer, 1 to 1000 | how many lines at the top of a file are searched for the generated-file marker, not counting a leading `config { ... }` block (default 40; see [generated files](#generated-files)). `kumosql config` prints the key only when the file sets it. |
| `existing_cubes` | `{schemas: [globs], names: [globs], tags: [tags]}`, at least one non-empty | `cube-plan --existing-schema`, `--existing-name` and `--existing-tag` (also of `plan-refactor`), when the flags are absent: the models of the project whose schema or name matches a glob (case-insensitive, `*` and `?`) or that carry a tag are the existing cubes the plan starts from, and the plan reports itself as reuse, extend and new (see [existing cubes](cube-plan.md#existing-cubes-as-the-baseline)). `project_dir` also fills `--project` of `cube-plan` when this key is set. A flag replaces the whole list. `kumosql config` prints the key only when the file sets it. |
| `schedules` | map of tag to "HH:MM" or a daily cron expression `M H * * *` | `cube-plan --emit-sqlx --schedule TAG=WHEN` and `plan-refactor --schedule`, when the flag is absent: when the models with each tag run. A cube is built before its earliest consumer: it is tagged with the schedule tag of the reader that needs it first, and `sqlx.build_order` lists the cubes by dependency and then by that time (see [writing the plan as SQLX](cube-plan.md#writing-the-plan-as-sqlx)). The minute and hour may be numbers or comma lists (the earliest firing counts); anything else is reported and not used. A flag replaces the whole map. `kumosql config` prints the key only when the file sets it. |
| `max_axis_worsening` | number, not below 0 | `reduce --max-axis-worsening`, when the flag is absent: the most a move may worsen one of `complexity`, `duplication` and `depth` (weighted by `score_weights`) while improving another; a move beyond it is refused and listed in `move_ranking.refused`. `--allow-worsening` turns the refusal off. Absent: no move is refused for its axes. |
| `max_sql_bytes` | whole number from 1 to 67108864 | `--max-sql-bytes` of `minimize`, `reduce`, `apply-plan` and `plan-refactor`, when the flag is absent: the most bytes of SQL one table may reach in the rewrite search (default 200000). A loose value lets a search try moves that first grow a query, at the cost of larger prover inputs; a tight one rejects those moves as `sql_too_large`. The output reports the value in effect as `max_sql_bytes`, and a saved `--resume` state of another value is refused. `kumosql config` prints the key only when the file sets it. |
| `stand_ins` | list of paths | `--stand-ins` of `reduce`, `verify`, `apply-plan` and `plan-refactor`, and `--contracts` of `stand-ins`, when the flag is absent: `kumosql/stand-in/v1` contract files, header-less equivalence files or folders (a folder's other files are skipped). Stand-in contracts among `semantic.contracts` are read as well. A contract rewrites readers only with `--admit data` (see [stand-in contracts](cli.md#reduce-verify-and-apply-plan-stand-in-contracts)). A flag replaces the whole list. `kumosql config` prints the key only when the file sets it. |

| `refactor_admission` | `active_assertions` or `strict` | `reduce`, `verify`, `apply-plan`, `consolidate`, `model-reuse` and `prove-models`: `active_assertions` (the default) lets a proof rest on a declared key or NOT NULL column that an enabled, retained assertion states, assumed to pass, and reports it as conditional; `strict` accepts only unconditional proofs, as `--strict-admission` does. `--assume-assertions` wins over `strict`. See [refactor admission](cli.md#refactor-admission-assertions-assumed-to-pass). `kumosql config` prints the key only when the file sets it. |
| `functions` | list of paths | `--functions` of every command that loads a project, when the flag is absent: the flag replaces the whole list. Each path is a `.sql` file or folder with `CREATE FUNCTION` statements, or an `INFORMATION_SCHEMA.ROUTINES` export (see [functions defined outside the project](cli.md#functions-defined-outside-the-project)). `kumosql config` prints the key only when the file sets it. |
| `views` | list of paths | `--views` of the commands that have it, when the flag is absent: the flag replaces the whole list. Each path is a `.sql` file or folder with `CREATE VIEW` statements, or an `INFORMATION_SCHEMA.VIEWS` export (see [views defined outside the project](cli.md#views-defined-outside-the-project)). `kumosql config` prints the key only when the file sets it. |

`--abbreviation` replaces the file's whole `metrics.abbreviations` map, as every flag replaces the whole value.

## Semantic paths

The `semantic:` key names the semantic layer once, for every command that reads it. One
resolver, `kumosql_api::resolve_semantic`, combines it with the command's own arguments: an
argument or request field beats the file, the file beats nothing, and a list argument replaces the
file's whole list. Paths in the file are relative to the folder of the file.

| Command | Reads | Used when |
| --- | --- | --- |
| `malloy` | `semantic.models` | `MODELS_DIR`, `--text` and `--stdin` are all absent. |
| `check-malloy` | `semantic.models` | `PATH` is absent. `--models-root` defaults to `semantic.models` when it encloses `PATH`. |
| `serve` | `semantic.models` | `--models-root` defaults to it when it encloses `RUN_FILE`. |
| `report-map` | `semantic.models` | `--models` is absent. |
| `cube-plan` | `semantic.output_specs`, `semantic.models` | `--outputs` and `--model` default to them. Without `REQUEST` and `--outputs`, configured output specs make the command plan them (project-driven mode); otherwise it reads a request. |
| `reduce`, `verify`, `apply-plan`, `plan-refactor` | `semantic.logical_tables` | Resolves contract `stand_in` and `canonical` names written as semantic source names when `--logical-tables` is absent (the flag replaces the whole list). |
| `fd-contracts` | `semantic.contracts`, `semantic.logical_tables` | `--contracts` or `--logical-tables` is absent. |
| `stand-ins` | `semantic.contracts`, `semantic.logical_tables` | `--contracts` or `--logical-tables` is absent. Contracts of the `stand_ins` key are read too. |
| `semantic-coverage` | `semantic.models`, `semantic.output_specs`, `semantic.catalog` | `--models`, `--output-specs` or `--catalog` is absent. |
| `mcp call` | every `semantic` path | `check_fd_contracts` and `check_stand_ins` read `semantic.contracts` and `semantic.logical_tables`, `semantic_coverage` reads `semantic.models`, `semantic.output_specs` and `semantic.catalog`, and `cube_plan` reads `semantic.output_specs` and `semantic.models`, each when the call names no input of its own (see [the MCP guide](mcp-server.md#semantic-tools-and-kumosqlyaml)). |
| all of the above | `semantic.ignore` | Merged after `malloy_ignore`: `.malloy` files left out of every models folder. |

`malloy resolve` still takes its models folder as an argument. `metrics` reads no semantic-layer
input. A configured path that does not exist is an error of the command that reads it, never of
the others.

`cube-plan` without `REQUEST` never waits on an interactive terminal: with configured output specs
it plans them, and otherwise it stops with a usage error when standard input is a terminal or when
`--project`, `--existing-*` or `--emit-sqlx` is given on the command line. Pass `-` to read a
request from standard input explicitly.

## Generated files

Some projects generate SQLX from specs and mark each generated file with a header comment. `generated_marker` says what that comment looks like. Without the key the marker is `-- Generated from {spec}. Do not edit.`.

The marker is a literal prefix, never a regular expression. It is matched case-insensitively at the start of a line in the header of each `.sqlx` or `.sql` file, ignoring leading whitespace. The header is the first 40 lines, or `generated_header_lines` lines (1 to 1000). A leading `config { ... }` block is skipped and its lines do not count, so a marker after a long config block is found; braces in strings and comments do not end the block, a block that is not closed within 2000 lines or 128 KiB is read as ordinary lines, and nothing past the header is searched. A marker is at most 256 bytes (a longer one is an input error) and a line over 1024 bytes never matches.

- With a `{spec}` placeholder, the text where it stands is the spec path, up to whatever the marker has after the placeholder: `// built by gen from {spec} (do not edit)` reads `specs/a.yaml` from `// built by gen from specs/a.yaml (do not edit)`.
- Without a placeholder, the first word after the marker is the spec path: `-- Generated from` reads the same spec from `-- Generated from specs/a.yaml (generator 3)`.
- An empty marker (`generated_marker: ""`) turns detection off.

The spec path is normalized relative to the project root (forward slashes, no `.` or `..` segments). It is only recorded: kumosql never opens a spec, and a marker never makes it read a file outside the project. A spec that is absolute, a URL, or climbs out of the project with `..` is reported as `spec_outside_project` and its path is not repeated in the output.

What the marker changes:

- `kumosql untangle` treats a model defined in a generated file as generated: its score is weighed with the generated multiplier and it counts as a generated copy among duplicates, the same as a model matched by `--generated-tag` or `--generated-path`.
- `kumosql actions` lists each generated file with its spec, its action key and the typed reasons it is not a live, configured action (see [the CLI guide](cli.md#generated-files)).
- `kumosql reduce` leaves a generated file as written and `kumosql consolidate` refuses one, unless `--include-generated` is given. `reduce` also lists every generated file in `generated`, with whether the patch edits it, and attributes its findings to the spec.
- Commands that only report (for example `duplicates` or `shared-models`) do not change.

## The `config` member of every document

When a file was used, every document gets a `config` member right after `kumosql_version`:

```json
{"schema":"kumosql/untangle/v1","kumosql_version":"0.4.4","config":{"path":"kumosql.yaml","sha256":"..."},...}
```

- `path` is the file's name when it was found by discovery, or the relative path given to
  `--config` (an absolute `--config` path records the file name only). Documents never hold an
  absolute path.
- `sha256` is the SHA-256 of the file's text with `\r\n` read as `\n`, so a Windows and a Linux
  checkout of the same file give the same hash.
- Without a config file the member is absent and the output is byte-for-byte what it was before
  config files existed. Error documents and `kumosql schema` output never carry it.

## `kumosql config [--explain] [PROJECT_DIR] [--schema FILE] [--usage FILE]... [--compiled FILE]`

Prints the resolved settings as a `kumosql/config/v1` document (`kumosql schema config`).
`settings` holds every key; a key nothing set is `null` (or an empty list or map). Values from
the file are shown as written (relative to the file's folder); values given as flags are shown as
given.

With `--explain`, `origins` names where each key's value came from: `file`, `flag` or `default`.

```console
$ kumosql config --explain --schema other.json
{"schema":"kumosql/config/v1","kumosql_version":"0.4.4","config":{...},"settings":{...},
 "origins":{"compiled":"default","generated_marker":"default","known_differences":"default",
 "project_dir":"file","protected":"default","schema":"flag","score_weights":"file",
 "suppressions":"default","tag_groups":"default","usage":"default","ignore":"default"}}
```

## From Rust

`kumosql_api::ProjectConfig` is the typed settings struct, `LoadedConfig::discover` and
`LoadedConfig::load_file` read a file, `resolve` combines file and flags, `resolve_semantic`
(and `LoadedConfig::semantic_paths`) gives the `semantic:` paths with overrides applied,
`RunOptions::from_config` carries a file's run settings to `run_with_options`, and
`Request::Config` runs `kumosql config`. `attach_config_ref` adds the `config` member to a printed
document. New keys are added once, to `ProjectConfig` (see the module notes in
`crates/kumosql-api/src/config.rs`).
