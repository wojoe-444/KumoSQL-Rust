// Render the recorded results as Markdown tables (what docs/maintenance-cost-audit.md quotes).
//
//   node experiments/maintenance-cost/summarize.mjs [--results DIR]
//
// Reads results/*.json only.
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { parseArgs, ROOT } from "./lib.mjs";

const opts = parseArgs(process.argv.slice(2), { results: join(ROOT, "experiments", "maintenance-cost", "results") });
const load = (name) => {
  const p = join(opts.results, name);
  return existsSync(p) ? JSON.parse(readFileSync(p, "utf8")) : null;
};
const table = (head, rows) => [`| ${head.join(" | ")} |`, `| ${head.map(() => "---").join(" | ")} |`, ...rows.map((r) => `| ${r.join(" | ")} |`)].join("\n");
const out = [];

const deps = load("deps.json");
if (deps) {
  out.push("### Dependencies by configuration\n");
  out.push(table(["Configuration", "First-party", "Third-party", "Direct third-party", "Proc-macro", "Duplicated names"],
    deps.configs.map((c) => [c.id, c.first_party.length, c.third_party_total, c.third_party_direct, c.proc_macros, c.duplicates.map((d) => `${d.name} ${d.versions.join("/")}`).join(", ") || "none"])));
  out.push("\n### Dependencies by crate (own default features)\n");
  out.push(table(["Crate", "First-party deps", "Own direct third-party", "Third-party total", "With dev-deps"],
    deps.per_crate.map((c) => [c.crate, c.first_party_deps.length, c.own_third_party_direct, c.third_party_total, c.third_party_total_with_dev])));
}

const files = existsSync(opts.results) ? readdirSync(opts.results).sort() : [];
for (const name of files.filter((n) => /^builds-.*\.json$/.test(n))) {
  const b = load(name);
  if (!b) continue;
  out.push(`\n### ${name}\n`);
  out.push(`Settings: ${JSON.stringify(b.settings)}\n`);
  const rows = [];
  for (const [id, s] of Object.entries(b.steps)) {
    if (s.runs && s.runs[0]?.seconds !== undefined && typeof s.runs[0] === "object") {
      for (const r of s.runs) rows.push([id, r.seconds, r.host_cpu_busy_pct ?? "n/a", r.target_gib ?? "", r.timings ? r.timings.units : ""]);
    }
  }
  if (rows.length) out.push(table(["Step", "Seconds", "Host CPU busy %", "Target GiB", "Units compiled"], rows));
  for (const [id, s] of Object.entries(b.steps)) {
    const t = s.runs?.[0]?.timings;
    if (!t) continue;
    out.push(`\n#### Compile time by crate: ${id} (sum of unit durations ${t.sum_unit_seconds} s across ${t.units} units)\n`);
    out.push(table(["Crate", "Units", "Unit seconds", "Slowest units"], Object.entries(t.per_crate).map(([k, v]) => [k, v.units, v.unit_seconds, v.slowest.map(([n, sec]) => `${n} ${sec}s`).join("; ")])));
  }
  if (b.steps.incremental) {
    out.push("\n#### Incremental rebuilds (touch, contents unchanged)\n");
    out.push(table(["Touched", "Runs (s)", "Median", "CV"], Object.entries(b.steps.incremental).map(([k, v]) => [k, v.runs.join(", "), v.seconds.median, v.seconds.cv])));
  }
  if (b.steps.tests) {
    const t = b.steps.tests;
    out.push(`\n#### Warm tests\n\nWall: ${JSON.stringify(t.wall_seconds)}; libtest sum: ${JSON.stringify(t.libtest_seconds)}; doc-tests: ${JSON.stringify(t.doc_test_seconds)}; exits ${t.exits.join(",")}\n`);
    const byCrate = new Map();
    for (const bin of t.binaries) {
      const e = byCrate.get(bin.crate) ?? { bins: 0, tests: 0, ignored: 0, median: 0, failed: 0 };
      e.bins++;
      e.tests += bin.tests;
      e.ignored += bin.ignored;
      e.median += bin.seconds.median;
      e.failed += bin.failed_runs;
      byCrate.set(bin.crate, e);
    }
    out.push(table(["Crate", "Binaries", "Tests", "Ignored", "Sum of median seconds", "Failed runs"],
      [...byCrate].sort((a, b) => b[1].median - a[1].median).map(([k, e]) => [k, e.bins, e.tests, e.ignored, Math.round(e.median * 100) / 100, e.failed])));
    out.push("\nSlowest binaries:\n");
    out.push(table(["Binary", "Tests", "Median s", "Min", "Max", "CV"], t.binaries.slice(0, 15).map((x) => [x.binary, x.tests, x.seconds.median, x.seconds.min, x.seconds.max, x.seconds.cv])));
  }
}

for (const name of ["churn-since-0.2.0.json", "churn-full.json"]) {
  const c = load(name);
  if (!c) continue;
  out.push(`\n### Churn ${c.window.from}..${c.window.to} (${c.window.first} to ${c.window.last}, ${c.window.units} units)\n`);
  out.push(`Unit kinds: ${Object.entries(c.kinds).map(([k, v]) => `${k} ${v.units} (${v.src_lines} source lines)`).join("; ")}. Excluded lines: ${JSON.stringify(c.excluded_lines)}\n`);
  out.push(table(["Crate", "Source units", "With tests", "Source +/-", "Test lines", "Kinds"],
    c.crates.filter((r) => r.src_units).map((r) => [r.crate, r.src_units, r.src_units_with_tests, `+${r.src_add}/-${r.src_del}`, r.test_lines, Object.entries(r.src_units_by_kind).map(([k, v]) => `${k} ${v}`).join(", ")])));
  out.push("\nCrate pairs changed together:\n");
  out.push(table(["A", "B", "Together", "Jaccard", "A units", "B units"], c.crate_pairs.slice(0, 12).map((p) => [p.a, p.b, p.together, p.jaccard, p.a_units, p.b_units])));
  out.push("\nModules changed most often:\n");
  out.push(table(["Module", "Units", "Lines"], c.modules.slice(0, 15).map((m) => [m.module, m.units, m.lines])));
  out.push("\nModule pairs (same crate or across crates):\n");
  out.push(table(["A", "B", "Together", "Jaccard"], [...c.module_pairs.slice(0, 10), ...c.cross_crate_module_pairs.slice(0, 8)].map((p) => [p.a, p.b, p.together, p.jaccard])));
}

for (const name of files.filter((n) => /^ci-tests-.*\.json$/.test(n))) {
  const c = load(name);
  out.push(`\n### ${c.source}\n`);
  out.push(table(["Run", "Head", "Event", "Job s", "Build s", "Test wall s", "Libtest s", "Binaries"], c.runs.map((r) => [r.run, r.head, r.event, r.job_seconds, r.build_seconds, r.test_wall_seconds, r.libtest_seconds, r.binaries])));
  out.push(`\nJob ${JSON.stringify(c.job_seconds)}; build ${JSON.stringify(c.build_seconds)}; test wall ${JSON.stringify(c.test_wall_seconds)}; libtest ${JSON.stringify(c.libtest_seconds)}\n`);
  const byCrate = new Map();
  for (const b of c.binaries) {
    const e = byCrate.get(b.crate) ?? { bins: 0, tests: 0, median: 0, max: 0 };
    e.bins++;
    e.tests += b.tests;
    e.median += b.seconds.median;
    e.max += b.seconds.max;
    byCrate.set(b.crate, e);
  }
  out.push(table(["Crate", "Binaries", "Tests", "Sum of medians s", "Sum of maxima s"], [...byCrate].sort((a, b) => b[1].median - a[1].median).map(([k, e]) => [k, e.bins, e.tests, e.median.toFixed(1), e.max.toFixed(1)])));
  out.push("\nSlowest binaries:\n");
  out.push(table(["Binary", "Runs", "Tests", "Median s", "Min", "Max", "CV"], c.binaries.slice(0, 12).map((x) => [x.binary, x.runs, x.tests, x.seconds.median, x.seconds.min, x.seconds.max, x.seconds.cv])));
}

const probe = load("evaluator-probe.json");
if (probe) {
  out.push("\n### Evaluator probe\n");
  out.push(`Counts: ${JSON.stringify(probe.counts)}\n`);
  out.push(table(["Probe", "Area", "kumosql-eval", "prover eval", "Classification", "eval vs docs", "prover vs docs"],
    probe.probes.map((p) => [p.id, p.area, p.general.replace(/\|/g, "\\|").slice(0, 70), p.prover.replace(/\|/g, "\\|").slice(0, 70), p.classification, p.general_vs_docs, p.prover_vs_docs])));
}

console.log(out.join("\n"));
