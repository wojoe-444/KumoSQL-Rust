import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, writeFileSync, copyFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { chromium } from "playwright-core";

const dir = mkdtempSync(join(tmpdir(), "kumosql-consumer-"));
const read = file => readFileSync(file, "utf8");
const node = (args, cwd) => execFileSync(process.execPath, args, { cwd, encoding: "utf8" });
const npm = process.env.npm_execpath;
if (!npm) throw new Error("Run npm test");
const [pack] = JSON.parse(node([npm, "pack", "--json", "--pack-destination", dir], process.cwd()));
const names = pack.files.map(f => f.path).sort();
assert.deepEqual(names, ["README.md", "dist/core.js", "index.d.ts", "index.js", "package.json"]);
writeFileSync(join(dir, "package.json"), '{"private":true,"type":"module"}');
node([npm, "install", "--offline", "--ignore-scripts", "--no-audit", "--no-fund", "./" + pack.filename], dir);
copyFileSync("examples/typed.ts", join(dir, "typed.ts"));
node([join(process.cwd(),"node_modules/typescript/bin/tsc"), "--module", "nodenext", "--strict", "--noEmit", "--target", "es2022", "typed.ts"], dir);
const installed = join(dir, "node_modules/@kumosql/core");
const corpus = JSON.parse(read("../../crates/kumosql-protocol/tests/corpus.json"));
const { Kumo } = await import(pathToFileURL(join(installed, "index.js")));
const engine = await Kumo.init();
assert.deepEqual(engine.capabilities().report.operations, ["capabilities", "analyze", "format"]);
const expected = corpus.map(({input, expect}) => {
  const out = engine.request(input);
  const supported = ["analyze","format"].includes(input.operation.op);
  assert.equal(out.code ?? out.status, supported ? expect : "unsupported");
  assert.ok(!JSON.stringify(out).includes("private_marker"));
  return out;
});
const golden = JSON.parse(read("../../crates/kumosql-protocol/tests/portable-v1.json"));
assert.deepEqual(corpus.map(({input}, i) => ({input, output: expected[i]}))
  .filter(c => ["analyze", "format"].includes(c.input.operation.op)), golden);
assert.equal(engine.request({version: 2, operation: {op: "format", sql: "select 1"}}).code, "unsupported_version");
assert.equal(engine.analyze("x".repeat(1048577)).code, "too_large");
assert.equal(engine.format("select 1 as n").report.sql, "SELECT 1 AS n");
assert.equal(engine.analyze("select 1 from a join b on a.id=b.id").report.complexity.metrics.joins, 1);

const browser = await chromium.launch({executablePath:process.env.CHROME_PATH, headless:true});
try {
  const context = await browser.newContext({offline:true});
  const requests = [];
  await context.route("**/*", route => { requests.push(route.request().url()); return route.abort(); });
  const page = await context.newPage();
  // Load the two modules from the installed tarball via a local import map.
  const uri = text => "data:text/javascript;base64," + Buffer.from(text).toString("base64");
  const module = read(join(installed,"index.js")).replace('"./dist/core.js"', JSON.stringify(uri(read(join(installed,"dist/core.js")))));
  const html = read("examples/editor.html").replace('<script type="module">', '<script type="importmap">' + JSON.stringify({imports:{"@kumosql/core":uri(module)}}) + '</script><script type="module">');
  await page.setContent(html);
  await page.waitForSelector("button:enabled");
  await page.click("button");
  assert.match(await page.inputValue("#sql"), /^SELECT/);
  const actual = await page.evaluate(async cases => {
    const { Kumo } = await import("@kumosql/core");
    const [a,b] = await Promise.all([Kumo.init(), Kumo.init()]);
    return cases.map(({input}, i) => (i % 2 ? a : b).request(input));
  },corpus);
  assert.deepEqual(actual,expected);
  assert.deepEqual(requests,[]);
} finally {
  await browser.close();
}
console.log({cases:corpus.length, packageBytes:pack.size, consumer:dir});
