// Shared helpers for the maintenance-cost measurements (#316).
// Node 18.15+ standard library only. Nothing here opens a network connection.
import { spawnSync } from "node:child_process";
import { statfsSync, mkdirSync, writeFileSync } from "node:fs";
import { cpus, totalmem } from "node:os";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..", "..");

export function run(cmd, args, opts = {}) {
  const r = spawnSync(cmd, args, {
    cwd: opts.cwd ?? ROOT,
    env: { ...process.env, ...(opts.env ?? {}) },
    encoding: "utf8",
    maxBuffer: 512 * 1024 * 1024,
  });
  if (r.error) throw r.error;
  if (r.status !== 0 && !opts.allowFail) {
    throw new Error(`${cmd} ${args.join(" ")} exited ${r.status}\n${r.stderr}`);
  }
  return r;
}

export function git(args) {
  return run("git", args).stdout;
}

/** Free bytes on the volume holding `path`. */
export function freeBytes(path) {
  const s = statfsSync(path);
  return s.bavail * s.bsize;
}

export const GiB = 1024 ** 3;

export function parseArgs(argv, defaults) {
  const out = { ...defaults };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith("--")) throw new Error(`unexpected argument ${a}`);
    const key = a.slice(2);
    if (!(key in defaults)) throw new Error(`unknown option ${a}`);
    if (typeof defaults[key] === "boolean") out[key] = true;
    else out[key] = typeof defaults[key] === "number" ? Number(argv[++i]) : argv[++i];
  }
  return out;
}

export function writeJson(path, value) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, JSON.stringify(value, null, 2) + "\n");
}

export function stats(xs) {
  if (!xs.length) return null;
  const s = [...xs].sort((a, b) => a - b);
  const mean = s.reduce((a, b) => a + b, 0) / s.length;
  const sd = Math.sqrt(s.reduce((a, b) => a + (b - mean) ** 2, 0) / Math.max(1, s.length - 1));
  const median = s.length % 2 ? s[(s.length - 1) / 2] : (s[s.length / 2 - 1] + s[s.length / 2]) / 2;
  const r = (x) => Math.round(x * 100) / 100;
  return { n: s.length, min: r(s[0]), median: r(median), max: r(s[s.length - 1]), mean: r(mean), sd: r(sd), cv: mean ? r(sd / mean) : 0 };
}

/** Revision, toolchain and host facts recorded with every result. */
export function provenance() {
  const rustc = run("rustc", ["-vV"]).stdout.trim();
  const cargo = run("cargo", ["-V"]).stdout.trim();
  const host = /host: (.*)/.exec(rustc)?.[1];
  const dirty = git(["status", "--porcelain", "--untracked-files=no"]).trim();
  return {
    revision: git(["rev-parse", "HEAD"]).trim(),
    tracked_changes: dirty ? dirty.split("\n").length : 0,
    rustc: rustc.split("\n")[0],
    cargo,
    host,
    platform: `${process.platform} ${process.arch}`,
    cpus: hostCpus(),
    node: process.version,
    recorded_at: new Date().toISOString(),
  };
}

function hostCpus() {
  const c = cpus();
  return { logical: c.length, model: c[0]?.model?.trim(), memory_gib: Math.round((totalmem() / GiB) * 10) / 10 };
}

/**
 * Parse `cargo test` output (local or a CI log with timestamps and colors): one entry per test
 * binary with its libtest time and counts, plus the build's own "Finished" time when present.
 */
export function parseTestOutput(text) {
  const bins = [];
  let current = null;
  for (const raw of text.split(/\r?\n/)) {
    // Drop ANSI colors (raw, or shown as "^[" by `gh run view --log`) and a CI prefix such as "job\tstep\t2026-01-01T00:00:00.0000000Z ".
    const line = raw.replace(/(\x1b|\^\[)\[[0-9;]*m/g, "").replace(/^.*?\d{4}-\d\d-\d\dT[\d:.]+Z ?/, "");
    let m = /^\s+Running (.+?) \((.*)\)$/.exec(line);
    if (m) {
      const exe = m[2].split(/[\\/]/).pop().replace(/-[0-9a-f]{16}(\.exe)?$/, "");
      // Cargo's build-dir layout names the package: target/debug/build/<package>/<hash>/out/<exe>.
      // Test files with the same name exist in several crates, so keep the package when known.
      const pkg = /build[\\/]([^\\/]+)[\\/][0-9a-f]+[\\/]out[\\/]/.exec(m[2])?.[1];
      current = `${pkg ? `${pkg}::` : ""}${exe} ${m[1]}`;
      continue;
    }
    m = /^\s+Doc-tests (\S+)/.exec(line);
    if (m) {
      current = `${m[1]} doc-tests`;
      continue;
    }
    m = /^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored; .* finished in ([\d.]+)s/.exec(line);
    if (m && current) {
      bins.push({ binary: current, ok: m[1] === "ok", passed: +m[2], failed: +m[3], ignored: +m[4], seconds: +m[5] });
      current = null;
    }
  }
  return bins;
}

/** Per-binary statistics across several parsed runs. */
export function binaryStats(runs) {
  const per = new Map();
  for (const bins of runs) for (const b of bins) per.set(b.binary, [...(per.get(b.binary) ?? []), b]);
  return [...per]
    .map(([binary, bs]) => ({
      binary,
      crate: binary.includes("::") ? binary.split("::")[0] : binary.split(" ")[0].replace(/_/g, "-"),
      tests: bs[0].passed + bs[0].failed,
      ignored: bs[0].ignored,
      runs: bs.length,
      failed_runs: bs.filter((b) => !b.ok).length,
      seconds: stats(bs.map((b) => b.seconds)),
    }))
    .sort((a, b) => b.seconds.median - a.seconds.median);
}
