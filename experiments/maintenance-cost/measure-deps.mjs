// Dependency counts for the default consumer, optional features, the CLI, the Python
// bindings and the whole workspace, from `cargo tree --locked --offline` (no compilation).
//
//   node experiments/maintenance-cost/measure-deps.mjs [--out FILE]
//
// Reads Cargo.toml and Cargo.lock only. Needs the crates already in the local Cargo cache
// (`cargo fetch --locked` once, which is the only step that can use the network).
import { run, parseArgs, writeJson, provenance, ROOT } from "./lib.mjs";
import { readdirSync } from "node:fs";
import { join } from "node:path";

const opts = parseArgs(process.argv.slice(2), { out: "" });

const CONFIGS = [
  { id: "consumer-default", what: "kumosql with default features (what `cargo add kumosql` builds)", args: ["-p", "kumosql"], edges: "normal,build" },
  { id: "consumer-mcp", what: "kumosql --features mcp", args: ["-p", "kumosql", "--features", "mcp"], edges: "normal,build" },
  { id: "consumer-bigquery", what: "kumosql --features bigquery (HTTPS transport)", args: ["-p", "kumosql", "--features", "bigquery"], edges: "normal,build" },
  { id: "consumer-all", what: "kumosql --all-features", args: ["-p", "kumosql", "--all-features"], edges: "normal,build" },
  { id: "cli", what: "kumosql-cli binary (default features)", args: ["-p", "kumosql-cli"], edges: "normal,build" },
  { id: "workspace-dev", what: "every workspace member, all features, dev-dependencies included (CI test build)", args: ["--workspace", "--all-features"], edges: "normal,build,dev" },
  { id: "python-bindings", what: "bindings/python (own workspace and lock file)", args: ["--manifest-path", "bindings/python/Cargo.toml"], edges: "normal,build" },
];

/** Parse `cargo tree --prefix depth -f '{p}'` into nodes and parent->child edges. */
function parseTree(text) {
  const nodes = new Map();
  const edges = new Set();
  const stack = [];
  const roots = new Set();
  for (const raw of text.split(/\r?\n/)) {
    const m = /^(\d+)(.*)$/.exec(raw);
    if (!m) continue;
    const depth = Number(m[1]);
    const line = m[2].replace(/ \(\*\)$/, "").trim();
    const pm = /^(\S+) v(\S+)(?: \((.*)\))?$/.exec(line);
    if (!pm) continue;
    const [, name, version, extra = ""] = pm;
    const firstParty = extra.includes(ROOT) || extra.includes(ROOT.replaceAll("/", "\\")) || /^kumosql/.test(name);
    const key = `${name}@${version}`;
    nodes.set(key, { name, version, firstParty, procMacro: extra.includes("proc-macro") });
    stack[depth] = key;
    stack.length = depth + 1;
    if (depth === 0) roots.add(key);
    if (depth > 0) edges.add(`${stack[depth - 1]}>${key}`);
  }
  return { nodes, edges, roots };
}

function summarize({ nodes, edges, roots }) {
  const all = [...nodes.values()];
  const third = all.filter((n) => !n.firstParty);
  const direct = new Set();
  const rootDirect = new Set();
  for (const e of edges) {
    const [from, to] = e.split(">");
    if (nodes.get(to)?.firstParty) continue;
    if (nodes.get(from)?.firstParty) direct.add(to);
    if (roots.has(from)) rootDirect.add(to);
  }
  const byName = new Map();
  for (const n of third) byName.set(n.name, [...(byName.get(n.name) ?? []), n.version]);
  const duplicates = [...byName].filter(([, v]) => v.length > 1).map(([name, versions]) => ({ name, versions: versions.sort() }));
  return {
    first_party: all.filter((n) => n.firstParty).map((n) => n.name).sort(),
    third_party_total: third.length,
    third_party_direct: direct.size,
    proc_macros: third.filter((n) => n.procMacro).length,
    duplicate_names: duplicates.length,
    duplicate_extra_versions: duplicates.reduce((a, d) => a + d.versions.length - 1, 0),
    duplicates,
    direct: [...direct].sort(),
    root_direct: [...rootDirect].sort(),
  };
}

function tree(args, edgesKind) {
  const out = run("cargo", ["tree", "--locked", "--offline", "-e", edgesKind, "--prefix", "depth", "-f", "{p}", ...args]).stdout;
  return summarize(parseTree(out));
}

const configs = CONFIGS.map((c) => ({ id: c.id, what: c.what, command: `cargo tree --locked --offline -e ${c.edges} ${c.args.join(" ")}`, ...tree(c.args, c.edges) }));

// Per crate, with that crate's own default features: its own direct third-party dependencies and
// everything its first-party closure brings in (normal and build edges).
const perCrate = readdirSync(join(ROOT, "crates")).sort().map((crate) => {
  const s = tree(["-p", crate], "normal,build");
  const dev = tree(["-p", crate], "normal,build,dev");
  return {
    crate,
    first_party_deps: s.first_party.filter((n) => n !== crate),
    own_third_party_direct: s.root_direct.length,
    first_party_closure_third_party_direct: s.third_party_direct,
    third_party_total: s.third_party_total,
    third_party_total_with_dev: dev.third_party_total,
    own_direct: s.root_direct,
  };
});

const result = { provenance: provenance(), target: "host only (cargo tree default)", configs, per_crate: perCrate };
if (opts.out) writeJson(opts.out, result);
for (const c of configs) {
  console.log(`${c.id.padEnd(18)} first-party ${String(c.first_party.length).padStart(2)}  third-party ${String(c.third_party_total).padStart(3)} (direct ${String(c.third_party_direct).padStart(2)}, proc-macro ${c.proc_macros})  duplicate names ${c.duplicate_names}`);
}
