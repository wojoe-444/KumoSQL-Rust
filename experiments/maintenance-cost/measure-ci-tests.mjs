// Warm test durations from existing GitHub Actions logs of the CI workflow (read-only).
//
//   node experiments/maintenance-cost/measure-ci-tests.mjs --runs ID,ID,... [--job "test (ubuntu)"]
//        [--repo OWNER/NAME] [--out FILE]
//
// Network: reads run metadata and job logs with the GitHub CLI (`gh run view`), using the caller's
// own `gh` sign-in. It starts, reruns or cancels nothing and writes only --out.
// CI builds with CARGO_INCREMENTAL=0 and debug info off, with Swatinem/rust-cache restoring
// third-party artifacts, so "build" below is mostly first-party compilation.
import { binaryStats, parseArgs, parseTestOutput, run, stats, writeJson } from "./lib.mjs";

const opts = parseArgs(process.argv.slice(2), { runs: "", job: "test (ubuntu)", repo: "wojoe-444/KumoSQL-Rust", out: "" });
if (!opts.runs) throw new Error("--runs is required");

const ts = (line) => {
  const m = /(\d{4}-\d\d-\d\dT[\d:.]+Z)/.exec(line);
  return m ? Date.parse(m[1]) : null;
};

const runs = [];
for (const id of opts.runs.split(",")) {
  const meta = JSON.parse(run("gh", ["run", "view", id, "-R", opts.repo, "--json", "headSha,headBranch,event,createdAt,jobs"]).stdout);
  const job = meta.jobs.find((j) => j.name === opts.job);
  if (job?.conclusion !== "success") throw new Error(`${id}: missing or unsuccessful job ${opts.job}`);
  const log = run("gh", ["run", "view", "-R", opts.repo, "--job", String(job.databaseId), "--log"]).stdout;
  const lines = log.split(/\r?\n/);
  const clean = (l) => l.replace(/(\x1b|\^\[)\[[0-9;]*m/g, "");
  const finished = lines.map(clean).find((l) => /Finished `test` profile .* in /.test(l));
  const buildText = finished ? /in ((?:\d+m )?[\d.]+s)/.exec(finished)?.[1] : null;
  const toSec = (t) => (t ? t.split(" ").reduce((a, p) => a + (p.endsWith("m") ? +p.slice(0, -1) * 60 : +p.slice(0, -1)), 0) : null);
  const results = lines.filter((l) => /test result:/.test(l));
  const startTests = finished ? ts(finished) : null;
  const endTests = results.length ? ts(results[results.length - 1]) : null;
  const binaries = parseTestOutput(log);
  if (!startTests || !endTests || endTests < startTests || !binaries.length || binaries.some((b) => !b.ok)) {
    throw new Error(`${id}: incomplete or failed test log for ${opts.job}`);
  }
  runs.push({
    run: id,
    job_id: job.databaseId,
    head: meta.headSha.slice(0, 7),
    branch: meta.headBranch,
    event: meta.event,
    created: meta.createdAt,
    conclusion: job.conclusion,
    job_seconds: (Date.parse(job.completedAt) - Date.parse(job.startedAt)) / 1000,
    build_seconds: toSec(buildText),
    test_wall_seconds: startTests && endTests ? (endTests - startTests) / 1000 : null,
    libtest_seconds: Math.round(binaries.reduce((a, b) => a + b.seconds, 0) * 100) / 100,
    binaries,
  });
  const r = runs[runs.length - 1];
  console.log(`${id} ${r.head} ${r.event} job ${r.job_seconds}s build ${r.build_seconds}s tests ${r.test_wall_seconds}s libtest ${r.libtest_seconds}s binaries ${binaries.length}`);
}

const result = {
  source: `GitHub Actions job "${opts.job}" of ${opts.repo}`,
  runs: runs.map(({ binaries, ...r }) => ({ ...r, binaries: binaries.length })),
  job_seconds: stats(runs.map((r) => r.job_seconds)),
  build_seconds: stats(runs.map((r) => r.build_seconds).filter((x) => x !== null)),
  test_wall_seconds: stats(runs.map((r) => r.test_wall_seconds).filter((x) => x !== null)),
  libtest_seconds: stats(runs.map((r) => r.libtest_seconds)),
  binaries: binaryStats(runs.map((r) => r.binaries)),
};
if (opts.out) writeJson(opts.out, result);
console.log(JSON.stringify({ job: result.job_seconds, build: result.build_seconds, tests: result.test_wall_seconds, libtest: result.libtest_seconds }));
