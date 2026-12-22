# The MCP server

`kumosql mcp serve` gives an agent bounded answers about SQL and a Dataform project over the [Model Context Protocol](https://modelcontextprotocol.io). It checks, compares, cleans, rewrites and formats queries, traces where a column comes from, and lists what depends on a table. The same server is a library for applications that own the streams.

## Start the server

```sh
kumosql mcp serve dataform --schema schema.sql
```

Most clients take the command in a configuration file:

```json
{
  "mcpServers": {
    "kumosql": {
      "command": "kumosql",
      "args": ["mcp", "serve", "/path/to/repository/dataform"]
    }
  }
}
```

`PROJECT` is a Dataform project folder, a folder of `.sql` files, or the JSON of `dataform compile --json`. Without one, the server uses `project_dir` of `kumosql.yaml`, and without that it answers questions about inline SQL and serves the saved data profiles. `initialize` is answered at once while the project is analysed in the background; a question asked too early gets `index warming` with a time to ask again. After an edit the project is loaded again. The server ends when its input closes.

| Flag | What it adds |
| --- | --- |
| `--compiled FILE` | The compiled graph of the `PROJECT` folder, as for the [project commands](cli.md#compiled-dataform-input) |
| `--schema FILE` | Schemas of tables the project only reads |
| `--schema-snapshot FILE` | The deployed columns (an `INFORMATION_SCHEMA.COLUMNS` export) for `deployed_status` and `check_query` |
| `--assume-grain TABLE=COL[,COL]` | Columns to assume identify a row; repeatable |
| `--column-attributes FILE`, `--docs DIR` | Column descriptions, time zones, units and scales (`{"orders.created_at": {"timezone": "UTC"}}`), and Markdown docs kept outside the project |
| `--malloy DIR` | Malloy models for `find_existing` and `check_malloy`; repeatable |
| `--boundary FILE` | Producers and consumers outside the project |
| `--job-sql PATH` | Scheduled job SQL or a job-history export, loaded as models; repeatable |
| `--functions PATH`, `--views PATH` | [Functions](cli.md#functions-defined-outside-the-project) and [views](cli.md#views-defined-outside-the-project) that the project does not define; repeatable |
| `--asset-index FILE`, `--principals show\|redact\|hide` | A saved asset index ([`kumosql asset-index add`](cli.md#the-asset-index-and-renames) makes one) for `writers`, `readers`, `freshness`, `owner`, `where_defined` and `references`, and how it shows people (default `redact`) |
| `--contracts FILE`, `--contracts-policy POLICY` | A [contract manifest](contracts.md) or a saved `facts` report whose facts `compare_queries` may rest a proof on, and the policy that admits them (default `contractual`) |
| `--rules PATH`, `--reconcile-results PATH` | Known-difference rules and saved results for `rules_list` and `reconcile_summary`; repeatable |
| `--data-dir DIR`, `--profiles DIR` | The KumoSQL data folder and the folder of saved data profiles |
| `--profiles-only` | Only the saved data profiles, as resources, with no tools |

[`kumosql mcp call`](cli.md#discover-and-call-local-mcp-tools) asks one question without a server and takes the same input flags, except `--profiles-only`.

`ignore`, `generated_marker`, `schema`, `compiled` and `semantic` of `kumosql.yaml` apply as they do to other commands. Bad input stops the server before it starts, with one line on stderr and exit status 2: stdout carries only protocol messages.

### Files it reads and writes

The server makes no network connection. A call that asks for BigQuery (`dry_run=true`, `project=...`, `run=true`) is answered with what was not checked. It reads the project, the files named by its flags, and the data folder (`KUMOSQL_HOME`, else the platform's): saved profiles, the [crosswalk](cli.md#kumosql-equivalence-listaddremovesuggest) and the saved catalog. A tool can also read a data file that a call names inside the project folder, and `profile_table` and `join_profile` with `duckdb=...` start the local DuckDB program (`KUMOSQL_DUCKDB_CLI`, else `duckdb` on `PATH`) on a database inside the project folder.

It never writes inside the project. With `--cache`, `--cache-dir DIR` or `cache: true` it saves the analysed project in `mcp-cache` of the data folder (or `DIR`) and replays it at the next start; the file holds SQL text and column names. An unexpected failure adds a redacted line to `ui.log` in the data folder. Nothing else is written.

## Embed the protocol

Enable the optional `mcp` Cargo feature.

```sh
cargo add kumosql@0.3 --features mcp
```

### Start with inline SQL or SQLX

The default session needs no project folder, schema snapshot, repository or index. Send a JSON-RPC request directly or call `serve` with your own streams.

```rust
use kumosql::mcp::{Server, Session};

let server = Server::new(Session::new(Default::default(), Default::default()));
let reply = server.handle_line(
    r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"check_query","arguments":{"sql":"SELECT 1 AS n"}}}"#,
).unwrap();
```

| Tool | Example arguments |
| --- | --- |
| `check_query` | `{"sql":"config { type: 'view' }\nSELECT id FROM ${ref('orders')}"}` |
| `compare_queries` | `{"left":"SELECT id FROM orders WHERE TRUE","right":"SELECT id FROM orders"}` |
| `clean_query` | `{"sql":"SELECT id FROM orders WHERE 1 = 1"}` |
| `rewrite_query` | `{"sql":"SELECT id FROM orders WHERE 1 = 1","rules":["remove_trivial_predicates"]}` (optional `facts`: the JSON of `rewrite --facts`) |
| [`fix_query`](sqlfluff-fixes.md) | `{"sql":"SELECT a.id FROM a JOIN b ON b.id = a.id","rules":["AM05","ST09"]}` |
| `format_query` | `{"sql":"select id,x from orders where id>1"}` |
| `convert_to_sqlx` | `{"sql":"CREATE OR REPLACE TABLE analytics.t AS SELECT 1 AS n"}` |

Checks and comparisons cover the query body only. SQLX blocks, including pre- and post-operations, are excluded. Without a project, literal `ref` and `resolve` calls use the supplied table or dataset and table names. Set `self_table` for `${self()}`. Unknown columns and keys limit the available checks. No JavaScript runs. Supply compiled SQL for dynamic expressions.

For `compare_queries`, `same_tie_breaking` defaults to `false`. Setting it to `true` assumes both queries break ordering ties the same way. The answer lists this under `assumptions`. It does not establish a unique ordering.

Cleanup and rewriting offer changes only after verification. Omit `rules` to use the cleanup defaults. Formatting checks the layout on SQL with literal references masked, then restores those references. These tools preserve SQLX blocks and never write files. Short results appear in `cleaned_sql`, `rewritten_sql` or `formatted_sql`. Use `offset` to page through a longer diff and `max_bytes` to increase the response limit.

`convert_to_sqlx` converts a workbook, a scheduled job's script or ordered DDL and DML into Dataform SQLX with `kumosql_pipeline::to_sqlx::convert`, the same conversion as `kumosql to-sqlx`. It runs locally, executes no SQL and writes no files. Each proposed file appears in `files` with its project-relative `path`, its size in `bytes` and its `contents`, and `warnings` lists what the conversion could not carry over exactly. Review the warnings before writing the files yourself. A file is never shortened: use `offset` or `max_bytes` to get files left off a page. A file too large for any answer comes with its size and no `contents`. When the conversion fails, the answer has `verdict: "cannot_convert"`, the reason under `unknown`, and no files.

`report_map` takes a `report` model of the loaded project and answers as [`kumosql report-map`](report-map.md) does: a label and ranked fields per column, the draft `.malloy` file, the result of compiling it and the next steps. The compiled SQL and the comparison query are left out unless `include_sql` is true; ask for them with `max_bytes` 20000. It runs no query and writes no file.

`metric_consistency` takes a `table` and a `column` of the loaded project and answers with the cluster of look-alike metrics the column belongs to: its members and readers, the suggested canonical member and the rule that chose it, the ranking inputs, and the differences of every other member against the canonical one. Differences a crosswalk `differs` entry acknowledges are marked `acknowledged` with their explanation; a stale entry is flagged and does not suppress (see [report, acknowledgements and CI](metric-consistency.md#report-acknowledgements-and-ci)). A column that is in no cluster gets an answer that says so; an unknown table or column is an error. The answer is bounded by `max_bytes` like every tool: `pairs_shown` and `more` say what was left out. It reads the project and the saved crosswalk and runs no query.

## Bounded answers

Every tool answers within a hard size bound, enforced in one place for all of them. The bound is `max_bytes`: 2,000 bytes by default, from 1,000 to 20,000. `tools/list` states it in each tool's description and in `_meta["kumosql/response_bytes"]` (`default`, `min`, `max`). Error answers obey it too.

- **Truncation.** An answer that leaves something out says `truncated: true`, names what it showed (`columns_shown: "1-6 of 301"`) and gives a `cursor`. An answer that is whole has neither field.
- **Cursor.** The cursor is an opaque token. The same question gives the same cursor. Pass it back as `cursor` (instead of `offset`, not with it) with the same other arguments to get the next page of the main list; pages follow a stable order, so following cursors until the answer has none returns every item exactly once. When only secondary lists were cut, the cursor asks for the same page with the larger `max_bytes` that shows them (up to 20,000). A cursor works only for the tool that gave it. Lists are cut item by item, never in the middle of a value.
- **References.** `references` cite where to open the source: the action key (`action`, for example `core.fct_sales`) and its project-relative `path` with forward slashes. `impact` also gives each affected model's `path`, `find_existing` cites its matches; every tool cites the table its question names. An answer cites at most 10 actions and never inlines a model's SQL.

The questions an agent asks most map to: `impact` (what does this change break), `trace_column` (where does this column come from), `describe_table` (model summary) and `find_existing` (reuse). Change classification and cube suggestions for a query have no tool yet.

## Failures

A tool that panics answers with an error that names the tool and `where`: the file and line in KumoSQL's source where the panic was raised, never the panic's message. The server keeps running, and the same place goes to `ui.log` in the KumoSQL data folder. Set `KUMOSQL_DEBUG_PANIC=1` before starting the server to also get Rust's panic message on stderr (stdout still carries only the protocol). That message can quote SQL or data, so use it only on your own machine (see [debugging a panic](cli.md#debugging-a-panic)).

## Add a project

Configure a local project in `kumosql::mcp::Session` and call `Session::start` to build its index. Project tools such as `list_tables` and `clean_query` with `table` require this context. Draft checks and comparisons then resolve references against the loaded project.

Set `Options::no_cache` to disable the saved index, or provide a local cache directory outside the analyzed project. A session uses BigQuery only when the caller supplies a warehouse configuration and the tool request explicitly calls for it.

## Semantic tools and kumosql.yaml

`check_fd_contracts`, `check_stand_ins`, `semantic_coverage`, `cube_plan` and `report_map` read the
semantic layer. Each input comes, in this order, from inline text (where the tool takes it), from a path
argument, or from the configured default in `Inputs::semantic` (`kumosql::mcp::SemanticInputs`):

| Tool | Inline | Path arguments | Configured default |
| --- | --- | --- | --- |
| `check_fd_contracts` | `text`, `logical_tables_text` | `paths` (contract files or folders), `project_dir`, `logical_tables` | `semantic.contracts`, `semantic.logical_tables` |
| `check_stand_ins` | `text`, `logical_tables_text` | `paths`, `project_dir`, `logical_tables` | `semantic.contracts`, `semantic.logical_tables` |
| `semantic_coverage` | `malloy_text`, `catalog_text`, `bi_dashboards_text`, `profile_text` | `models`, `output_specs`, `catalog`, `bi_dashboards`, `project_dir` | `semantic.models`, `semantic.output_specs`, `semantic.catalog` |
| `cube_plan` | | `outputs`, `model`, `request`, `contracts`, `schema` | `semantic.output_specs`, `semantic.models` |
| `report_map` | | `models`, `schema` | the `--malloy` folder, else `semantic.models` |

Passing `text` and `paths` together is an error. A folder's `.json`, `.yaml` and `.yml` files are
read, sorted by name and not recursively. Contract documents that declare another `schema` are
skipped (`skipped_documents` counts them), so one folder can hold FD and stand-in contracts; in a
folder a document that declares no schema is skipped too, except the [header-less contract
files](contracts.md#header-less-contract-files): `check_fd_contracts` reads header-less FD specs and
`check_stand_ins` reads equivalence files, each skipping the other's.

**Table names.** Both contract tools resolve each contract table in the project: the exact key
first, then the target a model had before the project's Dataform naming settings
(`datasetSuffix`, `namePrefix`, so `core.orders` finds `core_dev.orders`), then the one model or
declared source with that table name (reported as `method: unqualified`). An ambiguous name lists
its `candidates`; a name that matches nothing is `unresolved`. `logical_tables` (files or folders)
and `logical_tables_text` map logical names, such as a semantic layer's source names, to tables:
each document is `{source, table}` or a mapping of name to table. `check_fd_contracts` reports per
contract its `shape`, `resolution` (owner, source table, related owners, alias tables),
`check_sql_emitted`, `consumers` (query models that read a dependent of a resolved table, by name or
alias; models that build the table are listed under `builders`) and conversion `notes`; the
secondary lists `consumers` and `check_sql` (read-only check SQL against the resolved keys, with
any `related_owner_checks`) are cut first when the answer is over its byte budget. A `pick`
contract chosen by `pick_predicate` has `tie_status: predicate`: its check SQL decides it.
`check_stand_ins` lists `resolutions` per contract side, `unresolved_tables`, and conversion
`notes`. Output-spec folders keep only files
that declare `spec: kumosql/output-spec/v1`. `project_dir` reads another Dataform project folder
instead of the loaded one. `semantic_coverage` counts the outputs of the output specs (their
measures, qualified by source, cover Malloy measures) and takes BI dashboards as a JSON or YAML list
of `{name, tables, metrics}` (or `{dashboards: [...]}`); `inputs` says where each input came from.
Inline text stays limited to 256 KiB; a file is read up to 1 MiB, and one call reads at most 1,000
files and 1,000 contracts.

**Path safety.** A path argument is resolved against the project folder (`Settings::root`), the
`--malloy` folders, `SemanticInputs::roots` and the configured semantic paths, and must sit inside
one of them after symbolic links are resolved; anything else is refused without reading it. With
none of these (an in-memory session with no project and no configured paths) path arguments are
refused. Answers name files by their last path part. Nothing is written.

**`cube_plan`** plans shared cubes for the outputs of the output specs over the Malloy models, as
`kumosql cube-plan --outputs` does, and answers with the cubes, outputs, costs, the share of spec
measures covered (and how many are read from the base tables rather than a cube), the uncovered measures with their typed reasons and next steps, and refused roll-ups (no SQL
sketches; the CLI document has them). `policy` is `strict`, `analysis`, `contractual` (default) or
`exploratory`. The planner lives in `kumosql_api`: set `Inputs::cube_planner` to
`kumosql_api::mcp_cube_planner` (or build the inputs with `kumosql_api::mcp_semantic_inputs`);
without a planner the tool answers that planning is not available.

`kumosql mcp call DIR TOOL` and the Python `mcp_call` do this for you: they give the tools the
`semantic:` paths of `kumosql.yaml` (discovered, or `--config FILE`; Python takes `config=`), allow
path arguments inside `DIR`, and install the planner. They do not offer `report_map`: use `kumosql report-map` or Python `report_map`.

```sh
kumosql mcp call dataform check_fd_contracts               # semantic.contracts of kumosql.yaml
kumosql mcp call dataform cube_plan --arguments plan.json  # {"outputs": ["semantic/specs/orders.yaml"]}
```

## Profile inline data

`profile_table` accepts a small sample even in a session with default settings and no project, snapshot or credentials. For example, pass these `tools/call` parameters to `Server::dispatch`.

```json
{"name":"profile_table","arguments":{"table":"items","format":"csv","data":"id,qty\n1,2\n2,3\n"}}
```

`table` labels the result. Supply both `data` (up to 16,384 UTF-8 bytes) and `format` (`csv`, `tsv`, `json` for an array of objects, or `jsonl`/`ndjson` for one object per nonblank line). Omit `file`, `duckdb`, `project`, `run` and `save`. The server processes the sample in memory without loading a project, contacting a warehouse or saving a profile.

The sample travels over the MCP streams you configure. The answer includes column names, statistics and quoted, clipped common values. Set `show_values` to `false` to omit common values and text extrema. Numeric and temporal ranges remain visible.
