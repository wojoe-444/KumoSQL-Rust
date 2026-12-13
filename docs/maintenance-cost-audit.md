# Maintenance cost by crate and duplicated evaluator semantics

This audit for #316 extends the prover test costs of #95 and the [prover rule audit](prover-rule-audit.md) in #94 to the whole workspace. The [measurement tools](../experiments/maintenance-cost/README.md) run separately from production builds.

Statements marked **measured** come from the commands in [section 8](#8-reproduction). Statements marked **by inspection** come from reading the source at the pinned revision and were not executed. **Probe** results come from the [evaluator probe](#43-evaluator-probe) and were not run against BigQuery.

## Contents

1 [Baseline](#1-baseline) · 2 [Dependencies and builds](#2-dependencies-and-builds) · 3 [Churn](#3-churn) · 4 [General and bounded evaluators](#4-general-and-bounded-evaluators) · 5 [Wrappers, adapters and supporting features](#5-wrappers-adapters-and-supporting-features) · 6 [Local caches and outputs](#6-local-caches-and-outputs) · 7 [Ranked decisions](#7-ranked-decisions) · 8 [Reproduction](#8-reproduction) · 9 [Limitations](#9-limitations)

## 1. Baseline

| Item | Value |
| --- | --- |
| Revision | `1b2ac90` (`origin/main`, merge of #351), no local changes to tracked files during measurement |
| Toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25)`, `cargo 1.100.1`, host `x86_64-pc-windows-gnu` |
| Host | Windows 11 Pro, 16 logical CPUs, 31 GiB memory, shared with other builds (see [Limitations](#9-limitations)) |
| Cargo | `--locked --offline`, `-j 2`, dev and test profiles with `debug = 0` (as in CI), incremental compilation on (the dev default) for the consumer builds |
| Node.js | v22 (measurement scripts only) |
| CI logs | GitHub Actions `test (ubuntu)` for the seven pull request and push runs nearest the baseline, `test (windows-msvc)` for three main pushes (run identifiers in section 8) |
| History window | `dc8b51f..1b2ac90` (after the 0.2.0 release, 2026-11-29 to 2026-12-13, 127 merged units) and the full history (163 units) |

Feature selections measured:

| Configuration | Selection | Meaning |
| --- | --- | --- |
| `consumer-default` | `-p kumosql` | What `cargo add kumosql` builds. No HTTPS transport. |
| `consumer-mcp` | `-p kumosql --features mcp` | Adds the MCP server library. |
| `consumer-bigquery` | `-p kumosql --features bigquery` | Adds the reqwest transport for the caller's own BigQuery project. |
| `consumer-all` | `-p kumosql --all-features` | Both. |
| `cli` | `-p kumosql-cli` | The offline binary. |
| `python-bindings` | `bindings/python` (own workspace and lock file) | The PyO3 extension. Not built here: PyO3 needs a Python interpreter. Dependency counts only. |
| `workspace-dev` | `--workspace --all-features` with dev-dependencies | What `cargo test --workspace --all-features` (CI) builds. |

## 2. Dependencies and builds

### 2.1 Dependency counts (measured)

Host target only, normal and build edges (dev edges added for `workspace-dev`).

| Configuration | First-party | Third-party | Direct third-party | Proc-macro | Duplicated crate names |
| --- | ---: | ---: | ---: | ---: | --- |
| consumer-default | 16 | 129 | 30 | 8 | `windows-sys` 0.48/0.61, `getrandom` 0.2/0.4 |
| consumer-mcp | 17 | 129 | 30 | 8 | same |
| consumer-bigquery | 16 | 173 | 31 | 8 | same, plus `base64` 0.22/0.23 |
| consumer-all | 17 | 173 | 31 | 8 | same as bigquery |
| cli | 17 | 144 | 31 | 9 | as default |
| python-bindings | 18 | 151 | 32 | 10 | as default |
| workspace-dev | 19 | 217 | 33 | 11 | as bigquery, plus `syn` 2/3 (`clap_derive`, `displaydoc`) |

Findings:

- **D-1.** The `mcp` feature adds no third-party crate. It costs compile time only (section 2.2).
- **D-2.** The `bigquery` feature adds 44 third-party crates and enables `kumosql-bq/reqwest-transport`. Comparing `cargo tree -p kumosql -e normal,build --prefix none -f '{p} {f}'` with and without `--features bigquery` also shows changed features for shared dependencies including `once_cell`, `smallvec` and `windows-sys`. Both the transport feature and dependency changes can trigger recompilation.
- **D-3.** The duplicates are harmless today and come from pinned major versions: `dirs` 5 pulls `windows-sys` 0.48, `rand` 0.8 (and `rsa` 0.9 through `rand_core` 0.6) pulls `getrandom` 0.2, `hyper-util` pulls `base64` 0.23. Moving `dirs` to 6 would remove one.
- **D-4.** `kumosql-bq` without its transport still brings 56 third-party crates that `kumosql-sql` and `kumosql-core` do not: RSA signing (`rsa`, `pkcs1`, `pkcs8`, `der`, `num-bigint-dig`), URL parsing (`url`, `idna`, the ICU tables), `uuid` and `rand`. Every crate that depends on `kumosql-bq` inherits them: `kumosql-types`, `-pipeline`, `-analysis`, `-refactor`, `-rewrite` and `-assets` (by inspection of `cargo tree`). `kumosql-types` uses only `Field` and `TablePartitioning` from it; `kumosql-pipeline` uses the catalog data types (by inspection). Measured with `cargo tree --prune`: without `kumosql-bq`, `kumosql-types` would need 53 third-party crates instead of 105 and `kumosql-pipeline` 100 instead of 116 (it uses `url` itself). Leaving out only `rsa` (the RS256 service-account signer) would take the default consumer from 129 to 115.

Per crate, with that crate's own default features:

| Crate | First-party deps | Own direct third-party | Third-party total | With dev-deps |
| --- | ---: | ---: | ---: | ---: |
| kumosql-core | 0 | 6 | 29 | 35 |
| kumosql-facts | 0 | 5 | 23 | 23 |
| kumosql-checks | 1 | 3 | 23 | 62 |
| kumosql-googlesql-fixtures | 0 | 3 | 20 | 26 |
| kumosql-sql | 1 | 10 | 46 | 46 |
| kumosql-duckdb | 2 | 2 | 52 | 52 |
| kumosql-eval | 2 | 14 | 58 | 64 |
| kumosql-prover | 2 | 10 | 62 | 70 |
| kumosql-contracts | 4 | 3 | 62 | 62 |
| kumosql-types | 3 | 8 | 105 | 110 |
| kumosql-pipeline | 6 | 14 | 116 | 116 |
| kumosql-rewrite | 8 | 4 | 122 | 122 |
| kumosql-analysis | 9 | 12 | 127 | 127 |
| kumosql-refactor | 12 | 10 | 127 | 127 |
| kumosql-assets | 13 | 16 | 129 | 129 |
| kumosql (facade) | 15 | 0 | 129 | 129 |
| kumosql-cli | 16 | 3 | 144 | 173 |
| kumosql-bq (transport on by default) | 1 | 12 | 147 | 149 |
| kumosql-mcp (`bigquery` on by default) | 14 | 8 | 173 | 173 |

### 2.2 Build times

Local runs on the baseline host ([`results/builds-consumer.json`](../experiments/maintenance-cost/results/builds-consumer.json)), each a single run, `-j 2`, debug info off, incremental on:

| Step | Seconds | Units compiled | Target size | Notes |
| --- | ---: | ---: | ---: | --- |
| Clean `cargo build -p kumosql` (default consumer) | 303 | 189 | 1.6 GiB | Sum of unit times 599 s: third-party 280 s (173 units), first-party 319 s |
| Then `--features mcp` | 20 | 2 | 1.6 GiB | Only `kumosql-mcp` (10 s) and the facade |
| Then `--features bigquery` | 599 | 76 | 2.7 GiB | 65 new third-party units (144 s) and **every first-party crate above `kumosql-bq` again** (`kumosql-prover`, `-types`, `-pipeline`, `-analysis`, `-rewrite`, `-refactor`, `-assets`, `-duckdb`...) |

First-party compile time in the clean default build, by crate (unit seconds): `kumosql-analysis` 64, `kumosql-refactor` 61, `kumosql-pipeline` 35, `kumosql-prover` 25, `kumosql-assets` 22, `kumosql-contracts` 20, `kumosql-sql` 17, `kumosql-bq` 17, `kumosql-facts` 16, `kumosql-eval` 14, `kumosql-rewrite` 11, `kumosql-types` 11, the rest under 3 each.

Two early attempts stopped under disk pressure. The [workspace supplement](../experiments/maintenance-cost/workspace-timings.md) completed a clean build at `014f4d4`, which adds only the audit to the baseline. On the same Windows GNU host with four Cargo jobs, building all workspace tests took 994.5 s and produced 16.7 GiB of artifacts. Touching `kumosql-sql/src/lib.rs` rebuilt 15 of 19 first-party crates in 565.4 s. Compare these single observations with the two-job consumer builds cautiously.

Two warm test attempts took 1,457.9 s and 785.0 s (sample coefficient of variation 0.42). Both exited 101 because the CLI commands binary crashed before running tests ([#371](https://github.com/wojoe-444/KumoSQL-Rust/issues/371)). Each attempt passed 2,921 other tests. The spread in libtest time was smaller (CV 0.15). Treat the local figures as partial measurements. The CI figures below cover successful runs.

Warm tests and CI builds, from existing GitHub Actions logs ([`results/ci-tests-ubuntu.json`](../experiments/maintenance-cost/results/ci-tests-ubuntu.json), [`results/ci-tests-windows-msvc.json`](../experiments/maintenance-cost/results/ci-tests-windows-msvc.json)). CI runs `cargo test --locked --workspace --all-features` with incremental compilation and debug info off and restores third-party artifacts from a cache, so "build" is mostly first-party compilation and linking. The seven Ubuntu runs are the pull request runs nearest the baseline, including #351 itself (`62327c9`), so the spread mixes run-to-run noise with small code differences.

| CI job | Runs | Job seconds, median (min-max) | Build | Test execution wall | Sum of libtest times | Test binaries |
| --- | ---: | --- | --- | --- | --- | ---: |
| test (ubuntu) | 7 | 278 (229-325), CV 0.14 | 112 (88-123), CV 0.11 | 152 (115-191), CV 0.20 | 145 (87-183), CV 0.30 | 210-219 |
| test (windows-msvc), main pushes | 3 | 421 (246-477) | 222 (166-253) | 159 (47-186) | 149 (40-176) | 150-217 |

The Windows runs span older revisions with 150 to 217 test binaries, so their spread reflects workload growth as much as noise.

Warm test time by crate, Ubuntu, sum of per-binary medians (seconds): `kumosql-facts` 56.6, facade `kumosql` 22.2, `kumosql-pipeline` 17.0, `kumosql-rewrite` 14.0, `kumosql-mcp` 9.6, `kumosql-prover` 9.5 (34 binaries, 553 tests), `kumosql-checks` 8.1, `kumosql-analysis` 3.2, every other crate under 2.2. Doc-tests take 3.8 s in all.

Slowest binaries (median seconds over 7 runs, min-max): `kumosql-facts::join_soundness` 43.5 (0-49.2; 0 in two runs, not investigated), `kumosql-rewrite::ternary_partition` 12.9 (9.8-16.9), `kumosql-facts::propagation_soundness` 12.7 (9.5-14.9), `kumosql::check_mining_roundtrip` 9.6 (0-14.1), `kumosql-pipeline` unit tests 8.4 (6.5-8.7), `kumosql::four_mode_harness` 8.2 (6.5-13.8), `kumosql-checks::differential` 7.9 (5.9-12.2). These seven randomized or exhaustive soundness runs take about 103 s of the 145 s median.

Findings:

- **B-1.** The default consumer's first build is dominated by its own crates: 319 of 599 unit seconds are first-party, led by `kumosql-analysis` and `kumosql-refactor`.
- **B-2.** The single `bigquery` build took roughly twice as long as the clean default build. The timing report lists 11 first-party crates built again, including `kumosql-bq` and its consumers. The measurements do not isolate the cost of feature changes from other activity on the shared host.
- **B-3.** Four soundness and round-trip binaries (`join_soundness`, `ternary_partition`, `propagation_soundness`, `check_mining_roundtrip`) have individual median times totaling about 79 s. The median sum of libtest times per job is 145 s. The prover's own tests take 9.5 s across 34 binaries, under the 15 s target of #95.

## 3. Churn

### 3.1 Method

- **Unit.** One first-party commit on `main`: a merged pull request diffed against its first parent, or a direct commit. Pull request titles come from the merge message body.
- **Excluded.** Fixtures, testdata, baselines, lineage goldens, recorded outputs, corpora, manifests, snapshots, the `docs/upstream` archive, lock files, images, TSV and JSON data, and non-Rust files under `crates/*/tests`. In the post-0.2.0 window that removed 38,408 changed lines (27,904 fixture, 8,478 generated, 2,020 data, 6 archive).
- **Kinds** (proxies). `refactor-like`: the title starts with a refactor verb (refactor, rename, move, split, extract, decouple, consolidate, share, simplify, format...), the branch starts with `refactor/` or `chore/`, most changed source files are renames, or additions and deletions balance within 15% over 100 lines with no test change. `behavior`: other source changes that also change tests. `source-only`: other source changes without tests, left unclassified. `docs-only`, `tests-only` and `other-only`: no production source.
- **Co-change.** Two crates or modules changed in the same unit. Units touching more than eight crates or modules are left out of pairs. Minimum support 3 for crates and same-crate modules, 2 across crates.

### 3.2 Results after 0.2.0 (measured)

Kinds: 74 behavior (66,407 source lines), 6 source-only (3,306), 2 refactor-like (2,291), 21 tests-only, 20 docs-only, 4 other.

| Crate | Units changing source | Of which with tests | Source lines +/- | Test lines | Kinds |
| --- | ---: | ---: | --- | ---: | --- |
| kumosql-prover | 33 | 24 | +14,459/-1,243 | 12,354 | behavior 28, source-only 5 |
| kumosql-sql | 13 | 6 | +2,955/-800 | 1,655 | behavior 12, refactor-like 1 |
| kumosql-pipeline | 12 | 10 | +9,765/-391 | 4,200 | behavior 12 |
| kumosql-analysis | 12 | 9 | +7,292/-216 | 3,647 | behavior 11, refactor-like 1 |
| kumosql-refactor | 9 | 7 | +2,623/-601 | 1,371 | behavior 8, refactor-like 1 |
| bindings/python | 8 | 7 | +1,339/-96 | 813 | behavior 8 |
| kumosql-mcp | 8 | 6 | +1,241/-131 | 2,323 | behavior 8 |
| kumosql-rewrite | 8 | 7 | +670/-423 | 5,925 | behavior 6, refactor-like 2 |
| kumosql-cli | 7 | 7 | +3,785/-262 | 1,669 | behavior 7 |
| kumosql-assets | 6 | 5 | +1,387/-233 | 1,240 | behavior 5, refactor-like 1 |
| kumosql-facts | 5 | 5 | +11,890/-87 | 8,030 | behavior 5 |
| kumosql-eval | 5 | 3 | +595/-105 | 4,739 | behavior 4, source-only 1 |
| kumosql-contracts | 3 | 3 | +3,269/-42 | 2,978 | behavior 3 |
| kumosql (facade) | 3 | 0 | +6/-0 | 14,025 | behavior 3 |
| kumosql-checks | 2 | 1 | +1,013/-1 | 1,157 | behavior 2 |
| kumosql-types | 2 | 2 | +300/-15 | 2,887 | behavior 2 |
| kumosql-duckdb | 2 | 2 | +258/-8 | 2,966 | behavior 2 |
| kumosql-googlesql-fixtures | 1 | 1 | +4,503/-0 | 838 | behavior 1 |

`kumosql-bq` and `kumosql-core` had no source change in the window.

Modules changed most often: `prover::canonical` (14 units), `prover::smt` (10), `prover::plan` (8), `prover::equivalence` (8), the Python package (8), `cli` root (7), `sql::sqlx` (7), `pipeline` root (7), `assets::asset_index` (6), `prover::logic` (6), `prover::containment` (6), `pipeline::loader` (6).

Pairs changed together:

| Pair | Units together | Jaccard | Reading |
| --- | ---: | ---: | --- |
| bindings/python and kumosql-cli | 7 | 0.88 | Every CLI command is mirrored by a Python function and its stub (`__init__.py`, `_native.pyi`). Module level: Python and `cli` root 5 of 5. |
| prover::canonical and prover::smt | 5 | 0.36 | The canonicalizer and its caller in the proof pipeline. Expected. |
| kumosql-rewrite and kumosql-sql | 4 | 0.24 | `rewrite::format` with `sql::formatting` (2 units, Jaccard 0.67). The formatter has a wrapper in rewrite. |
| kumosql-mcp and kumosql-sql | 3 | 0.17 | `mcp::parsecheck` with `sql::sqlx` (2). |
| kumosql-pipeline and kumosql-sql, kumosql-analysis and kumosql-pipeline | 3 each | 0.14 | Loader and SQLX parsing changes. |
| kumosql-prover with refactor, rewrite or sql | 3 each | 0.07-0.08 | Low coupling for the most changed crate. |
| prover::eval (with `value`) and kumosql-eval | 0 of 8 | 0 | The two evaluators are maintained independently. In the full history the only shared unit is the initial release merge. |

Findings:

- **C-1.** `kumosql-prover` takes 33 of the 82 units that change source (40%) and 5 of the 6 untested source-only units (`f847b81`, `e9cc5cc`, `b9ef156`, `006a182`, `398df8e`; their tests may have landed in another unit). Its churn is spread over `canonical`, `smt`, `plan`, `equivalence`, `logic` and `containment`, not concentrated in one file.
- **C-2.** The only strong cross-crate coupling is the Python package to the CLI library. It is mechanical: the package calls `kumosql_cli::run_with_schema_text`, so behavior is shared, but every command adds a hand-written Python signature, stub and docstring.
- **C-3.** Refactors are rare by every proxy (2 refactor-like units of 82). The proxies cannot see refactors inside feature pull requests.
- **C-4.** The facade crate changed 6 source lines but holds 14,025 changed test lines: it is the home of the cross-crate harnesses (four-mode, proof challenge, upstream intake).

The full-history window adds the 36 import and port units of 2026-11-28 and 2026-11-29. They dominate line counts (338,187 behavior source lines) and say little about maintenance, so the decisions use the post-0.2.0 window.

## 4. General and bounded evaluators

### 4.1 What they are

| | General evaluator `kumosql-eval` | Bounded evaluator `kumosql_prover::eval` |
| --- | --- | --- |
| Size | 21,883 source lines | 2,395 source lines (`eval.rs`, `eval/reshape.rs`), plus `value.rs` |
| Purpose | The rows BigQuery returns, or a classified failure | Check counterexamples and closed-query proofs: refuse what it does not model exactly |
| Failure kinds | `Unsupported`, `AnalysisError`, `RuntimeError` | `Unsupported`, `Runtime` (no analysis errors: an unknown name or a type error is `Unsupported`) |
| Typing | Static: names resolved, literal coercion and supertypes before execution | Dynamic, value by value; set operations widen INT64 to FLOAT64 only when a FLOAT64 value is present |
| Values | 16 types, NUMERIC as scaled `i128` (38 digits, scale 9), BIGNUMERIC | 8 types; NUMERIC as `rust_decimal` (28 significant digits, no fixed scale) |
| Result comparison | `group_key`: exact, NaNs one key, -0.0 and 0.0 one key; typed columns; FLOAT64 tolerance only when a result is marked `inexact` | `row_key`: INT64 and FLOAT64 share keys, FLOAT64 rounded to 12 significant digits, untyped columns |
| Used by (by inspection) | `kumosql-rewrite` synthetic checks, `kumosql-analysis`, caller-supplied prover oracles, proof challenge (#303), GoogleSQL conformance (#306), upstream intake, Lean behavior replay | Counterexample search, closed-query proofs (`closed.rs`), the conditional-proof soundness guard, `synthetic.rs`, four-mode witnesses, `kumosql-checks` differential tests, prover `soundness.rs` cross-check |
| Dependencies shared with the other | `kumosql-sql` (parser and AST), `kumosql-core` | same; `kumosql-eval` is a dev-dependency of the prover only |

The two share no evaluation code. Each has its own value type, comparison, LIKE matcher, date parser, aggregate code and bag comparison (by inspection). They share the parser and AST.

### 4.2 Semantics by area

Status vocabulary: **shared** (one implementation used by both), **duplicated** (two implementations meant to agree), **independent** (two implementations deliberately different), **unsupported** (one side refuses). "Probe" cites the probe identifiers of [section 4.3](#43-evaluator-probe).

| Area | General evaluator | Bounded evaluator | Status | Evidence |
| --- | --- | --- | --- | --- |
| Parsing, name resolution | `kumosql-sql` parser; names resolved at analysis; unknown name is `AnalysisError` | Same parser; names resolved per row; unknown name is `Unsupported` | Parser **shared**; resolution **duplicated**; error class **independent** | Probes `err-unknown-column`, `err-type-mismatch`: general raises the analysis error, bounded refuses. Both safe. |
| NULLs and three-valued logic | Three-valued `AND`/`OR`/`NOT`, `IN` with NULL, `IS [NOT] DISTINCT FROM`, NULL-typed literals | Same rules, separate code | **Duplicated** | All 8 NULL probes agree; the 7 with a documented result match it. |
| Comparisons | Same-type comparison after static coercion; NaN orders first; `NaN = NaN` is FALSE; -0.0 equals 0.0 | `Value::sql_cmp`; INT64 against FLOAT64 through `f64`; any comparison touching NaN is refused | **Duplicated**; NaN handling **unsupported** in bounded | Probes `cmp-*`: 5 agree, 2 refused by bounded (NaN). `cmp-int-float-2p53`: both treat 2^53+1 = 2^53 as equal. |
| Coercion and casts | Supertypes at analysis; full cast table | Cast between INT64, FLOAT64, NUMERIC, STRING, BOOL, DATE; FLOAT64 to STRING refused | **Duplicated**; some casts **unsupported** | 9 coercion probes: 8 agree (one as a shared error); bounded refuses FLOAT64 to STRING. |
| Integer and float overflow | Checked INT64; `double overflow` only when finite operands give an infinity; NaN and infinities propagate | Checked INT64; any non-finite FLOAT64 result is a runtime error, even from infinite or NaN inputs | **Duplicated**, deliberately stricter in bounded | `ovf-float-inf-input`, `agg-sum-specials`: general returns inf or NaN, bounded raises an error. |
| NUMERIC range and scale | 29 integer and 9 fractional digits; text and results rounded half away from zero to scale 9 | `rust_decimal`: no scale 9 rounding, 28 significant digits | **Duplicated**, **divergent** | `ovf-numeric-literal-scale` (`NUMERIC '0.0000000001'`: general 0, bounded 1e-10) and `agg-avg-numeric-scale` (general 0, bounded 3.3e-10): **disagree**. A NUMERIC with 29 integer digits cannot be stored in the bounded evaluator at all. |
| Cast to INT64 bounds | Out of range at or beyond 2^63 | Out of range at or beyond 9.2e18 | **Divergent** | `ovf-cast-near-max`: `CAST(9.21e18 AS INT64)` returns a value in general, a runtime error in bounded. |
| Errors | `SAFE.` and `SAFE_CAST` turn runtime errors to NULL; error codes `invalid_argument` and `out_of_range` | Division by zero, overflow, scalar subquery with several rows, bad casts; no codes | **Duplicated** | 4 of 6 error probes agree (3 as errors, messages differ, and `SAFE_DIVIDE`); bounded refuses the 2 analysis errors. |
| Aggregates | Typed `SUM`/`AVG` per input type, NUMERIC and BIGNUMERIC, partial-sum overflow checks, many more aggregates; MIN/MAX mixing NaN and numbers refused | `COUNT`, `COUNTIF`, `SUM`, `AVG`, `MIN`, `MAX`, `LOGICAL_AND`/`OR` with `DISTINCT`; no modifiers | **Duplicated** for the subset; rest **unsupported** in bounded | Integer and string aggregates agree. `agg-count-distinct-close`: general 2, bounded 1 (**disagree**, see 4.4). |
| Grouping, DISTINCT, set operations | Exact keys | 12-significant-digit FLOAT64 keys | **Divergent** | `agg-group-close-floats`, `set-distinct-floats`, `set-intersect-close`: bounded merges 1.0000000000001 and 1.0000000000002 and returns a row BigQuery does not. |
| Ordering | `ORDER BY` with `NULLS FIRST/LAST` defaults, `LIMIT`, windows, `QUALIFY`; results carry `ordered` | Results are bags: `ORDER BY` without `LIMIT` ignored; `LIMIT`, windows and `QUALIFY` refused | **Unsupported** in bounded by design | `ord-order-by`, `ord-nulls-first` agree as bags; `ord-limit` refused. |

### 4.3 Evaluator probe

The probe (`experiments/maintenance-cost/evaluator-probe`) runs 55 queries over five small tables through both evaluators. Each outcome is rows, an error or a refusal. 37 probes also carry the result BigQuery's documentation states plainly; those expectations were written from the documentation and not run against BigQuery.

| Classification | Probes |
| --- | ---: |
| agree (rows) | 28 |
| agree as bags (general result ordered) | 2 |
| agree: both raise an error | 9 |
| bounded evaluator refuses | 6 |
| both refuse | 1 |
| disagree: rows | 6 |
| disagree: error against rows | 3 |

Against the documented results: the general evaluator matches all 37 expectations. The bounded evaluator matches 28, refuses 4 and differs on 5: `ovf-cast-near-max` (E-3) and four probes with one cause, `agg-count-distinct-close`, `agg-group-close-floats`, `set-intersect-close` and `set-distinct-floats` (E-1). The full table is in [`results/evaluator-probe.json`](../experiments/maintenance-cost/results/evaluator-probe.json).

### 4.4 Findings

- **E-1 (probe, confirmed).** The bounded evaluator's `Value::group_key` rounds FLOAT64 to 12 significant digits. `DISTINCT`, `GROUP BY`, `COUNT(DISTINCT)`, `INTERSECT`, `EXCEPT` and the bag comparison of counterexample search (`row_key`, `same_bag`, `bag_difference`) therefore treat distinct doubles as equal. Effect by inspection: inside one query it can produce wrong rows; between two queries it can only hide a difference. A hidden difference makes the search miss a refutation, which leaves a pair `Unknown` or, in the conditional-proof soundness guard, lets a candidate condition pass a check it should fail. Closed-query proofs are not affected: their whitelist admits no FLOAT64 literal. Reach is limited: the search draws FLOAT64 values from 0, 0.5, 1, -1.5, 2.5, the queries' own float and integer literals (at most 14 values), and `synthetic.rs` from a fixed pool of seven (by inspection of `search.rs:float_domain` and `synthetic.rs:FLOATS`). Close values arise from literals that differ beyond 12 digits or from arithmetic in the query. How often that happens on the benchmarks was not measured.
- **E-2 (probe).** The bounded evaluator keeps more than nine fractional digits in the NUMERIC average probe. Its `rust_decimal` representation cannot cover the full NUMERIC range. The two evaluators also disagree on the input literal `NUMERIC '0.0000000001'`. The probes establish a disagreement. Confirm the expected literal and arithmetic behavior independently before changing either implementation.
- **E-3 (probe, confirmed).** `CAST(x AS INT64)` from FLOAT64 is out of range from 9.2e18 in the bounded evaluator instead of 2^63. An error on either side removes a database from the counterexample search, so this can only hide differences.
- **E-4 (by inspection).** The bounded evaluator turns every non-finite FLOAT64 result into an error and refuses every comparison touching NaN. That is conservative for search (a database where either side errors is not a counterexample) but means the search never explores NaN or infinity, which the proof challenge does (#303, `nan_not_lt_vs_ge`).
- **E-5 (by inspection).** The two evaluators share only `kumosql-sql` and `kumosql-core`. In the window they changed independently (0 shared units).

Follow-ups cover [FLOAT64 grouping and bag comparison](https://github.com/wojoe-444/KumoSQL-Rust/issues/366), [NUMERIC scale and range](https://github.com/wojoe-444/KumoSQL-Rust/issues/367) and [INT64 cast boundaries](https://github.com/wojoe-444/KumoSQL-Rust/issues/368). The probe found evaluator disagreements. It did not demonstrate an incorrect public equivalence verdict.

### 4.5 Which checks can catch which bug

A "shared bug" here is a defect in code both sides of a check rely on. Rows are the place a defect could live; columns are the existing checks.

| Defect in | GoogleSQL conformance (#306) | Proof challenge (#303) | Upstream intake | Four-mode witnesses | Prover `soundness.rs` cross-check | `kumosql-checks` differential | Lean replay (opt-in) | DuckDB translation (opt-in) | This probe |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `kumosql-sql` parser or AST (shared by everything) | **Yes**, against upstream expected results, for queries in scope | No: both sides parse with it | No for the bag, yes for the recorded expectation | Partly: recorded bags are independent | No | No | Partly: Lean models semantics, Rust supplies the observation | Partly: DuckDB executes translated text | No |
| General evaluator | **Yes** | Yes, as a false alarm against a correct proof | Yes, against recorded bags | No | No | No | Yes, small fragment | No | Yes, where the bounded evaluator runs |
| Bounded evaluator | No | No (not used) | Yes when it can run, against recorded bags | **Yes**, against recorded bags | **No**: search and the check use the same evaluator | Yes, against `kumosql-facts` reference semantics (INT64, STRING, BOOL, NULL only) | No | No | **Yes** |
| Prover rules and canonical forms | No | **Yes**, on synthetic data with checked premises | Yes, via four-mode scores | Yes | Yes | No | Partly, for proven lemmas | No | No |
| Same mistake made in both evaluators | Only for the general side, via upstream expected results | No | Only via recorded expectations | Only via recorded expectations | No | Only on its subset | Only on its fragment | Only through DuckDB | No: both agree |

Where both sides rely on one implementation:

1. **The parser and AST.** Only the GoogleSQL conformance run (upstream expected results), the hand-recorded witness and intake bags, Lean and DuckDB see past a parser defect. The proof challenge says so in its own documentation.
2. **The bounded evaluator in the prover's self-checks.** `soundness.rs` checks proofs with the same evaluator the search uses, so E-1 to E-3 are invisible to it.
3. **Four-mode loading and scoring** shared by the harness, the proof challenge and intake replay (by inspection of the shared modules).

## 5. Wrappers, adapters and supporting features

### 5.1 Wrappers

| Wrapper | Size (source / tests) | What it owns | Churn after 0.2.0 | Dependencies added | Judgement |
| --- | --- | --- | --- | --- | --- |
| `kumosql` facade | 48 / 13,653 lines | Re-exports every crate; hosts cross-crate harnesses | 3 units, 6 source lines | none | Cheap to keep. Its re-exports make every crate's public API part of the facade's semver surface. |
| `kumosql-cli` | 3,523 / 1,599 | Argument checking, input loading, versioned JSON envelopes and embedded JSON Schemas; the binary and the Python package call the same functions | 7 units, +3,785/-262 | 15 crates (clap), 144 in all | Keep: it is the single command layer. |
| Python `bindings/python` | 588 Rust + 580 Python / 813 (pytest in `wheels.yml`, not in `cargo test`) | One `#[pyfunction]` per command, Python signatures, stubs | 8 units, co-changes with the CLI in 7 | PyO3 (151 in all) | Behavior already delegated to the CLI library; signatures are hand-maintained. |
| `kumosql-mcp` | 18,255 / 6,668 | Stdio JSON-RPC, 26 bounded-answer tools, background index, saved index cache, failure logging | 8 units, +1,241/-131 | none with default workspace features; its own default turns on `bigquery` | The largest wrapper. Most of it is product logic (bounded answers, paging, project index), not glue. |

### 5.2 Supporting features: analysis, evidence or safe change

By inspection of the crate documentation and call sites.

| Feature | Crate | Supports analysis | Produces evidence | Supports a safe change | Notes |
| --- | --- | --- | --- | --- | --- |
| Asset index (`writers`, `readers`, `freshness`, `owner`, `where_defined`, `references`) | `kumosql-assets::asset_index` (11,751 lines) | Yes: impact beyond the warehouse | No | Yes: `rename` plans, applies and checks a table rename everywhere | Used by the CLI, MCP and facade. 6 changing units in the window. |
| BI workbooks (Tableau) | `kumosql-assets::bi_workbook` (about 5,900 lines) | Yes: tables read by workbooks | Partly: patches are verified by re-parsing and diffing | Yes: in-place patches | Pulls `zip`, `roxmltree`, `crc32fast`, `flate2` into the default build. |
| Notebook timelines | `kumosql-assets::notebook_text` | Context only | No | No | Small. |
| Catalog, dry runs, schema fetch, access cache | `kumosql-bq` | Yes: schemas and partitioning for types and pipeline | Yes: dry-run bytes and access checks before a caller spends money | Yes: billing and read-only safeguards | Offline data types drag the RSA and URL stacks (D-4). |
| Data profiles and reconciliation | `kumosql-analysis::data_profile`, `reconcile` | Yes | Yes: saved statistics, containment between profiles | Indirectly | Profiles are saved gzip JSON in the data folder. |
| Incremental fit, table minimizer, project reduction | `kumosql-refactor` | Yes | Partly | Yes: they size and check refactors | Largest refactor modules (3,078, 2,515 and 2,350 lines). |
| Malloy serving | `kumosql-analysis::malloy_serving` (3,799 lines) | Yes | No | No | Changed in 4 units with 3,809 lines: the most churn per unit in analysis. |

## 6. Local caches and outputs

What KumoSQL itself writes, by inspection (nothing is sent anywhere unless the caller configures BigQuery):

| Path | Written by | Control |
| --- | --- | --- |
| Data folder: `KUMOSQL_HOME`, else the platform data folder `/kumosql` | settings and state (`kumosql-core::state`, refused outside KumoSQL commands unless allowed), saved profiles (`data-profiles`), catalog cache, `git-cache` and `snapshots` (pipeline), `data-sources` (refactor), reconciliation equivalences, MCP `state.json` and `ui.log` | `KUMOSQL_HOME`; `KUMOSQL_ALLOW_STATE_WRITES` |
| Cache folder: `KUMOSQL_CACHE_DIR`, else the platform cache folder `/kumosql` | `access-cache.json` (`kumosql-bq`), MCP saved index (`mcp-cache`) | `KUMOSQL_CACHE_DIR` |
| Caller-chosen paths | asset index JSON, patched workbooks, rename apply, refactor outputs | explicit arguments only |

This audit's own outputs: `experiments/maintenance-cost/results/*.json` (committed), cargo logs and the disposable target directory given to `measure-builds.mjs`, `kumosql-home` and `kumosql-cache` beside that target during test runs, and `evaluator-probe/target` when built in place. None is needed after the run.

## 7. Ranked decisions

Each decision keeps independent checks independent (#303, #306). None is irreversible. Savings are estimates from the measurements above; validation is what must pass before and after.

| Rank | Decision | Target | Expected saving | Correctness risk | Validation |
| --- | --- | --- | --- | --- | --- |
| 1 | **Investigate, then fix in place** | E-1 to E-3 in the bounded evaluator: exact FLOAT64 keys (NaNs together, zeros together), NUMERIC scale 9 and the 2^63 cast bound | No size saving. Removes the confirmed divergences | Changing keys can alter candidate witnesses and conditional proof checks. Validate each new witness independently | Probe disagreements drop to zero on these rows; prover soundness, canary, four-mode floors and proof challenge unchanged or explained |
| 2 | **Keep independent** | The two evaluators | None. Merging would save about 2,400 lines | High if merged: the proof challenge (#303) and conformance run (#306) only work because `kumosql-eval` shares no rule or evaluator with the prover. A merged evaluator would let one mistake pass both | Keep `kumosql-eval` out of the prover's normal dependencies (it is a dev-dependency today). Add a cross-evaluator differential run to the prover's own tests, so `soundness.rs` no longer checks the search with itself |
| 3 | **Share narrowly** | Data-only types from `kumosql-bq` (`Field`, `TablePartitioning`, catalog metadata) into a light crate or module, or put RS256 signing and URL building behind a `kumosql-bq` feature | `kumosql-types` 105 to 53 third-party crates, `kumosql-pipeline` 116 to 100; the default consumer 129 to 115 if RS256 signing moves behind a feature | Low: moves types, no logic. Billing and read-only safeguards stay in `kumosql-bq` | `cargo tree` counts before and after; `cargo test --workspace --all-features`; `node docs/check-release.mjs` for the published API |
| 4 | **Investigate** | The four slow soundness and round-trip binaries (B-3), `join_soundness` first (3 tests, 43.5 s) | Up to about 40 s of the 145 s median test time per CI run if the trials split into more `#[test]` functions that libtest runs in parallel; nothing is removed | Low if the trial count, seeds and assertions stay the same. Moving trials to opt-in runs would weaken pull request checks, which #95 asks to preserve | Same trial count and seeds before and after; CI test wall time on several runs |
| 5 | **Keep, then generate** | Python signatures and stubs mirroring the CLI | About 7 of 8 Python-touching units would need no hand edit | Low: behavior already runs through `kumosql_cli`. A generator must keep names and docstrings stable | Python tests in `wheels.yml`; compare generated stubs with the current `_native.pyi` |
| 6 | **Keep** | `kumosql-mcp` as a separate crate behind the facade's `mcp` feature | None: the feature adds no third-party crate and little compile time | Low | n/a |
| 7 | **Investigate** | `bigquery` feature led to 11 first-party recompilations (D-2) | Avoid a near-full rebuild when a developer switches features | Low | Measure how much of the rebuild remains with a separate transport adapter |
| 8 | **Delegate (optional)** | Duplicate major versions (`dirs` 5 to 6) | One duplicate fewer | Low | `cargo tree -d` |
| 9 | **Keep** | Prover churn (C-1) | None directly. It reflects active research, not duplication | n/a | Track untested source-only units in review |

Out of scope by design: telemetry, a mandatory service, and any consolidation that cannot be undone.

## 8. Reproduction

The original measurements used a checkout of `1b2ac90` with the experiment directory added. Run these commands from that checkout's repository root. See the [measurement README](../experiments/maintenance-cost/README.md) for options and local side effects.

```sh
# Dependencies (no compilation; needs the crates in the local Cargo cache)
node experiments/maintenance-cost/measure-deps.mjs --out experiments/maintenance-cost/results/deps.json
cargo tree --locked --offline -p kumosql-types -e normal,build --prune kumosql-bq   # D-4

# Churn
node experiments/maintenance-cost/measure-churn.mjs --from dc8b51f --to 1b2ac90 --out experiments/maintenance-cost/results/churn-since-0.2.0.json
node experiments/maintenance-cost/measure-churn.mjs --to 1b2ac90 --out experiments/maintenance-cost/results/churn-full.json

# Builds and warm tests (dedicated disposable directory; keeps 8 GiB free)
node experiments/maintenance-cost/measure-builds.mjs --target-dir DIR --out builds-consumer.json \
  --steps clean-default,feature-mcp,feature-bigquery
node experiments/maintenance-cost/measure-builds.mjs --target-dir DIR --out builds-workspace.json \
  --steps clean-workspace,tests --reps 3 --incremental 0
node experiments/maintenance-cost/measure-builds.mjs --target-dir DIR --out builds-incremental.json \
  --steps incremental --reps 3

# Existing CI logs (read-only, uses your gh sign-in)
node experiments/maintenance-cost/measure-ci-tests.mjs \
  --runs 49051307725,49051313315,49049040075,49047321473,49046870957,49052927999,49055232916 \
  --out experiments/maintenance-cost/results/ci-tests-ubuntu.json
node experiments/maintenance-cost/measure-ci-tests.mjs --job "test (windows-msvc)" \
  --runs 49047321473,48926846659,48918140414 --out experiments/maintenance-cost/results/ci-tests-windows-msvc.json

# Evaluator probe
cargo run --locked --offline --manifest-path experiments/maintenance-cost/evaluator-probe/Cargo.toml -- \
  --json experiments/maintenance-cost/results/evaluator-probe.json

# Tables quoted above
node experiments/maintenance-cost/summarize.mjs
```

## 9. Limitations

- **Shared host.** Other builds ran on the same machine throughout (host CPU busy share is recorded per step). Clean-build seconds are single runs and noisy; compare them within this table, not with CI.
- **Local measurement limits.** The [workspace supplement](../experiments/maintenance-cost/workspace-timings.md) gives the exact four-job reproduction commands, results and exclusions. Only the SQL touch completed. Disk pressure interrupted the prover touch before the other rebuilds could run. Neither local warm test completed successfully. The seven Ubuntu CI runs mix host variation and small code changes.
- **Consumer inside the workspace.** The default consumer is measured as `-p kumosql` with the workspace lock file. An independent project resolves its own versions and may count a few crates differently.
- **Windows GNU host.** Linux CI (`ubuntu-latest`) and MSVC differ in linker time and platform crates (`windows-sys` counts here).
- **Python and release builds not measured.** PyO3 needs an interpreter; release builds with thin LTO are not part of the developer loop.
- **Churn proxies.** Titles and branches label refactors only when authors say so: "Format and score Dataform SQLX with independent layout verification" counts as refactor-like by its first word. The history is two weeks long and mostly agent-authored, so co-change support is small (3 to 7 units).
- **Probe scope.** 55 hand-written cases, not a generator. The documented expectations were not run against BigQuery. Agreement between the two evaluators is no evidence that either is right.
- **By inspection.** Use sites, caches, the shared-bug matrix and the effect of E-1 on verdicts were read from the source, not executed.
