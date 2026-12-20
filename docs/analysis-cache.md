# The analysis cache

A second run of `kumosql` on a branch where a few files changed should take seconds. With the
analysis cache on, each model's SQL is read and each query's columns are traced once; a later run
reuses what the changed files do not affect. **The cache is off unless you ask for it**, and it
never changes a result.

| Flag or key | Meaning |
| --- | --- |
| `--cache` | Keep the cache in the default per-user folder (see below). |
| `--cache-dir DIR` | Keep the cache in `DIR`. Implies `--cache`. |
| `--no-cache` | Read and write no cache, even when `kumosql.yaml` or `--cache` turns it on. Nothing is written. |
| `cache: true` in [`kumosql.yaml`](config.md) | The same as `--cache` for every run of the project. |
| `kumosql cache clear` | Empty the cache folder (`--cache-dir`, else the default). |

The flags are global: they go before or after the command (`kumosql --cache actions .`). They act on
every command that loads a Dataform project or a git revision of one.

## Why it is off by default

`kumosql` writes no files unless you ask. The cache is a set of local files, so it follows the
same rule: `--cache`, `--cache-dir` or `cache: true` is the ask. The only other cache folder the
command line keeps is `reduce --proof-cache DIR`, which works the same way.

## Where it lives

- `--cache-dir DIR`, else `analysis` in the per-user cache folder (`%LOCALAPPDATA%\kumosql` on
  Windows, `~/.cache/kumosql` on Linux, `~/Library/Caches/kumosql` on macOS). `KUMOSQL_CACHE_DIR`
  replaces the per-user cache folder, and with `KUMOSQL_HOME` set the default is `analysis-cache`
  inside it, so a test or an experiment leaves nothing in your real cache.
- **Never inside the analyzed project.** A cache folder inside the project folder is an input
  error (exit status 2) that names `--cache-dir` and `--no-cache`.
- The folder holds JSON entries under `parse/` and `trace/`, a marker file
  (`kumosql-analysis-cache.json`) and a `.gitignore` of `*`.

## What it does to your machine

This is a material local side effect, so: with the cache on, a run writes files in the cache
folder (and nothing else), creating the folder if it is missing. An entry holds the text of one
model's script or the column names of one query and its sources, so **treat the folder like the
project**: whoever can read it can read those names and that SQL, and whoever can write to it can
plant an entry. Entries are not signed. Nothing leaves the machine: the cache has no network code.
The folder grows with the number of distinct models and versions you analyse (one small file per
reading and per trace); `kumosql cache clear` empties it.

## What is cached

- **Script readings.** The parse of each model's SQL (its statements, the tables they read and
  write, temporary tables, `CREATE TABLE` column lists). Key: the SQL text, the project's
  procedure and table-function definitions, the cache format and the KumoSQL version (and commit,
  for a build from a source checkout).
- **Column traces.** The lineage of each model's query: output columns, the source columns they
  come from and the row conditions. Key: the parsed query, the lineage time limits and the same
  version information. An entry also records every answer the project gave the tracer while it
  worked (what a table name resolves to, a table's columns, a column's type, whether a table is
  known not to exist).

## How a change reaches downstream models

A trace is reused only when every recorded answer is still the answer. So:

- A file you did not touch hits both caches.
- A file you changed misses both (its text and its query are new).
- A model that reads the changed model is traced again **only when what the changed model
  exposes changed**: its output columns. If you edit a model's logic and its columns stay the
  same, the models downstream of it keep hitting. If you add, drop or rename a column, the models
  that read the table (`SELECT *` or by name) ask again, see another answer and are traced again;
  they in turn change what *they* expose only if their own columns changed.

## Reporting

When the cache is on, `kumosql` prints one line to stderr after the document:

```text
analysis cache: parse 41 hits, 1 miss; lineage 39 hits, 3 misses (2 invalidated by a change upstream)
```

`invalidated` counts the misses where an entry existed but a table it read had other columns than
when it was written. The JSON document itself is **byte-identical** with and without the cache
(and on a cold or a warm cache); the counts are never part of it. From Rust, keep the
`Arc<AnalysisCache>` you give to `RunOptions::cache` (or `LoadOptions::cache`) and read
`AnalysisCache::stats()`.

## Soundness

A hit never changes an output, because:

1. **Everything a result depends on is in the key or checked on use.** The parse of a script is a
   function of its text and the project's routine definitions; both are in the key. The trace of a
   query is a function of the query and of the catalog's answers; the query is in the key and the
   answers are checked.
2. **Any doubt is a miss.** An entry that is unreadable, truncated, not JSON, from another cache
   format, KumoSQL version or commit, for another key, or does not parse back is ignored and the
   step is computed as if there were no cache. A trace that hit the time limit is never stored.
3. **A write that fails changes nothing.** The run is computed and printed as usual; the miss is
   counted (`not written` in the line above). Entries are written to a private temporary file
   and renamed, so a reader sees an old entry or a new one.
4. **Project content that is not SQL is not cached**: settings, config blocks, JavaScript
   declarations, includes and dependencies are loaded every time; only the two expensive steps
   above are reused.

The build commit is part of the key for a source checkout. In a working tree with uncommitted
edits to KumoSQL itself, run `kumosql cache clear` after changing the analysis code.

## `kumosql cache clear`

```text
kumosql cache clear [--cache-dir DIR] [--pretty]
```

Removes the entries the cache wrote, its marker and `.gitignore`, and the folders they were in,
and the folder itself when nothing else is in it. It prints one `kumosql/cache-clear/v1` document
with `existed`, `entries_removed` and `bytes_removed` (no path). A folder that does not exist is
not an error. A folder that is not empty and has no cache marker is refused with an input error
and nothing is removed, so a mistyped `--cache-dir` cannot delete anything else. Files in a cache
folder that the cache did not write stay.

## Not cached yet

Proofs have their own cache (`reduce --proof-cache`, see [proof records](proof-records.md)). The
extraction of row filters, the other whole-project steps (graph, impact, checks) and the loading of
files are recomputed on every run; so are tables traced only for row scope.
