# Workspace build and test timings (#316, supplement)

Local measurements of the workspace test build that [the maintenance-cost audit](../../docs/maintenance-cost-audit.md) (section 2.2) could not finish: a clean `cargo test --workspace --all-features --no-run`, warm test runs and touch-triggered incremental rebuilds. These results add to the audit. They do not replace its consumer-build or CI figures.

Results:

- [`results/builds-workspace-clean.json`](results/builds-workspace-clean.json): clean build
- [`results/builds-workspace-tests.json`](results/builds-workspace-tests.json): warm tests
- [`results/builds-workspace-incremental.json`](results/builds-workspace-incremental.json): incremental rebuilds

`node experiments/maintenance-cost/summarize.mjs` renders all three.

## Setup

| | |
| --- | --- |
| Revision | `014f4d4` (audit baseline `1b2ac90` plus the audit files only), no tracked changes |
| Toolchain | rustc 1.100.1 (20ddd0171 2026-11-25), cargo 1.100.1, host `x86_64-pc-windows-gnu` |
| Host | Windows 11, AMD Ryzen 7 7700X (8 cores, 16 logical CPUs), 31 GiB RAM, one NVMe volume shared with other work |
| Cargo | `--locked --offline`, `-j 4`, `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0` (as in CI), `CARGO_INCREMENTAL=1` (the dev default) |
| Target | One dedicated, disposable target directory, reused across the three steps in order: clean build, then warm tests, then incremental rebuilds |
| Disk guard | `--reserve-gib 12`: the script refuses to start cargo with less than 14 GiB free and stops cargo if free space drops below 12 GiB |
| Validity | Every cargo exit status and the presence of cargo's `Finished` line were checked in the logs. `measure-builds.mjs` records the exit status but does not fail on it. |

The audit's consumer builds used `-j 2`, so compare them with these figures only roughly.

## Clean workspace test build

`cargo test --locked --offline --workspace --all-features --no-run --timings`, one run:

| Wall | Exit | Units | Sum of unit times | Target size | Host CPU busy |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 994.5 s (16 m 35 s) | 0 | 502 | 3,836 s | 16.7 GiB | 42 % |

Compile time by group (sum of unit durations, seconds):

| Group | Units | Unit seconds | Slowest units |
| --- | ---: | ---: | --- |
| third-party | 277 | 1,333 | `windows-sys` 52, `indexmap` 33, `syn` 33 |
| `kumosql-analysis` | 27 | 336 | library 67, `joinorder_stats_file` test 21, `data_profile` test 20 |
| `kumosql-pipeline` | 23 | 330 | library 97, unit tests 44, `malloy_check` test 17 |
| `kumosql-prover` | 34 | 271 | unit tests 43, library 39, `tiny_database_rules` test 24 |
| `kumosql-mcp` | 13 | 221 | `dataform_logs_bench` 30, `site_data` 29, `parsecheck_sqlx` 29 (tests) |
| `kumosql-refactor` | 14 | 220 | library 38, `incremental_fit` test 22, `scopes_and_catalogs` test 19 |
| `kumosql-sql` | 11 | 162 | library 111, unit tests 12 |
| `kumosql-rewrite` | 15 | 147 | library 38, `ternary_partition` test 20 |
| `kumosql-types` | 12 | 141 | library 51, unit tests 17, `googlesql_types` test 17 |
| `kumosql-assets` | 10 | 124 | unit tests 34, library 22 |
| `kumosql-eval` | 7 | 122 | library 74, unit tests 25 |
| `kumosql-contracts` | 10 | 120 | library 29 |
| others | 49 | 310 | `kumosql-facts` 72, `kumosql-bq` 52, `kumosql-googlesql-fixtures` 50, `kumosql-duckdb` 49, facade `kumosql` 42, `kumosql-cli` 26, `kumosql-checks` 14, `kumosql-core` 5 |

First-party units account for about 2,500 of the 3,836 unit seconds. Test targets (about 200 test executables, each linked separately) are a large share of that, alongside the libraries themselves. With `-j 4` and a busy host, the wall time is about a quarter of the unit sum.

A no-op rebuild of the warm workspace (nothing recompiled) took 5 to 7 s, which is cargo's fingerprint check over 502 units.

## Warm tests

`cargo test --locked --offline --workspace --all-features --no-fail-fast` after a no-op warm-up build, two runs:

| Run | Wall | Exit | Sum of libtest times | Of which doc-tests | Wall minus libtest |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 1,457.9 s | 101 | 415.5 s | 220.7 s | 1,042 s |
| 2 | 785.0 s | 101 | 337.6 s | 103.4 s | 447 s |

Both exits are 101 because of one test binary, described below. All 218 other result sets (test binaries and per-crate doc-tests) passed in both runs: 2,921 tests, none failed.

Libtest time by crate, sum of per-binary medians over the two runs (seconds): `kumosql-facts` 70.7, `kumosql-refactor` 63.7 (50.8 of it doc-tests), facade `kumosql` 62.2, `kumosql-pipeline` 41.0, `kumosql-mcp` 32.0, `kumosql-checks` 29.8, `kumosql-rewrite` 22.4, `kumosql-prover` 14.3, `kumosql-contracts` 9.5, every other crate under 7.

Slowest binaries (median of 2, seconds): `kumosql_refactor` doc-tests 50.8, `kumosql-facts::join_soundness` 49.1, facade `kumosql` doc-tests 36.4 (8.2 and 64.6), `kumosql_checks` doc-tests 19.8 (2.8 and 36.8), `kumosql_pipeline` doc-tests 15.3, `kumosql-rewrite::ternary_partition` 14.5, `kumosql-facts::propagation_soundness` 13.4, `kumosql-checks::differential` 9.9.

What the figures show:

- **Most local wall time is outside libtest.** Run 1 spent 1,042 s outside the libtest timers across about 200 test executables and 19 doc-test crates. Run 2, with the same binaries, spent 447 s. Libtest time itself was close between runs (CV 0.15). The fall in overhead from run 1 to run 2 is consistent with first-launch costs of freshly linked executables on this host, such as on-access scanning. That cause was not isolated.
- **Doc-tests are expensive locally.** They take 103 to 221 s here, against 3.8 s in the audit's CI figures, because each doc-test is compiled and linked against the workspace libraries during the test run. The facade and `kumosql_checks` doc-tests vary most between runs.
- **Libtest sums are about 2.3 to 2.9 times CI's Ubuntu median** (145 s). The local run is on Windows GNU with `-j 4` on a shared host, and includes local doc-test compilation.

### `kumosql-cli::commands` crashes locally

In both runs, the `kumosql-cli` integration test binary `tests/commands.rs` exited with `0xc0000005` (`STATUS_ACCESS_VIOLATION`) before reporting any test. It is the largest test executable (about 165 MiB). A separate diagnostic build of the same binary (`-p kumosql-cli --test commands`, not part of any timing) crashes the same way even with `--list`, so the crash happens at process start, before any test code runs. The same 41 tests pass in the audit's windows-msvc CI runs ([`results/ci-tests-windows-msvc.json`](results/ci-tests-windows-msvc.json)) and Ubuntu runs. This points to the local `x86_64-pc-windows-gnu` toolchain or linker, not the tests. The cause remains open in [#371](https://github.com/wojoe-444/KumoSQL-Rust/issues/371). The binary contributes no libtest time to the figures above, and the wall times include its crash.

## Incremental rebuilds

`cargo test --locked --offline --workspace --all-features --no-run` after changing the modification time (not the contents) of one source file, starting from a warm, no-op build:

| Touched file | Runs | Seconds | Exit | Crates recompiled | Status |
| --- | ---: | ---: | ---: | --- | --- |
| `crates/kumosql-sql/src/lib.rs` (root of the graph) | 1 | 565.4 | 0 | 15 first-party crates: every one except `kumosql-core`, `kumosql-bq`, `kumosql-facts` and `kumosql-googlesql-fixtures`, with their test targets. | valid |
| `crates/kumosql-prover/src/lib.rs` | — | (stopped at 234.5 s) | killed | 10 crates had started | **not valid**: the disk guard stopped cargo |
| `kumosql-eval`, `kumosql-mcp`, `kumosql-cli`, consumer `-p kumosql` after a `kumosql-sql` touch | — | — | — | — | not run |

Touching the root crate costs about 57 % of a clean workspace test build (565 s of 994 s), because 15 of the 19 first-party crates and their test targets are rebuilt. Cargo reused four first-party crates along with the third-party dependencies.

Free space on the shared volume fell from 82 GiB at the start to 12 GiB during the incremental step. The target directory stayed at 16.7 to 18 GiB; the rest of the drop came from other processes on the host. The guard stopped the `kumosql-prover` rebuild when free space fell below the 12 GiB reserve. The remaining scenarios were not attempted because free space stayed at the reserve.

## Caveats

- **Single runs.** One clean build, one valid touch rebuild and two warm test runs. The host was shared with other builds throughout (host CPU busy 27 to 49 % during steps). Treat the numbers as one host's order of magnitude, not a benchmark.
- **Order dependence.** All steps share one target directory, in the order clean build, warm tests, incremental. Between the warm tests and the incremental step, a diagnostic build of `kumosql-cli`'s `commands` test with package-only features added artifacts to the same directory. The incremental warm-up afterwards was still a no-op (5.1 s, nothing compiled).
- **Windows GNU toolchain.** CI uses Ubuntu and windows-msvc. Link times and the `commands` crash may be specific to `x86_64-pc-windows-gnu`.
- **Concurrent cargo processes.** Other cargo builds on the host shared the Cargo package cache. The clean build printed nothing for about a minute after starting; the cause was not checked.

## Reproduce

From the repository root, with the crates already in the local Cargo cache (`cargo fetch --locked` once, which uses the network), and a dedicated, empty `DIR` on a volume with at least 35 GiB free:

```sh
node experiments/maintenance-cost/measure-builds.mjs --target-dir DIR/target --log-dir DIR/logs-clean \
  --out experiments/maintenance-cost/results/builds-workspace-clean.json \
  --steps clean-workspace --jobs 4 --reserve-gib 12 --incremental 1
node experiments/maintenance-cost/measure-builds.mjs --target-dir DIR/target --log-dir DIR/logs-tests \
  --out experiments/maintenance-cost/results/builds-workspace-tests.json \
  --steps tests --reps 2 --jobs 4 --reserve-gib 12 --incremental 1
node experiments/maintenance-cost/measure-builds.mjs --target-dir DIR/target --log-dir DIR/logs-incr \
  --out experiments/maintenance-cost/results/builds-workspace-incremental.json \
  --steps incremental --reps 1 --jobs 4 --reserve-gib 12 --incremental 1
```

Running warm tests before the incremental step means a disk-guard stop during the long incremental step loses less. Use a separate `--log-dir` per invocation: log numbering restarts with each one. Check each log for cargo's `Finished` line and each step's `exit` before using a figure. The script saves non-zero exits for build and test runs. Incremental results keep seconds only, so verify those exit codes in the logs. Delete `DIR` afterwards.
