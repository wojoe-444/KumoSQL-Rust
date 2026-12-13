# GoogleSQL analyzer comparison (development experiment)

This experiment compares KumoSQL's static analysis with a pinned GoogleSQL analyzer running locally. Both see the same synthetic catalog and the same 116 synthetic queries. For issue #310.

It is not part of KumoSQL. The crate declares its own `[workspace]` and `publish = false`. The root workspace's members are `crates/*`, so `cargo build`, `cargo test` and releases at the root never compile it. No shipped crate depends on it. The GoogleSQL binary is never committed, linked or downloaded by a build. Nothing here reads credentials, calls BigQuery or uses a service.

## What runs where

| Step | Command | Foreign code | Network |
| --- | --- | --- | --- |
| Fetch the analyzer, once | `curl` (below) | none | GitHub release download only |
| Record (live) | `cargo run -- record ...` | the pinned `execute_query_linux` binary, as a child process (through WSL on Windows) | none |
| Compare (offline) | `cargo run -- compare` | none: reads `recorded/` | none |
| Regression check (offline) | `cargo test` | none | none |

`record` writes only `.cache/run/*.sql` (the generated input) and the recording files it is given. `compare` writes `report/RESULTS.md` and `report/report.json` (the latter is git-ignored).

## Pin

| | |
| --- | --- |
| Analyzer | [google/googlesql](https://github.com/google/googlesql) release `2026.12.2` (tag commit `2222014a4f44d99f2e2029f7fc315329ba451efd`), Apache-2.0 |
| Artifact | `execute_query_linux`, 95,948,264 bytes, SHA-256 `029697282843fb331334a028d1dc3bd309c9c1c251f1742a7a967a42394ffb2e` (matches the digest GitHub reports for the asset) |
| Why this artifact | Google publishes a prebuilt Linux `execute_query`. Its `--mode=analyze` prints the resolved AST, and its catalog accepts `CREATE TEMP TABLE`. There is no Bazel or C++ build, no JVM and no bindings. |
| Recorded on | Windows 11, WSL 2 `Ubuntu-24.04` (kernel 6.18.58.1-microsoft-standard-WSL2). Rust 1.100.1. |

`record` refuses a binary whose SHA-256 differs from `pin.json`. `compare` refuses a recording made with another analyzer or another corpus (it checks the corpus hashes).

### Language profile

GoogleSQL has no published "BigQuery" profile, so `pin.json` defines two:

- **`bigquery`** (primary): `--product_mode=external` plus exactly the archived BigQuery feature list (`kumosql_googlesql_fixtures::classify::BIGQUERY_FEATURES`, 57 features). The binary accepts every name on the list. It approximates BigQuery.
- **`maximum`**: `--product_mode=internal --enabled_language_features=MAXIMUM`. It is used only to tell a configuration difference from a real disagreement. A case whose verdict changes between profiles is configuration-sensitive.

Common flags: `--mode=analyze --sql_mode=query --catalog=none --descriptor_pool=none --enabled_ast_rewrites=NONE --fold_literal_cast=true --prune_unused_columns=true --strict_name_resolution_mode=false --use_box_glyphs=false`. AST rewrites are off so the tree is the analyzed query, not a rewritten one. With rewrites on, `ARRAY_AGG(... ORDER BY ... LIMIT)` comes back as a subquery.

Known profile divergences found by this run:

- **`CONCAT(STRING, INT64)`**: rejected under `bigquery`, accepted under `maximum` (`FEATURE_CONCAT_MIXED_TYPES`). [BigQuery's CONCAT reference](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/string_functions) accepts any value that can be cast to STRING. The archived list is therefore missing this feature, and KumoSQL's acceptance matches BigQuery.
- `GROUP BY` on JSON and `SELECT DISTINCT` on an ARRAY are accepted only under `maximum`. KumoSQL accepts both, because it does not check groupable types.
- `CAST(x AS INT32)` is accepted only in internal product mode. This is the configuration control.

## Setup

1. WSL 2 with any x86-64 Linux distribution on Windows, or Linux x86-64 directly. Nothing is installed system-wide.
2. Download and verify the binary into the git-ignored cache:

   ```sh
   cd experiments/googlesql-analyzer
   mkdir -p .cache/2026.12.2
   curl -sSL -o .cache/2026.12.2/execute_query_linux \
     https://github.com/google/googlesql/releases/download/2026.12.2/execute_query_linux
   sha256sum .cache/2026.12.2/execute_query_linux   # 029697282843fb331334a028d1dc3bd309c9c1c251f1742a7a967a42394ffb2e
   chmod +x .cache/2026.12.2/execute_query_linux    # on Windows: wsl -d Ubuntu-24.04 -- chmod +x <path under /mnt/c>
   ```

3. Record, compare and test (two build jobs are enough):

   ```sh
   cargo run --locked -j2 -- record --binary .cache/2026.12.2/execute_query_linux            # Linux
   cargo run --locked -j2 -- record --binary <absolute Windows path> --wsl Ubuntu-24.04      # Windows
   cargo run --locked -j2 -- compare
   cargo test --locked -j2
   ```

Use `record --binary PATH --out scratch.json` to keep a separate recording. Its timing data goes to `scratch.json.timing.json`. For filenames starting with `googlesql-`, the timing file uses `timing-` in place of that prefix. The offline comparison checks both profiles, their flags and every case ID against the pin and corpus.

`Cargo.lock` is the root lock file pruned by Cargo to this crate's dependencies, at the same versions.

## How the comparison works

- **Catalog** (`corpus/catalog.json`): 4 tables. They cover INT64, NUMERIC, BIGNUMERIC, FLOAT64, STRING, BYTES, BOOL, DATE, DATETIME, TIMESTAMP, JSON, an ARRAY, a nested STRUCT and an ARRAY of STRUCT. One table is named like its own column (`region.region`). GoogleSQL receives the catalog as `CREATE TEMP TABLE` statements. KumoSQL receives it as a complete `TypeCatalog` and a lineage `Catalog` built from the same type text.
- **Cases** (`corpus/cases.json`): 116 one-statement queries in 19 groups. Topics: syntax errors, name resolution and ambiguity, alias shadowing, stars (EXCEPT, REPLACE, qualified, USING, struct), nested fields and UNNEST, correlated subqueries, aggregation, windows, set operations, mixed numeric coercions, dates, functions, literals, value tables, ordinals, signature errors, pipe syntax and two controls.
- **Batching**: one analyzer process per profile reads the catalog DDL and then every case, each preceded by a marker query (`SELECT 'kumosql-case-marker:<n>'`). A result is tied to its case by the markers, never by counting. A case whose output cannot be attributed is re-run alone. This run needed none. GoogleSQL error locations are mapped back to line:column inside the case.
- **GoogleSQL facts** (`src/gsql.rs`), read from the resolved AST debug string: the verdict and its stage (syntax or analysis), output column names and types, tables scanned, columns scanned (after pruning), per-column provenance (closure over `name#id :=` assignments, ArrayScan, SetOperationScan and WithRefScan), every chosen function signature, and every `Cast`. `DOUBLE` is normalized to `FLOAT64`.
- **KumoSQL facts** (`src/rust_side.rs`), through public APIs only: `kumosql_sql::parser::parse_statement_strict`, `kumosql_types::infer_ast` plus `check_operands` (any finding counts as a rejection), `kumosql_pipeline::lineage::trace_query` for tables, consumed columns and per-column sources, and `run_static_checks` (informational notes).
- **Stages** (`src/compare.rs`): `verdict`, `reject_stage`, `output_names`, `output_types`, `tables`, `columns_read`, `provenance`, `signatures` and `coercions`. In `signatures`, KumoSQL's `signatures` module re-derives the result type from GoogleSQL's chosen overload. In `coercions`, every implicit cast GoogleSQL inserted must satisfy KumoSQL's `can_coerce`. A stage outcome is `agree`, `differ`, `kumosql_unknown` (KumoSQL declined to decide, which is a coverage gap) or `not_compared`.
- **Triage** (`triage.json`): every `differ` needs one entry. Classes:
  - `rust_defect`: KumoSQL states a wrong fact.
  - `unsupported`: GoogleSQL rejects under a rule KumoSQL does not implement. KumoSQL only reports errors it is certain of, so its silence never claims a query is valid.
  - `configuration`: the verdict depends on the language profile.
  - `definition`: the two tools measure different things.
  - `unresolved`: needs BigQuery evidence (none at present).
  - `planted_control`.
- `compare` fails on an untriaged disagreement, a stale triage entry, a configuration control whose verdict does not change between profiles, or a planted control that is not reported.

## Results (GoogleSQL 2026.12.2, `bigquery` profile)

The lineage findings are tracked in [#340](https://github.com/wojoe-444/KumoSQL-Rust/issues/340) (range variables), [#341](https://github.com/wojoe-444/KumoSQL-Rust/issues/341) (GROUP BY aliases) and [#342](https://github.com/wojoe-444/KumoSQL-Rust/issues/342) (implicit array paths).

Full tables: [`report/RESULTS.md`](report/RESULTS.md).

| Stage | Agree | Differ | KumoSQL unknown | Not compared |
| --- | ---: | ---: | ---: | ---: |
| verdict | 97 | 19 | 0 | 0 |
| reject_stage | 24 | 0 | 0 | 73 |
| output_names | 72 | 1 | 0 | 43 |
| output_types | 70 | 2 | 1 | 43 |
| tables | 72 | 1 | 0 | 43 |
| columns_read | 68 | 5 | 0 | 43 |
| provenance | 66 | 6 | 1 | 43 |
| signatures | 27 | 0 | 0 | 89 |
| coercions | 15 | 0 | 0 | 101 |

GoogleSQL accepts 73 cases and KumoSQL 92. Every case GoogleSQL accepts is also accepted by KumoSQL, so KumoSQL made no false rejection. Every case KumoSQL rejects is rejected by GoogleSQL at the same stage. Of the 34 disagreements: 8 `rust_defect`, 17 `unsupported`, 6 `definition`, 2 `configuration` and 1 `planted_control`.

### KumoSQL defects found

All three are in the lineage tracer. KumoSQL's type inference gets these queries right.

1. **A name that is both a range variable and a column** (`SELECT region FROM region`, with or without `AS region`). GoogleSQL, and KumoSQL's own type inference, resolve it to the range variable, a STRUCT of the whole row. The lineage resolves it to the column, so it misses `region.manager` in the consumed columns and the provenance.
2. **A GROUP BY alias that shadows a FROM column** (`SELECT customer_id AS order_id ... GROUP BY order_id`). GoogleSQL groups by the alias. The lineage records `orders.order_id` as a condition column, although the query never reads it. ORDER BY alias precedence is handled correctly.
3. **A correlated array path in FROM** (`FROM orders AS o, o.items AS it`). The lineage treats `o.items` as an unresolved table, so it reports a phantom table, the read `o.items.sku` and a wrong provenance. GoogleSQL scans `orders.items`.

Ruled out on this corpus (agreement): output types for mixed INT64, NUMERIC, BIGNUMERIC and FLOAT64 arithmetic, set operations, CASE, COALESCE, IF, GREATEST and LEAST, aggregates and math functions. Also ruled out: `DATE - DATE` giving INTERVAL; NULL and `[]` literal types; anonymous STRUCT fields; star expansion, including USING, EXCEPT and REPLACE; correlated subqueries and EXISTS; set-operation width and type errors; ambiguity and unknown-name errors; syntax-error stages; and every coercion GoogleSQL inserted.

### Gaps (classified `unsupported` or `kumosql_unknown`)

KumoSQL does not check:

- grouping validity, or where aggregates and analytic functions may appear;
- aggregates of aggregates;
- groupable types;
- window frame types;
- ordinal ranges;
- integer-literal range and DATE-literal validity;
- argument counts (UPPER with two arguments);
- `LIKE` operand types;
- whether an analytic function has OVER;
- USING names shadowed by a range variable;
- field access on an ARRAY.

Unknown function names are left as possible UDFs. `amount + 1.5` (NUMERIC plus a float literal) is NUMERIC in GoogleSQL and unknown in KumoSQL, which is a gap rather than an error. `SELECT shipping.*` lineage is opaque.

### Definition differences

- Columns named in `* EXCEPT` count as consumed in KumoSQL but are pruned in GoogleSQL.
- KumoSQL counts PARTITION BY and ORDER BY columns as provenance of an analytic value.
- The harness gives WITH OFFSET a source on the GoogleSQL side only.
- `SELECT AS STRUCT` is one STRUCT value column in GoogleSQL and its fields in KumoSQL.

## Cost

| | |
| --- | --- |
| Download | 96 MB, one file, about 8 s |
| Setup | No build. WSL or Linux plus `chmod`. Writing this harness took most of the effort: about 2,200 lines of Rust, including tests. Of those, 690 are the debug-string reader. |
| Build | 188 s for `cargo test --no-run -j2` from a clean target (debug, 170 locked crates, KumoSQL path crates included) |
| Analyzer run | One process per profile, 236 statements. 7–29 s for the first run after WSL starts (reading the binary through `/mnt/c`), 0.26–0.41 s when warm. A re-record was byte-identical to the committed recording. |
| Offline compare and tests | `cargo run -- compare` took 10 s right after that build, mostly building the binary. The 2 regression tests run in under 0.1 s. No foreign process. |

## Limitations

- Only one analyzer and one host: GoogleSQL 2026.12.2 under WSL. The `bigquery` profile is an approximation. Nothing here was checked against BigQuery itself, except the CONCAT documentation cited above.
- The GoogleSQL facts come from the debug string, which is not a stable API. Provenance follows assignments and set, array and WITH scans. It does not follow analytic partitioning or subquery filters, and PIVOT, recursion and TVFs are not covered.
- The signature replay compares only calls KumoSQL's `signatures` module types (arithmetic operators, negation and named built-ins). Comparison operators and special forms are covered by `output_types` instead. Implicit casts on literals are folded by GoogleSQL and are invisible to the `coercions` stage.
- Nested-field references are compared at the root column. KumoSQL's lineage keeps field paths and GoogleSQL scans whole columns.
- The corpus is synthetic and small (116 cases). The GoogleSQL compliance fixtures (`crates/kumosql-googlesql-fixtures`) were not fed through the analyzer here.

## Recommendation

- **Keep this harness as a development check and grow its corpus from KumoSQL bug reports.** The live step costs under a minute, and the offline check is free in `cargo test`. It found three lineage defects that the existing type tests could not see. Its triage file also turns every gap into a reviewed decision.
- **Fix the three lineage defects first.** They change dependency and impact answers, and in each case KumoSQL's own type inference already resolves the name correctly.
- **Add `CONCAT_MIXED_TYPES` to the BigQuery profile** after confirming it against more BigQuery documentation. Then review the archived feature list the same way, since it also drives the fixture scorers.
- **Cheap extensions** to KumoSQL's existing checks: `LIKE` operands, argument counts, and field access on an ARRAY (`invalid_field_access`).
- **Deeper integration does not pay for itself yet.** That means running the compliance corpus through the analyzer or linking GoogleSQL (JNI, C++ or Go bindings). It costs a native toolchain and a heavy build, and it would bring foreign code close to the shipped crates. Revisit if KumoSQL starts promising validity, not just certain errors.

## Execution record

Executed for this commit, on Windows 11 with WSL 2 `Ubuntu-24.04` and Rust 1.100.1:

1. The pinned binary was downloaded and its SHA-256 checked against GitHub's asset digest and `pin.json`.
2. `cargo run --offline --locked -j2 -- record --binary <path> --wsl Ubuntu-24.04` ran the live GoogleSQL analyzer. It processed 236 statements per profile, every case was attributed in the batch, and it wrote `recorded/`.
3. A second live `record` into a scratch file produced a recording byte-identical to `recorded/googlesql-2026.12.2.json`.
4. `cargo run --offline --locked -j2 -- compare` reported 116 cases, 34 disagreements and 0 problems.
5. `cargo test --offline --locked -j2` passed 7 tests: 5 unit tests of the readers and 2 offline regression tests over the committed recording.
6. At the repository root, `cargo metadata --locked` passed for both workspaces, and the root metadata does not mention this crate.

The analyzer outputs in `recorded/` come from that live run. Nothing in `recorded/` or `report/` is mocked.
