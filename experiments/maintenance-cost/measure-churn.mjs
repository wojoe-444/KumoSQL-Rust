// Churn by crate and module, co-change pairs and refactor-versus-behavior proxies from git history.
//
//   node experiments/maintenance-cost/measure-churn.mjs [--from REV] [--to REV] [--out FILE]
//
// Unit of change: one first-parent commit on the measured branch (a merged pull request, diffed
// against its first parent, or a direct commit). Reads git history only; writes --out.
import { git, parseArgs, provenance, writeJson } from "./lib.mjs";

const opts = parseArgs(process.argv.slice(2), { from: "", to: "HEAD", out: "", "min-support": 3 });

// Paths left out of churn: recorded or generated data, imported archives, lock files, images.
export function excluded(path) {
  if (/(^|\/)(fixtures|testdata|baseline|lineage_goldens|recorded|corpus|manifest|snapshots)\//.test(path)) return "fixture";
  if (/^docs\/upstream\//.test(path)) return "archive";
  if (/\.(lock|png|jpg|svg|tsv|snap)$/.test(path)) return "generated";
  if (/\.json$/.test(path) && !/package\.json$/.test(path)) return "data";
  if (/^crates\/[^/]+\/tests\/.+\.(sql|sqlx|yaml|yml|test|txt|csv)$/.test(path)) return "fixture";
  return null;
}

export function classify(path) {
  const m = /^crates\/([^/]+)\/(src|tests|benches|examples)\/(.*)$/.exec(path);
  if (m) {
    const [, crate, kind, rest] = m;
    if (kind !== "src") return { area: "tests", crate };
    if (!rest.endsWith(".rs")) return { area: "src-data", crate };
    const top = rest.split("/")[0].replace(/\.rs$/, "");
    const module = ["lib", "main", "mod"].includes(top) ? "(root)" : top;
    return { area: "src", crate, module: `${crate}::${module}` };
  }
  if (/^crates\/([^/]+)\//.test(path)) return { area: /\.md$/.test(path) ? "docs" : "manifest", crate: path.split("/")[1] };
  if (/^bindings\/python\//.test(path)) return { area: /\.md$/.test(path) ? "docs" : /\/tests\//.test(path) ? "tests" : "src", crate: "bindings-python", module: "bindings-python" };
  if (/\.md$/.test(path) || /^docs/.test(path) || /^site\//.test(path)) return { area: "docs" };
  if (/^experiments\//.test(path)) return { area: "experiments" };
  if (/^\.github\//.test(path)) return { area: "ci" };
  return { area: "other" };
}

/** Expand git's rename notation `a/{x => y}/b` to the new path. */
function newPath(p) {
  return p.replace(/\{[^{}]* => ([^{}]*)\}/, "$1").replace(/^.* => /, "").replace(/\/\//g, "/");
}

// Matched against the start of the pull request title (merge subjects are generic) and the branch.
const REFACTOR_TITLE = /^(refactor|rename|move|split|extract|decouple|consolidate|deduplicate|dedupe|share|reuse|tidy|clean ?up|simplify|reorgani[sz]e|restructure|format|rustfmt|clippy)\b/i;
const REFACTOR_BRANCH = /^(refactor|chore)\//i;
const RELEASE_TITLE = /^(release|bump|update .* to \d)/i;

/** Pull request title and branch for each first-parent commit. */
function titles(range) {
  const raw = git(["log", "--first-parent", "--format=%H%x1f%s%x1f%b%x1e", range]);
  const out = new Map();
  for (const rec of raw.split("\x1e")) {
    const [sha, subject, body = ""] = rec.replace(/^\s+/, "").split("\x1f");
    if (!sha) continue;
    const m = /^Merge pull request #\d+ from [^/\s]+\/(\S+)/.exec(subject);
    const title = m ? body.split("\n").map((l) => l.trim()).find(Boolean) ?? subject : subject;
    out.set(sha.slice(0, 7), { title, branch: m ? m[1] : "" });
  }
  return out;
}

function load(from, to) {
  const range = from ? `${from}..${to}` : to;
  const raw = git(["log", "--first-parent", "--diff-merges=first-parent", "-M", "--numstat", "--format=@@%H%x09%ad%x09%s", "--date=short", range]);
  const named = titles(range);
  const units = [];
  let u = null;
  for (const line of raw.split("\n")) {
    if (line.startsWith("@@")) {
      const [sha, date, ...subj] = line.slice(2).split("\t");
      const t = named.get(sha.slice(0, 7)) ?? { title: subj.join("\t"), branch: "" };
      u = { sha: sha.slice(0, 7), date, subject: subj.join("\t"), title: t.title, branch: t.branch, files: [] };
      units.push(u);
      continue;
    }
    const m = /^(\d+|-)\t(\d+|-)\t(.+)$/.exec(line);
    if (!m || !u) continue;
    const renamed = m[3].includes(" => ");
    const path = newPath(m[3]);
    u.files.push({ path, add: m[1] === "-" ? 0 : +m[1], del: m[2] === "-" ? 0 : +m[2], renamed });
  }
  return units.reverse();
}

function kindOf(u, kept) {
  const src = kept.filter((f) => f.c.area === "src");
  const tests = kept.filter((f) => f.c.area === "tests");
  const srcAdd = src.reduce((a, f) => a + f.add, 0);
  const srcDel = src.reduce((a, f) => a + f.del, 0);
  if (!src.length) return tests.length ? "tests-only" : kept.some((f) => f.c.area === "docs") ? "docs-only" : "other-only";
  if (RELEASE_TITLE.test(u.title) && srcAdd + srcDel < 50) return "release";
  const renames = src.filter((f) => f.renamed).length;
  const balanced = srcAdd + srcDel > 100 && Math.abs(srcAdd - srcDel) / (srcAdd + srcDel) < 0.15;
  if (REFACTOR_TITLE.test(u.title) || REFACTOR_BRANCH.test(u.branch) || renames >= Math.max(2, src.length / 2) || (balanced && !tests.length)) return "refactor-like";
  // Behavior changes normally carry tests; source-only units stay unclassified.
  return tests.length ? "behavior" : "source-only";
}

function analyse(units) {
  const crates = new Map();
  const modules = new Map();
  const excludedLines = {};
  const kinds = {};
  const crateSets = [];
  const moduleSets = [];
  for (const u of units) {
    const kept = [];
    for (const f of u.files) {
      const ex = excluded(f.path);
      if (ex) {
        excludedLines[ex] = (excludedLines[ex] ?? 0) + f.add + f.del;
        continue;
      }
      kept.push({ ...f, c: classify(f.path) });
    }
    const kind = kindOf(u, kept);
    u.kind = kind;
    kinds[kind] = kinds[kind] ?? { units: 0, src_lines: 0 };
    kinds[kind].units++;
    const touchedCrates = new Set();
    const touchedModules = new Set();
    for (const f of kept) {
      const { crate, area, module } = f.c;
      if (!crate) continue;
      const e = crates.get(crate) ?? { units: new Set(), src_add: 0, src_del: 0, test_add: 0, test_del: 0, doc_lines: 0, by_kind: {} };
      if (area === "src" || area === "src-data") {
        e.src_add += f.add;
        e.src_del += f.del;
        kinds[kind].src_lines += f.add + f.del;
        touchedCrates.add(crate);
      } else if (area === "tests") {
        e.test_add += f.add;
        e.test_del += f.del;
      } else if (area === "docs") e.doc_lines += f.add + f.del;
      e.units.add(u.sha);
      crates.set(crate, e);
      if (module && area === "src") {
        const me = modules.get(module) ?? { units: new Set(), lines: 0 };
        me.units.add(u.sha);
        me.lines += f.add + f.del;
        modules.set(module, me);
        touchedModules.add(module);
      }
    }
    for (const c of touchedCrates) {
      const e = crates.get(c);
      e.by_kind[kind] = (e.by_kind[kind] ?? 0) + 1;
    }
    // Did the same unit also change that crate's tests?
    for (const c of touchedCrates) {
      const e = crates.get(c);
      e.src_units = (e.src_units ?? 0) + 1;
      if (kept.some((f) => f.c.crate === c && f.c.area === "tests")) e.src_units_with_tests = (e.src_units_with_tests ?? 0) + 1;
    }
    crateSets.push([u.sha, [...touchedCrates].sort(), kind]);
    moduleSets.push([u.sha, [...touchedModules].sort(), kind]);
  }
  return { crates, modules, excludedLines, kinds, crateSets, moduleSets };
}

function pairs(sets, minSupport, filter = () => true) {
  const count = new Map();
  const single = new Map();
  for (const [, s, kind] of sets) {
    if (!filter(kind)) continue;
    // Very wide units (imports, sweeping renames) say little about coupling.
    if (s.length > 8) continue;
    for (const a of s) single.set(a, (single.get(a) ?? 0) + 1);
    for (let i = 0; i < s.length; i++) for (let j = i + 1; j < s.length; j++) {
      const k = `${s[i]}|${s[j]}`;
      count.set(k, (count.get(k) ?? 0) + 1);
    }
  }
  return [...count]
    .filter(([, n]) => n >= minSupport)
    .map(([k, n]) => {
      const [a, b] = k.split("|");
      const na = single.get(a), nb = single.get(b);
      return { a, b, together: n, jaccard: Math.round((n / (na + nb - n)) * 100) / 100, a_units: na, b_units: nb };
    })
    .sort((x, y) => y.together - x.together || y.jaccard - x.jaccard);
}

const units = load(opts.from, opts.to);
const { crates, modules, excludedLines, kinds, crateSets, moduleSets } = analyse(units);
const crateRows = [...crates]
  .map(([crate, e]) => ({
    crate,
    units: e.units.size,
    src_units: e.src_units ?? 0,
    src_units_with_tests: e.src_units_with_tests ?? 0,
    src_lines: e.src_add + e.src_del,
    src_add: e.src_add,
    src_del: e.src_del,
    test_lines: e.test_add + e.test_del,
    doc_lines: e.doc_lines,
    src_units_by_kind: e.by_kind,
  }))
  .sort((a, b) => b.src_units - a.src_units || b.src_lines - a.src_lines);
const moduleRows = [...modules]
  .map(([module, e]) => ({ module, units: e.units.size, lines: e.lines }))
  .sort((a, b) => b.units - a.units || b.lines - a.lines);

const ms = opts["min-support"];
const result = {
  provenance: provenance(),
  window: { from: opts.from || "(root)", to: git(["rev-parse", "--short", opts.to]).trim(), first: units[0]?.date, last: units.at(-1)?.date, units: units.length },
  method: {
    unit: "first-parent commit (merged pull request diffed against its first parent, or direct commit)",
    excluded: "fixtures, testdata, baselines, goldens, recorded outputs, corpora, manifests, snapshots, docs/upstream archive, lock files, images, TSV and JSON data, non-Rust files under crates/*/tests",
    kinds: "docs-only / tests-only / other-only: no production source; release: release or dependency-bump title with <50 source lines; refactor-like: pull request title starts with a refactor verb, branch starts with refactor/ or chore/, most source files renamed, or balanced add/delete (>100 lines, within 15%) with no test change; behavior: other source changes that also change tests; source-only: other source changes without tests (unclassified: an untested behavior change or an unlabelled refactor)",
    co_change: `pairs touched in the same unit, units touching more than 8 crates or modules skipped, minimum support ${ms}`,
  },
  excluded_lines: excludedLines,
  kinds,
  crates: crateRows,
  modules: moduleRows.slice(0, 60),
  crate_pairs: pairs(crateSets, ms),
  crate_pairs_behavior_only: pairs(crateSets, ms, (k) => k === "behavior"),
  module_pairs: pairs(moduleSets, ms).slice(0, 60),
  cross_crate_module_pairs: pairs(moduleSets, Math.max(2, ms - 1)).filter((p) => p.a.split("::")[0] !== p.b.split("::")[0]).slice(0, 40),
  units: units.map((u) => ({ sha: u.sha, date: u.date, kind: u.kind, title: u.title })),
};
if (opts.out) writeJson(opts.out, result);
console.log(`window ${result.window.first}..${result.window.last} (${units.length} units); kinds ${JSON.stringify(kinds)}`);
console.log("excluded lines", excludedLines);
for (const r of crateRows) console.log(`${r.crate.padEnd(28)} src units ${String(r.src_units).padStart(3)} (with tests ${String(r.src_units_with_tests).padStart(3)})  src lines ${String(r.src_lines).padStart(6)}  test lines ${String(r.test_lines).padStart(6)}  ${JSON.stringify(r.src_units_by_kind)}`);
