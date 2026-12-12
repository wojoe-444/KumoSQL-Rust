# kumosql-googlesql-fixtures

Development-only test support for the GoogleSQL compliance fixtures. The type benchmark, the reference-evaluator conformance score and the BigQuery-to-DuckDB translation check all read the fixtures through this crate, so they share one parser, one set of case IDs, one manifest and one record of the historical splits.

The crate is `publish = false`. No shipped crate depends on it, and it adds no executable, build script or network access. A scorer adds it as a path dev-dependency:

```toml
[dev-dependencies]
kumosql-googlesql-fixtures = { path = "../kumosql-googlesql-fixtures" }
```

## Source, pin and licence

| | |
| --- | --- |
| Source | `googlesql/compliance/testdata/*.test` in [google/googlesql](https://github.com/google/googlesql) (formerly ZetaSQL) |
| Commit | `d82db99a923a46571f543a13899dc791a7b6f743`, the pin of the archived [type](../../docs/upstream/docs/evals/googlesql-types.md), [conformance](../../docs/upstream/docs/evals/googlesql-conformance.md) and [expected-results](../../docs/upstream/docs/evals/googlesql-expected-results.md) evals |
| Files | 285 `.test` files, 6.8 MB |
| Licence | Apache-2.0. The upstream repository has no NOTICE file at the pin. |
| Manifest | [`manifest/testdata.sha256`](manifest/testdata.sha256) is the archived `tests/fixtures/googlesql_results/testdata.sha256` from [walterogozaly/KumoSQL@6ab36e9](https://github.com/walterogozaly/KumoSQL/tree/6ab36e9ae414f5a9bdc67a2a4be4c9569ddd3b29), byte for byte. A fresh sparse checkout of the pin matched all 285 hashes. |
| Split record | [`manifest/historical-splits.tsv`](manifest/historical-splits.tsv) gives each file's split under each historical scheme and the case counts of the archived fixtures. The types and conformance columns come from the archived `googlesql_types/{dev,heldout}.json.gz` and `googlesql_conformance/{dev,heldout}.json.gz`. The expected-results column applies that scorer's rule, because it kept no per-file list. |
| Offline sample | [`fixtures/sample/`](fixtures/sample) holds 10 whole upstream files (39 KB), unmodified, with the upstream `LICENSE` and a `NOTICE` that states their provenance. Redistributing them is allowed under Apache-2.0 §4 with the licence and notice. Their hashes are in the manifest, and `fixtures/.gitattributes` keeps them byte for byte. |
| Original or adapted | All original. No case is rewritten. |

The sample files are `analytic_rank`, `array_of_arrays`, `concat_function`, `default_timezone_ist`, `is_unknown`, `misc`, `nulliferror`, `numeric`, `proto_extensions` and `unnest_queries`. Each is in the development split of all three schemes, so the offline tests expose no held-out case. Together they cover preparation tables, NULLs, nested arrays and structs, duplicate rows in unknown order, NaN and infinities, empty results, expected errors, nondeterministic results, a file-wide time zone, query parameters, a mixed-case option keyword, protos, JSON and GEOGRAPHY.

## Refreshing the checkout

Refreshing is a manual step and never part of a build or test. It is the only step that uses the network. Any directory works:

```sh
git init googlesql && cd googlesql
git remote add origin https://github.com/google/googlesql.git
git sparse-checkout set --no-cone /googlesql/compliance/testdata/ /LICENSE
git fetch --depth 1 --filter=blob:none origin d82db99a923a46571f543a13899dc791a7b6f743
git checkout FETCH_HEAD
```

On Windows Git Bash, prefix the `sparse-checkout` line with `MSYS_NO_PATHCONV=1`. Otherwise the leading slashes become Windows paths. Do not let Git convert line endings in this checkout (`git config core.autocrlf false` before the checkout): the hashes are of the LF files.

## Running

```sh
# Offline: unit tests, the real sample, bad inputs. Part of the default workspace tests.
cargo test -p kumosql-googlesql-fixtures

# Full inventory of a local checkout. The argument is the repository root or its testdata directory.
cargo run -p kumosql-googlesql-fixtures --example inventory -- /path/to/googlesql --json inventory.json --cases

# The recorded full-corpus counts, opt-in.
KUMOSQL_GOOGLESQL_CHECKOUT=/path/to/googlesql \
  cargo test -p kumosql-googlesql-fixtures --test full_checkout -- --ignored --nocapture
```

The loader refuses a checkout when any `.test` file is missing, extra or changed. When `.git` metadata is present, its `HEAD` must be the pin. The loader reads `HEAD` from files and starts no process. A directory without git metadata is accepted on the hashes alone and reported as `revision: Unknown`. The example writes only the `--json` path it is given.

## Use from a scorer

```rust
use kumosql_googlesql_fixtures::classify::{classify_file, Reason};
use kumosql_googlesql_fixtures::sample::load_sample;
use kumosql_googlesql_fixtures::{Scheme, Split};

for file in load_sample().unwrap() {
    let tables = file.tables(); // typed rows from the preparation blocks' printed output
    for (case, class) in file.cases.iter().zip(classify_file(&file)) {
        if Scheme::Conformance.assign(&file.stem) != Split::Dev || !class.reason.is_eligible() {
            continue;
        }
        // case.id, case.sql, case.expected_rows() (columns with header and resolved types,
        // order, typed rows), case.parameters(), case.time_zone(), case.prepared_references ...
    }
}
```

For the full corpus, use `kumosql_googlesql_fixtures::load_checkout(path)` to get a verified `Corpus`. Inputs come only from the printed fixture text: tables are read from the expected rows of `[prepare_database]` blocks, never by running their SQL. A scorer therefore never builds its inputs with the engine it scores. Conversion into a system's own value type belongs in the scorer.

## Format

The reader follows the upstream [file-based test driver](https://github.com/google/file-based-test-driver) (`ParseNextTestCase`, `TestCaseOptions`):

- A line starting with `==` ends a block. A line of `--` plus optional whitespace separates the input from the outputs.
- Blank and `#` lines before or after a part's text are comments. Inside the input they are text (GoogleSQL comments). Inside an output they are an error, and the driver rejects the file.
- A leading `\` is removed from a text line.
- Options are balanced `[...]` groups at the start of the input. Keywords are case-insensitive. `[default k=v]` applies to its own block and every later block. A block's own `[k=v]` replaces the default for that block only. `default_time_zone` carries forward from the block that sets it.
- The first output is the result. Further outputs are kept in `extra_outputs` (coverage labels in 18 cases, and one upstream defect).
- Results are typed values: `ARRAY<STRUCT<...>>[known order:...]`, `unknown order:`, `ARRAY<>` header placeholders resolved from values that carry their own type, `TYPE(NULL)`, `ERROR: generic::code: message`, a trailing nondeterminism `NOTE`, `ScriptResult`, and DML `STRUCT<num_rows_modified, all_rows>`. INT32/INT64/UINT32/UINT64, BOOL, FLOAT/DOUBLE (including `nan`, `inf` and `-inf`), NUMERIC/BIGNUMERIC (normalised decimal text), STRING/BYTES (escapes decoded, STRING checked as UTF-8), DATE, TIME, DATETIME, TIMESTAMP (kept to picoseconds) and INTERVAL are decoded and validated. PROTO, ENUM, JSON, GEOGRAPHY, RANGE, MAP, UUID and other types are kept as raw text and flagged.

Case IDs are `<file stem>/<name>`, the archived scorers' form. All 12,062 cases at the pin have unique names. The fallback forms `<stem>/#<ordinal>` (unnamed) and `<stem>/<name>#<ordinal>` (repeated name) are never used at the pin.

### Differences from the archived Python readers

| Difference | Effect at the pin |
| --- | --- |
| Option keywords are lower-cased, as in the driver. The archived tools read `[required_Features=...]` as an unknown option. | `concat_function/concat_interval` now requires `CONCAT_MIXED_TYPES,INTERVAL_TYPE` and is a non-BigQuery feature case. |
| A case's own `required_features` replaces the file default, as in the driver and the archived conformance tool. The archived expected-results tool took the union. | 1,700 cases set their own list under a default. For 7 of them the BigQuery-feature decision differs from a union. |
| `#` lines inside a query are kept, as in the driver. The archived tools dropped every `#` line. | SQL text only. No count changes. |
| Escapes are removed after the separator check. The archived conformance tool removed them before. | None. No bare `\--` or `\==` line exists. |
| `default_time_zone` carries forward from the block that sets it. The archived tools read it from the first block or a preparation block. | None. All 6 files set it in their first block. |
| Digits below microseconds are read (to picoseconds) and flagged `sub_microsecond`. The archived readers refused them. | 36 cases carry the flag, 10 of them picosecond values in `pico_timestamp` and `group_rows`. |

## Inventory at the pin

`cargo run --example inventory` on the pinned checkout gives 285 files and 12,758 blocks: 12,062 cases, 673 preparation blocks (493 tables, all readable), 5 option-only blocks and 18 comment-only blocks. Case and preparation counts match the archived conformance fixture file by file, and all three split columns match the record.

Each case gets every applicable flag and one primary reason, the first that applies in this order. Every case is counted once, so no case drops out of a denominator:

| Primary reason | Cases | Meaning |
| --- | ---: | --- |
| `malformed` | 1 | No SQL, or no output. `struct_queries/struct_equality_different_field_names`: upstream wrote `--` before its SQL. |
| `unreadable_expected` | 0 | The result text could not be read. |
| `not_a_query` | 719 | DML (627), `GRAPH` (85) and `TABLE` (7) statements. |
| `non_bigquery_feature` | 4,252 | A `required_features` entry outside the archived BigQuery list (`classify::BIGQUERY_FEATURES`). |
| `forbidden_bigquery_feature` | 0 | The result holds only with a BigQuery feature turned off. |
| `proto_or_enum` | 207 | Proto or enum options or types. |
| `non_bigquery_type` | 1,113 | A result type, or a type word in the SQL or parameters, that BigQuery lacks (INT32, UINT32, UINT64, FLOAT, DOUBLE, MAP, UUID, ...). |
| `query_parameters` | 266 | `[parameters=...]`. |
| `nondeterministic` | 243 | The reference reports non-determinism. |
| `not_rows` | 0 | A script result or DML struct; all are already `not_a_query`. |
| `unsupported_encoding` | 323 | Raw-text values (JSON, GEOGRAPHY, RANGE, ...) or digits below microseconds. |
| `eligible_error` | 361 | In the BigQuery subset; expects an error. |
| `eligible_rows` | 4,577 | In the BigQuery subset; expects rows. |

Flags are not exclusive. Scorers pick their own eligibility from them, as the archived scorers did. Useful flags include `reads_non_bigquery_table` (2,070), `uses_prepared_object` (657), `time_zone` (44), `expected_error` (1,155), `raw_values` (939) and `sub_microsecond` (36). No array of two or more elements lacks an order marker. `unmarked_order` is 0.

## Splits and exposure

Every split is by file, so a file's tables, functions and near-identical queries stay on one side. The three archived rules disagree about many files. A port uses the scheme of the benchmark it ports and names it:

| Scheme | Port | Rule (held out when) | Dev files / cases | Held-out files / cases | Held-out status |
| --- | --- | --- | --- | --- | --- |
| `types` | #305 | `int(sha256(stem), 16) % 4 == 0` | 222 / 9,263 | 63 / 2,799 | Measured once on 2026-10-05 after the Python work froze. Any later look makes it tuned on test. |
| `conformance` | #306 | `int(sha256("googlesql-conformance:" + stem), 16) % 4 == 0` | 200 / 7,997 | 85 / 4,065 | Tuned on test. The first run had 30 mismatches, which were then fixed in view. |
| `expected_results` | #307 | `int(sha1(stem), 16) % 5 == 0` | 223 / 8,963 | 62 / 3,099 | Tuned on test. 38 wrong in the unseen run, then fixed. |

`Scheme::exposure()` returns these events. The held-out files are public and the Python work examined them. A Rust score on a tuned-on-test split is not an unseen estimate. Any Rust look at held-out results must be recorded as tuned on test.

Leakage across splits is reported, not repaired. Moving files would break the historical assignments:

- Cases with the same SQL (whitespace collapsed) in a held-out and a development file: 5 under `conformance` (1 eligible), 18 under `expected_results` (14 eligible) and 18 under `types` (13 eligible). Most are deliberate pairs that differ only in the file's time zone (`default_timezone_*`, `timestamp_with_default_time_zone{,_2}`). The inventory lists examples.
- Related files split apart (stems differing by a numeric suffix): `analytic_sum`/`analytic_sum_2` under `conformance`; those two plus `groupby_queries`/`groupby_queries_2` and `timestamp_with_default_time_zone`/`_2` under `expected_results`; `timestamp_with_default_time_zone`/`_2` under `types`.

`inventory::shared_sql_held_out(files, scheme)` returns those held-out case IDs, and `inventory::related_files_split_apart` returns the file pairs. A scorer should report its held-out score with and without them. Neither the eligibility rules nor any denominator changes.

## Limits

- The BigQuery feature list and the SQL type-word scan are heuristics inherited from the archived scorers. They are flags, not facts about BigQuery.
- `prepared_references` matches the SQL's words against prepared table and function names. A table named in a string literal counts as a reference.
- The expected-results split column is reproduced from its rule, not from an archived list. The rule and its stem input are taken from the archived code.
- The historical Python scores are for other implementations. Rust baselines are new and must stay separate.
