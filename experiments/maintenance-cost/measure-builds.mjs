// Clean and incremental build times and warm test durations, with a free-disk guard.
//
//   node experiments/maintenance-cost/measure-builds.mjs --target-dir DIR [--out FILE]
//        [--steps clean-default,feature-mcp,feature-bigquery,clean-workspace,incremental,tests,timings]
//        [--jobs 2] [--reps 3] [--clean-reps 1] [--reserve-gib 8] [--incremental 1] [--log-dir DIR]
//
// Local side effects: builds into --target-dir only (a dedicated, disposable directory that this
// script marks with `.kumosql-maintenance-cost` and empties before each clean build; it refuses to
// empty a directory without that marker). Writes cargo logs to --log-dir and the summary to --out.
// The "incremental" step changes the modification time of five source files (contents unchanged).
// Tests run offline with KUMOSQL_HOME and KUMOSQL_CACHE_DIR pointed at folders beside the target,
// so nothing lands in the user's own KumoSQL folders. No network: every cargo call is
// `--locked --offline`.
import { spawn } from "node:child_process";
import { existsSync, lstatSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, utimesSync, writeFileSync, openSync, closeSync } from "node:fs";
import { cpus } from "node:os";
import { join, resolve } from "node:path";
import { binaryStats, freeBytes, GiB, parseArgs, parseTestOutput, provenance, ROOT, stats, writeJson } from "./lib.mjs";

const opts = parseArgs(process.argv.slice(2), {
  "target-dir": "",
  out: "",
  "log-dir": "",
  steps: "clean-default,feature-mcp,feature-bigquery,clean-workspace,incremental,tests",
  jobs: 2,
  reps: 3,
  "clean-reps": 1,
  "reserve-gib": 8,
  incremental: 1,
});
if (!opts["target-dir"]) throw new Error("--target-dir is required (use a dedicated, disposable directory)");
for (const key of ["jobs", "reps", "clean-reps", "reserve-gib"]) {
  if (!Number.isSafeInteger(opts[key]) || opts[key] < 1) throw new Error(`--${key} must be a positive integer`);
}
if (![0, 1].includes(opts.incremental)) throw new Error("--incremental must be 0 or 1");
const TARGET = resolve(opts["target-dir"]);
const LOGS = resolve(opts["log-dir"] || join(TARGET, "..", "maintenance-cost-logs"));
const MARKER = join(TARGET, ".kumosql-maintenance-cost");
const MARKER_TEXT = "Disposable build directory for experiments/maintenance-cost. Safe to delete.\n";
const RESERVE = opts["reserve-gib"] * GiB;
mkdirSync(LOGS, { recursive: true });

// Debug info off (as in CI) keeps the target small. Incremental compilation stays at the dev
// default (on) unless --incremental 0 (as in CI), which also leaves out the incremental caches.
const ENV = {
  CARGO_TARGET_DIR: TARGET,
  CARGO_BUILD_JOBS: String(opts.jobs),
  CARGO_PROFILE_DEV_DEBUG: "0",
  CARGO_PROFILE_TEST_DEBUG: "0",
  CARGO_INCREMENTAL: String(opts.incremental),
  CARGO_TERM_COLOR: "never",
  CARGO_TERM_PROGRESS_WHEN: "never",
  // Anything a test saves under the KumoSQL data or cache folder stays next to the target.
  KUMOSQL_HOME: join(TARGET, "..", "kumosql-home"),
  KUMOSQL_CACHE_DIR: join(TARGET, "..", "kumosql-cache"),
};

function checkMarker() {
  if (!lstatSync(TARGET).isDirectory() || !existsSync(MARKER) || !lstatSync(MARKER).isFile()
      || readFileSync(MARKER, "utf8") !== MARKER_TEXT) {
    throw new Error(`refusing to use ${TARGET} without a valid disposable target marker`);
  }
}

function prepareTarget() {
  mkdirSync(TARGET, { recursive: true });
  if (lstatSync(TARGET).isDirectory() && !readdirSync(TARGET).length) {
    writeFileSync(MARKER, MARKER_TEXT, { flag: "wx" });
  }
  checkMarker();
}

function emptyTarget() {
  checkMarker();
  for (const e of readdirSync(TARGET)) if (join(TARGET, e) !== MARKER) rmSync(join(TARGET, e), { recursive: true, force: true });
}

function dirBytes(p) {
  let total = 0;
  const walk = (d) => {
    for (const e of readdirSync(d, { withFileTypes: true })) {
      const f = join(d, e.name);
      if (e.isDirectory()) walk(f);
      else if (e.isFile()) total += statSync(f).size;
    }
  };
  if (existsSync(p)) walk(p);
  return total;
}

const gib = (b) => Math.round((b / GiB) * 100) / 100;

/** Busy share of all logical CPUs since the previous sample (other processes included). */
function cpuSampler() {
  const snap = () => cpus().reduce((a, c) => { const t = c.times; a.busy += t.user + t.nice + t.sys + t.irq; a.all += t.user + t.nice + t.sys + t.irq + t.idle; return a; }, { busy: 0, all: 0 });
  let prev = snap();
  const samples = [];
  return {
    sample() { const now = snap(); const all = now.all - prev.all; if (all > 0) samples.push((now.busy - prev.busy) / all); prev = now; },
    mean() { return samples.length ? Math.round((samples.reduce((a, b) => a + b, 0) / samples.length) * 100) : null; },
  };
}
let logSeq = 0;

/** Run cargo with stdout and stderr in one log file; stop it if free space drops below the reserve. */
function cargo(label, args) {
  const free0 = freeBytes(TARGET);
  if (free0 < RESERVE + 2 * GiB) throw new Error(`only ${gib(free0)} GiB free before ${label}; reserve is ${gib(RESERVE)} GiB plus 2 GiB headroom`);
  const log = join(LOGS, `${String(++logSeq).padStart(2, "0")}-${label}.log`);
  const fd = openSync(log, "w");
  const full = [...args.slice(0, 1), "--locked", "--offline", ...args.slice(1)];
  return new Promise((done, fail) => {
    const t0 = process.hrtime.bigint();
    const child = spawn("cargo", full, { cwd: ROOT, env: { ...process.env, ...ENV }, stdio: ["ignore", fd, fd] });
    let minFree = free0;
    const load = cpuSampler();
    let aborted = false;
    const timer = setInterval(() => {
      load.sample();
      const f = freeBytes(TARGET);
      minFree = Math.min(minFree, f);
      if (f < RESERVE && !aborted) {
        aborted = true;
        child.kill();
      }
    }, 5000);
    child.once("error", fail);
    child.once("close", (code, signal) => {
      clearInterval(timer);
      closeSync(fd);
      const seconds = Number(process.hrtime.bigint() - t0) / 1e9;
      const rec = { label, command: `cargo ${full.join(" ")}`, seconds: Math.round(seconds * 100) / 100, exit: code, min_free_gib: gib(minFree), host_cpu_busy_pct: load.mean(), log };
      console.log(`${label.padEnd(34)} ${rec.seconds.toFixed(1).padStart(8)} s  exit ${code}  min free ${rec.min_free_gib} GiB  host CPU ${rec.host_cpu_busy_pct}%`);
      if (aborted) return fail(new Error(`stopped ${label}: free space fell below the ${gib(RESERVE)} GiB reserve`));
      if (code !== 0) return fail(new Error(`${label}: cargo failed (${signal ?? code}), see ${log}`));
      done(rec);
    });
  });
}

/** Per-unit compile times from the newest cargo --timings HTML report (stable cargo embeds UNIT_DATA). */
function timingFiles() {
  const dir = join(TARGET, "cargo-timings");
  return existsSync(dir) ? readdirSync(dir).filter((f) => /^cargo-timing-.*\.html$/.test(f)).sort().map((f) => join(dir, f)) : [];
}

function latestTimings() {
  const files = timingFiles();
  return files.length ? parseTimings(files[files.length - 1]) : null;
}

function parseTimings(file) {
  const html = readFileSync(file, "utf8");
  const m = /const UNIT_DATA = (\[[\s\S]*?\]);\s*\n/.exec(html);
  if (!m) return null;
  const units = JSON.parse(m[1]);
  const per = new Map();
  for (const u of units) {
    const first = /^kumosql/.test(u.name);
    const key = `${u.name}${u.target && u.target.trim() ? ` ${u.target.trim()}` : ""}`;
    const crateKey = first ? u.name : "(third-party)";
    const e = per.get(crateKey) ?? { units: 0, seconds: 0, slowest: [] };
    e.units++;
    e.seconds += u.duration;
    e.slowest.push([key, Math.round(u.duration * 10) / 10]);
    per.set(crateKey, e);
  }
  const out = {};
  for (const [k, e] of [...per].sort((a, b) => b[1].seconds - a[1].seconds)) {
    e.slowest.sort((a, b) => b[1] - a[1]);
    out[k] = { units: e.units, unit_seconds: Math.round(e.seconds * 10) / 10, slowest: e.slowest.slice(0, 3) };
  }
  return { units: units.length, sum_unit_seconds: Math.round(units.reduce((a, u) => a + u.duration, 0)), per_crate: out };
}

function parseTests(log) {
  return parseTestOutput(readFileSync(log, "utf8"));
}

function touch(rel) {
  const p = join(ROOT, rel);
  const now = new Date();
  utimesSync(p, now, now);
}

const TOUCH = [
  ["kumosql-sql (root of the graph)", "crates/kumosql-sql/src/lib.rs"],
  ["kumosql-prover", "crates/kumosql-prover/src/lib.rs"],
  ["kumosql-eval", "crates/kumosql-eval/src/lib.rs"],
  ["kumosql-mcp (wrapper)", "crates/kumosql-mcp/src/lib.rs"],
  ["kumosql-cli (leaf binary)", "crates/kumosql-cli/src/main.rs"],
];

const WORKSPACE_TEST_BUILD = ["test", "--workspace", "--all-features", "--no-run"];
const steps = new Set(opts.steps.split(","));
const result = {
  provenance: provenance(),
  settings: { jobs: opts.jobs, reps: opts.reps, clean_reps: opts["clean-reps"], reserve_gib: opts["reserve-gib"], env: ENV, profile: `dev/test, debuginfo 0, incremental ${opts.incremental ? "on (cargo default)" : "off (as in CI)"}` },
  free_gib_at_start: gib(freeBytes(ROOT)),
  steps: {},
};
// Saved results name local folders by placeholder, so they carry no user name or home path.
const redact = (value) =>
  JSON.parse(
    JSON.stringify(value, (_key, v) =>
      typeof v === "string" ? v.split(LOGS).join("<log-dir>").split(TARGET).join("<target-dir>").split(resolve(TARGET, "..")).join("<target-dir>/..") : v,
    ),
  );
const save = () => opts.out && writeJson(opts.out, redact(result));

prepareTarget();

// Re-read every saved --timings report in the target (for example after changing the parser).
if (steps.has("timings")) {
  result.steps.timings = timingFiles().map((f) => ({ file: f, ...parseTimings(f) }));
  save();
}

async function cleanBuild(id, args) {
  const runs = [];
  for (let i = 0; i < opts["clean-reps"]; i++) {
    emptyTarget();
    const rec = await cargo(`${id}-${i + 1}`, [...args, "--timings"]);
    rec.timings = latestTimings();
    rec.target_gib = gib(dirBytes(TARGET));
    runs.push(rec);
  }
  result.steps[id] = { runs, seconds: stats(runs.map((r) => r.seconds)) };
  save();
}

if (steps.has("clean-default")) await cleanBuild("clean-default", ["build", "-p", "kumosql"]);

// Features measured as additions on top of the warm default build above.
for (const [id, feat] of [["feature-mcp", "mcp"], ["feature-bigquery", "bigquery"]]) {
  if (!steps.has(id)) continue;
  const rec = await cargo(id, ["build", "-p", "kumosql", "--features", feat, "--timings"]);
  rec.timings = latestTimings();
  rec.target_gib = gib(dirBytes(TARGET));
  result.steps[id] = { runs: [rec], note: "after the default build, without cleaning" };
  save();
}

if (steps.has("clean-workspace")) await cleanBuild("clean-workspace", WORKSPACE_TEST_BUILD);

if (steps.has("incremental")) {
  await cargo("incremental-warmup", WORKSPACE_TEST_BUILD);
  const scen = {};
  for (const [name, file] of TOUCH) {
    const runs = [];
    for (let i = 0; i < opts.reps; i++) {
      touch(file);
      const rec = await cargo(`touch-${name.split(" ")[0]}-${i + 1}`, WORKSPACE_TEST_BUILD);
      runs.push(rec);
    }
    scen[name] = { file, command: runs[0].command, runs: runs.map((r) => r.seconds), seconds: stats(runs.map((r) => r.seconds)) };
    result.steps.incremental = scen;
    save();
  }
  // Same touch, default consumer only (what a library user's own rebuild costs after a path edit).
  const runs = [];
  await cargo("consumer-warmup", ["build", "-p", "kumosql"]);
  for (let i = 0; i < opts.reps; i++) {
    touch(TOUCH[0][1]);
    runs.push(await cargo(`consumer-touch-sql-${i + 1}`, ["build", "-p", "kumosql"]));
  }
  scen["consumer build after kumosql-sql touch"] = { file: TOUCH[0][1], command: runs[0].command, runs: runs.map((r) => r.seconds), seconds: stats(runs.map((r) => r.seconds)) };
  save();
}

if (steps.has("tests")) {
  await cargo("tests-warmup-build", WORKSPACE_TEST_BUILD);
  const runs = [];
  for (let i = 0; i < opts.reps; i++) {
    const rec = await cargo(`tests-${i + 1}`, ["test", "--workspace", "--all-features", "--no-fail-fast"]);
    rec.binaries = parseTests(rec.log);
    if (!rec.binaries.length || rec.binaries.some((b) => !b.ok)) {
      throw new Error(`no complete passing test sample in ${rec.log}`);
    }
    runs.push(rec);
  }
  const binaries = binaryStats(runs.map((r) => r.binaries));
  result.steps.tests = {
    wall_seconds: stats(runs.map((r) => r.seconds)),
    libtest_seconds: stats(runs.map((r) => r.binaries.reduce((a, b) => a + b.seconds, 0))),
    doc_test_seconds: stats(runs.map((r) => r.binaries.filter((b) => b.binary.endsWith("doc-tests")).reduce((a, b) => a + b.seconds, 0))),
    exits: runs.map((r) => r.exit),
    binaries,
  };
  save();
}

result.free_gib_at_end = gib(freeBytes(ROOT));
result.target_gib_at_end = gib(dirBytes(TARGET));
save();
console.log(`done; target ${result.target_gib_at_end} GiB, free ${result.free_gib_at_end} GiB`);
