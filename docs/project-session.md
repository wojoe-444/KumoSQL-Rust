# Project sessions: a Dataform project kept open across edits

Start an empty session with `kumosql::Kumo::project()` or construct `ProjectSession` directly to configure limits.

`kumosql::pipeline::ProjectSession` holds named SQL and SQLX documents in memory and answers graph, diagnostic, lineage and impact questions after each edit. It is meant for editors, language servers and other long-running local tools. A session never reads or writes files, starts no process and opens no connection.

```rust
use kumosql::pipeline::{ColumnRef, ProjectSession};

let mut session = ProjectSession::new();
session.add("raw.orders", "CREATE TABLE raw.orders (id INT64, amount NUMERIC)")?;
session.add("stg.orders", "SELECT id, amount FROM raw.orders")?;
session.add("totals", r#"SELECT SUM(amount) AS revenue FROM ${ref("stg", "orders")}"#)?;

let snapshot = session.snapshot();
let graph = snapshot.graph();                     // nodes with stable ids, edges, order
let trace = snapshot.trace_column(&ColumnRef::new("totals", "revenue"));
let feeds = snapshot.column_impact(&ColumnRef::new("raw.orders", "amount"));
let affected = snapshot.affected_models("stg.orders")?;
let diagnostics = snapshot.diagnostics();

session.update("totals", "SELECT COUNT(*) AS n FROM stg.orders")?;
let report = session.snapshot().build_report();    // what was analysed and reused
```

Run the editor-style example with `cargo run -p kumosql-pipeline --example editor_session`.

## Inputs

| Call | Effect |
| --- | --- |
| `add(name, text)` | Add a document. Names are table keys (`t`, `d.t`, `p.d.t`), as in `Pipeline::from_sql`; a SQLX config may name the table differently. A pure `CREATE TABLE` document declares a source. |
| `update(name, text)` | Replace a document's text. Its `DocumentId` and position are kept. The same text is not a change. |
| `upsert(name, text)` | Add or update. |
| `remove(name)` | Remove a document. Its id is never reused. |
| `set_schema(Some(schema))`, `set_schema_ddl(ddl)`, `set_schema_file(&file)` | Declare columns of tables the project reads. A table here replaces the columns DDL documents give it. `set_schema(None)` clears it. |

Every edit bumps `revision()`. Nothing is analysed until a question is asked.

## Questions

`snapshot()` builds the snapshot of the current revision if needed and returns it borrowed. While a snapshot is borrowed the session cannot be edited, so every answer belongs to the current revision. A snapshot answers:

- `graph()`: models and sources with stable `NodeId`s, the defining `DocumentId`, cycle membership, `parent -> child` edges and dependency order;
- `diagnostics()`: what the loader and the analysis could not read (parse errors, broken SQLX configs, duplicate tables, cycles, external or ambiguous reads);
- `column_lineage(column)` and `trace_column(column)`: how a column is computed and the columns it comes from;
- `column_impact(column)`: every column computed from a column;
- `affected_models(table)`: models reading a table directly or through other models, with distance;
- `impact(kind, table, column)`: the full change assessment of `assess_change`;
- `pipeline()`: the analysed `Pipeline`, for every other question (reports, dead columns, transforms, checks).

Invalid input never leaves the previous answer in place. A model that no longer parses loses its columns and lineage and gets a diagnostic in the next snapshot.

## Incremental analysis

Loading (templates, SQLX configs, `${ref()}`, duplicates, DDL) runs over all documents at each build; it is cheap and project-wide. The analysis (parsing every statement and tracing every column) is what a session reuses:

1. Models are split into independent parts. Two models share a part when one of them names a table whose last name part the other one has or names: directly, through a wildcard such as `events_*`, or through a shared source. Everything that connects models (name resolution, ambiguous names, declared columns, script writes) stays inside a part.
2. Each part has a fingerprint of its models and of the project-wide context: sources, schema, defaults, variables, column documentation and tracing limits.
3. A part with the fingerprint of a part analysed by the previous build is reused. Every other part is analysed again, with its own models in dependency order.
4. The analyses are merged into one `Pipeline`.

The unit of reuse is a part, not a model. An edit re-analyses the edited model, its dependents and the rest of its part, including its upstream models. Unrelated parts are reused. `BuildReport` lists the models analysed and reused by each build, and `stats()` keeps counters over the session's life.

A full rebuild analyses every model and gives its reason (`RebuildReason`):

| Reason | When |
| --- | --- |
| `NoCache` | The first build, or the first after `clear_cache()`. |
| `SharedContextChanged` | The schema, declared sources, defaults or another project-wide input changed. |
| `ProceduresOrTableFunctions` | A model defines or calls a stored procedure or table function, or defines a persistent SQL function (`CREATE FUNCTION ds.f`). These resolve across the whole project, so the project is analysed as one part. |
| `IncrementalDisabled` | The session was created with `SessionOptions { incremental: false, .. }`. |

### Agreement with a clean rebuild

`ProjectSession::clean_pipeline()` loads the current documents from scratch and shares nothing with the session's cache. A snapshot's pipeline answers every question as that clean pipeline does. The tests in `crates/kumosql-pipeline/tests/project_session.rs` check this after edits, removals, dependency changes, schema changes, invalid SQL and SQLX, duplicate tables, cycles, ambiguous names and wildcards, and over an 80-step random edit walk. Two differences are by design:

- Analysis diagnostics of a snapshot are sorted by model, code and message, because parts are analysed separately. Their content is the same.
- Column tracing limits (`KUMOSQL_LINEAGE_MODEL_SECONDS`, `KUMOSQL_LINEAGE_SECONDS`, or `SessionOptions::lineage_limits`) apply per part. A project that hits the total limit can trace more columns in a session than in one clean run. A part that hit a limit is reported with `lineage_skipped` and is never cached.

## Memory, limits and invalidation

- The session owns a copy of every document and of the schema, the current snapshot, and one cached analysis per part of the current snapshot. Cached analyses of parts that no longer exist are dropped at the next build, so the cache does not outgrow the current project.
- `SessionLimits` caps the number of documents (default 10,000), the size of one document (default 4 MiB) and the total size (default 256 MiB). An edit over a limit is refused with `SessionError::LimitExceeded` and changes nothing.
- `clear_cache()` drops every cached analysis. Dropping the session frees everything.

## Identities

- A `DocumentId` is assigned by `add` and kept by `update`. It is not reused after `remove`.
- A `NodeId` names a model or source. It is kept as long as a table with that key exists in consecutive snapshots. A key that disappears and comes back gets a new id.

## Privacy

Processing stays on the caller's machine. Session errors name documents and limits, never document text. Diagnostics describe what could not be read; they may name tables and columns but do not quote SQL text or literals.
