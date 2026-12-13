#!/usr/bin/env node
// Dependency and build-cost measurements for issue #317 (see README.md).
//
//   node experiments/bq-auth-transport/measure.mjs graph            # dependency graphs only (no compiling)
//   node experiments/bq-auth-transport/measure.mjs build [probe...] # time clean builds (BQ_STUDY_REPEATS runs each)
//   node experiments/bq-auth-transport/measure.mjs check-consumer   # independent consumer checks
//
// Everything runs on this machine. `graph` reads `cargo metadata` for each probe in probes/ with its
// committed Cargo.lock (`--locked`); cargo downloads missing crates into its usual cache the first
// time. `build` compiles each probe once from clean with `-j2`, no debug info and no incremental
// state, into a disposable target folder under the OS temporary directory (or
// $BQ_STUDY_TARGET_ROOT), records the wall time and size, then deletes that folder. It stops before
// a build when the target drive has less than $BQ_STUDY_MIN_FREE_GB (default 8) free.
// Results go to report/graph.json and report/builds.json. No credentials are read and no request
// is made to Google.

import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const probesDir = path.join(here, "probes");
const reportDir = path.join(here, "report");

// Targets whose dependency closure is reported. The host build is always the first.
const TARGETS = [
  "x86_64-unknown-linux-gnu",
  "x86_64-pc-windows-msvc",
  "aarch64-apple-darwin",
];

// Crates whose presence changes how or where a graph builds.
const NATIVE = ["openssl-sys", "openssl", "ring", "aws-lc-sys", "aws-lc-fips-sys", "cmake", "bindgen", "cc"];
const NETWORK = ["reqwest", "ureq", "hyper", "h2", "rustls", "native-tls", "tokio", "hyper-rustls", "hyper-tls"];

function cargo(args, cwd, extraEnv = {}) {
  return execFileSync("cargo", args, {
    cwd,
    env: { ...process.env, ...extraEnv },
    maxBuffer: 512 * 1024 * 1024,
    stdio: ["ignore", "pipe", "pipe"],
  }).toString();
}

function hostTriple() {
  const out = execFileSync("rustc", ["-vV"]).toString();
  return /host: (\S+)/.exec(out)[1];
}

function probes(selected) {
  const all = fs
    .readdirSync(probesDir)
    .filter((name) => fs.existsSync(path.join(probesDir, name, "Cargo.toml")))
    .sort();
  return selected.length ? all.filter((name) => selected.includes(name)) : all;
}

// Packages a probe compiles for `target`: `cargo tree` with normal and build edges (feature
// resolver 2, so optional dependencies count only when a feature turns them on), joined with
// `cargo metadata` for each package's license and declared rust-version.
function closure(dir, target) {
  const meta = JSON.parse(cargo(["metadata", "--locked", "--format-version", "1"], dir));
  const byKey = new Map(meta.packages.map((p) => [`${p.name} ${p.version}`, p]));
  const tree = cargo(
    ["tree", "--locked", "-e", "normal,build", "--target", target, "--prefix", "none", "-f", "{p}"],
    dir,
  );
  const keys = new Set();
  for (const line of tree.split("\n")) {
    const m = /^(\S+) v(\S+)/.exec(line.trim());
    if (m) keys.add(`${m[1]} ${m[2]}`);
  }
  const rootPkg = meta.packages.find((p) => p.id === meta.resolve.root);
  keys.delete(`${rootPkg.name} ${rootPkg.version}`);
  const pkgs = [...keys].map((k) => byKey.get(k));
  const nodes = new Map(meta.resolve.nodes.map((n) => [n.id, n]));
  const byId = new Map(meta.packages.map((p) => [p.id, p]));
  const root = meta.resolve.root;
  const versions = new Map();
  for (const p of pkgs) versions.set(p.name, [...(versions.get(p.name) || []), p.version]);
  const duplicates = [...versions]
    .filter(([, v]) => v.length > 1)
    .map(([name, v]) => `${name} ${v.sort().join(", ")}`)
    .sort();
  const rustVersions = pkgs
    .filter((p) => p.rust_version)
    .map((p) => ({ name: p.name, version: p.version, rust_version: p.rust_version }));
  const cmp = (a, b) => {
    const pa = a.split(".").map(Number);
    const pb = b.split(".").map(Number);
    for (let i = 0; i < 3; i++) if ((pa[i] || 0) !== (pb[i] || 0)) return (pa[i] || 0) - (pb[i] || 0);
    return 0;
  };
  rustVersions.sort((a, b) => cmp(b.rust_version, a.rust_version));
  const licenses = [...new Set(pkgs.map((p) => p.license || "(none)"))].sort();
  const direct = nodes
    .get(root)
    .deps.filter((d) => d.dep_kinds.some((k) => k.kind === null))
    .map((d) => `${byId.get(d.pkg).name} ${byId.get(d.pkg).version}`);
  const result = {
    packages: pkgs.length,
    direct,
    duplicates,
    highest_rust_version: rustVersions[0] || null,
    native: NATIVE.filter((n) => versions.has(n)),
    network: NETWORK.filter((n) => versions.has(n)).map((n) => `${n} ${versions.get(n).join(", ")}`),
    licenses,
  };
  Object.defineProperty(result, "keys", { value: keys, enumerable: false });
  return result;
}

function graph(selected) {
  const host = hostTriple();
  const out = {};
  for (const name of probes(selected)) {
    const dir = path.join(probesDir, name);
    out[name] = {};
    for (const target of [host, ...TARGETS.filter((t) => t !== host)]) {
      out[name][target] = closure(dir, target);
    }
    if (name !== "bq-offline" && out["bq-offline"]) {
      const base = out["bq-offline"][host].keys;
      out[name][host].added_over_bq_offline = [...out[name][host].keys].filter((k) => !base.has(k)).length;
    }
    process.stderr.write(`graph ${name}: ${out[name][host].packages} packages on ${host}\n`);
  }
  return { host, generated_with: execFileSync("cargo", ["-V"]).toString().trim(), probes: out };
}

function freeGb(dir) {
  const stats = fs.statfsSync(dir);
  return (stats.bavail * stats.bsize) / 1e9;
}

function dirSize(dir) {
  let total = 0;
  const walk = (d) => {
    for (const entry of fs.readdirSync(d, { withFileTypes: true })) {
      const p = path.join(d, entry.name);
      if (entry.isDirectory()) walk(p);
      else if (entry.isFile()) total += fs.statSync(p).size;
    }
  };
  if (fs.existsSync(dir)) walk(dir);
  return total;
}

function buildOnce(dir, target) {
  const env = {
    ...process.env,
    CARGO_TARGET_DIR: target,
    CARGO_PROFILE_DEV_DEBUG: "0",
    CARGO_INCREMENTAL: "0",
    CARGO_BUILD_JOBS: "2",
  };
  fs.rmSync(target, { recursive: true, force: true });
  const started = process.hrtime.bigint();
  const run = spawnSync("cargo", ["build", "--locked", "--offline", "-j2", "--lib"], {
    cwd: dir,
    env,
    stdio: ["ignore", "pipe", "pipe"],
    maxBuffer: 256 * 1024 * 1024,
    timeout: 40 * 60 * 1000,
  });
  const seconds = Math.round((Number(process.hrtime.bigint() - started) / 1e9) * 10) / 10;
  const stderr = (run.stderr || "").toString();
  const units = (stderr.match(/^\s*Compiling /gm) || []).length;
  const bytes = dirSize(target);
  fs.rmSync(target, { recursive: true, force: true });
  let failure = null;
  if (run.status !== 0) {
    const failed = [...new Set((stderr.match(/failed to run custom build command for `([^`]+)`/g) || []))];
    failure = {
      class: /ToolNotFound|failed to find tool|program not found/.test(stderr)
        ? "c-toolchain-missing"
        : /could not find|cmake|nasm/i.test(stderr)
          ? "build-tool-missing"
          : "other",
      crates: failed.map((line) => line.replace(/.*`([^`]+)`.*/, "$1")),
    };
  }
  return { ok: run.status === 0, seconds, units, bytes, failure };
}

function build(selected) {
  const root = process.env.BQ_STUDY_TARGET_ROOT || path.join(os.tmpdir(), "kumosql-bq-study-targets");
  const minFree = Number(process.env.BQ_STUDY_MIN_FREE_GB || 8);
  const repeats = Math.max(1, Number(process.env.BQ_STUDY_REPEATS || 1));
  fs.mkdirSync(root, { recursive: true });
  const file = path.join(reportDir, "builds.json");
  const previous = fs.existsSync(file) ? JSON.parse(fs.readFileSync(file)) : { probes: {} };
  const results = previous.probes;
  for (const name of probes(selected)) {
    if (name.startsWith("consumer-")) continue;
    const dir = path.join(probesDir, name);
    const target = path.join(root, name);
    cargo(["fetch", "--locked"], dir);
    const runs = [];
    for (let i = 0; i < repeats; i++) {
      const free = freeGb(root);
      if (free < minFree + 2) {
        throw new Error(`only ${free.toFixed(1)} GB free under ${root}; refusing to build ${name}`);
      }
      const run = buildOnce(dir, target);
      runs.push(run);
      process.stderr.write(`build ${name} #${i + 1}: ${JSON.stringify(run)}\n`);
      if (!run.ok) break; // a failure repeats identically; do not spend more time on it
    }
    const ok = runs.every((r) => r.ok);
    const times = runs.map((r) => r.seconds).sort((a, b) => a - b);
    results[name] = {
      ok,
      runs: times,
      median_seconds: ok ? times[Math.floor((times.length - 1) / 2)] : null,
      compiled_units: runs[0].units,
      target_bytes: Math.max(...runs.map((r) => r.bytes)),
      failure: ok ? null : runs[runs.length - 1].failure,
    };
    fs.mkdirSync(reportDir, { recursive: true });
    fs.writeFileSync(
      file,
      JSON.stringify(
        {
          host: hostTriple(),
          rustc: execFileSync("rustc", ["-V"]).toString().trim(),
          settings:
            "cargo build --locked --offline -j2 --lib; CARGO_PROFILE_DEV_DEBUG=0; CARGO_INCREMENTAL=0; " +
            "clean target per run; crates prefetched; wall time on a shared, busy machine",
          cpus: os.cpus().length,
          probes: results,
        },
        null,
        2,
      ) + "\n",
    );
  }
}

// The default `kumosql` feature set must not pull an HTTPS stack; `bigquery` must.
function checkConsumer() {
  const banned = ["reqwest", "hyper", "hyper-rustls", "hyper-tls", "rustls", "native-tls", "h2", "openssl", "ureq"];
  const host = hostTriple();
  const failures = [];
  for (const target of [host, ...TARGETS]) {
    const plain = closure(path.join(probesDir, "consumer-kumosql-default"), target);
    const found = plain.network.filter((n) => banned.includes(n.split(" ")[0]));
    if (found.length) failures.push(`${target}: default kumosql pulls ${found.join(", ")}`);
    const bq = closure(path.join(probesDir, "consumer-kumosql-bigquery"), target);
    if (!bq.network.some((n) => n.startsWith("reqwest "))) failures.push(`${target}: bigquery feature lost reqwest (control)`);
  }
  if (failures.length) {
    console.error(failures.join("\n"));
    process.exit(1);
  }
  console.log("default kumosql consumer: no HTTPS crates on any checked target; bigquery feature control has reqwest");
}

const [mode, ...rest] = process.argv.slice(2);
if (mode === "graph") {
  fs.mkdirSync(reportDir, { recursive: true });
  fs.writeFileSync(path.join(reportDir, "graph.json"), JSON.stringify(graph(rest), null, 2) + "\n");
} else if (mode === "build") {
  build(rest);
} else if (mode === "check-consumer") {
  checkConsumer();
} else {
  console.error("usage: measure.mjs graph|build|check-consumer [probe...]");
  process.exit(2);
}
