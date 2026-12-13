# Maintenance-cost measurements (#316)

Measurement support for [the maintenance-cost audit](../../docs/maintenance-cost-audit.md). Nothing here is a workspace member, a dependency of a shipped crate, a CI job or a test gate. Deleting the directory removes it.

## Files

- `measure-deps.mjs`: dependency counts per configuration and per crate, from `cargo tree --locked --offline`. No compilation.
- `measure-builds.mjs`: clean and incremental build times and warm test durations, with a free-disk guard.
- `measure-churn.mjs`: churn by crate and module, co-change pairs and refactor-versus-behavior proxies, from `git log`.
- `measure-ci-tests.mjs`: warm test durations from existing GitHub Actions job logs, read with `gh run view` (starts nothing).
- `summarize.mjs`: prints the recorded results as Markdown tables.
- `evaluator-probe/`: a standalone Cargo project (its own `[workspace]` and lock file, derived from the root `Cargo.lock`) that runs the same edge-case queries through `kumosql-eval` and `kumosql_prover::eval`.
- `results/`: the recorded outputs quoted by the audit.

The scripts use Node.js 18.15 or later and its standard library only. Run them in a checkout of the revision you want to measure. To reproduce the original audit, use the source tree at `1b2ac90` with this experiment directory added. Use `--to 1b2ac90` for the two historical churn measurements even if the checkout is newer.

## Run

From the repository root:

```sh
node experiments/maintenance-cost/measure-deps.mjs --out experiments/maintenance-cost/results/deps.json
node experiments/maintenance-cost/measure-churn.mjs --from dc8b51f --out experiments/maintenance-cost/results/churn-since-0.2.0.json
node experiments/maintenance-cost/measure-churn.mjs --out experiments/maintenance-cost/results/churn-full.json

# Builds: give a dedicated, disposable directory. The consumer steps took about 15 minutes and 2.7 GiB
# on the audit host with -j2; the workspace test build needs considerably more of both.
node experiments/maintenance-cost/measure-builds.mjs --target-dir /scratch/kumo-target --out builds.json \
  --steps clean-default,feature-mcp,feature-bigquery
node experiments/maintenance-cost/measure-builds.mjs --target-dir /scratch/kumo-target --out workspace.json \
  --steps clean-workspace,incremental --reps 2
node experiments/maintenance-cost/measure-builds.mjs --target-dir /scratch/kumo-target --out tests.json \
  --steps tests --reps 3

node experiments/maintenance-cost/measure-ci-tests.mjs --runs RUN_ID,RUN_ID --out experiments/maintenance-cost/results/ci-tests-ubuntu.json

cargo run --locked --offline --manifest-path experiments/maintenance-cost/evaluator-probe/Cargo.toml -- \
  --json experiments/maintenance-cost/results/evaluator-probe.json

node experiments/maintenance-cost/summarize.mjs
```

`measure-builds.mjs` options: `--jobs` (default 2), `--reps` (3), `--clean-reps` (1), `--reserve-gib` (8), `--incremental` (1, the dev default; 0 matches CI) and `--log-dir`.

## Local side effects

- Every cargo call is `--locked --offline`. Fetch the crates once with `cargo fetch --locked` if the local Cargo cache lacks them; that step uses the network.
- `measure-builds.mjs` builds only into `--target-dir`. It writes a marker file there, refuses to empty a non-empty directory without the marker, and empties the directory (keeping the marker) before each clean build. It writes cargo logs to `--log-dir` (default: `maintenance-cost-logs` beside the target) and the summary to `--out`. The summary names those folders `<target-dir>` and `<log-dir>`, so it carries no home path or user name.
- It checks free space before every timed Cargo call (reserve plus 2 GiB) and every 5 seconds during one. It requests termination below the reserve. Concurrent processes can still consume disk space between checks. Failed commands stop the run before the affected step enters the timing summary. Use a fresh output filename for each run. The CPU sample includes other processes on the host.
- It sets `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_TEST_DEBUG=0` (as CI does) and points `KUMOSQL_HOME` and `KUMOSQL_CACHE_DIR` at `kumosql-home` and `kumosql-cache` beside the target, so tests cannot write to your own KumoSQL folders.
- The `incremental` step changes the modification time of five source files. Their contents do not change.
- `measure-churn.mjs` and `measure-deps.mjs` read the repository and the Cargo cache and write only `--out`.
- The evaluator probe uses in-memory tables and writes only `--json`. Its build output goes to `experiments/maintenance-cost/evaluator-probe/target` unless `CARGO_TARGET_DIR` is set.
- `measure-ci-tests.mjs` is the only script that uses the network: it reads run metadata and job logs from GitHub with your existing `gh` sign-in and writes only `--out`.

Only the CI reader requests remote data. It sends the repository and run or job identifiers to GitHub through `gh`. No script sends SQL, reads credentials directly or contacts BigQuery.
