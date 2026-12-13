// Run from the repository root. Keep both Cargo projects separate from the workspace.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";

const local = process.argv.includes("--local");
const metadata = JSON.parse(execFileSync("cargo", ["metadata", "--locked", "--no-deps", "--format-version", "1"]));
const version = metadata.packages.find(p => p.name === "kumosql").version;
const root = resolve("target/release-check");
const target = local ? metadata.target_directory : join(root, "build");
mkdirSync(root, { recursive: true });
const read = name => readFileSync(`docs/${name}.md`, "utf8").replaceAll("\r\n", "\n");
const cargo = (...args) => execFileSync("cargo", args, {
  stdio: "inherit",
  env: { ...process.env, CARGO_TARGET_DIR: target },
});

// Compare the published table to the actual command list, including any omissions.
if (local) {
  cargo("build", "--locked", "-p", "kumosql-cli");
} else {
  cargo("install", "kumosql-cli", "--version", `=${version}`, "--locked", "--debug", "--root", root);
}
const cli = join(local ? join(target, "debug") : join(root, "bin"), process.platform === "win32" ? "kumosql.exe" : "kumosql");
assert.equal(execFileSync(cli, ["--version"], { encoding: "utf8" }).trim(), `kumosql ${version}`);
const help = execFileSync(cli, ["--help"], { encoding: "utf8" });
const published = read("cli");
const commands = [...published.matchAll(/^\| `kumosql ([\w-]+)/gm)].map(m => m[1]);
const actual = [...help.matchAll(/^  ([a-z][\w-]+) +/gm)].map(m => m[1]);
assert.deepEqual(new Set(commands), new Set(actual));
assert.ok(actual.length > 0);

// Compile the exact Rust blocks, wrapping the fragments as directed in getting-started.
const project = mkdtempSync(join(root, "examples-"));
const manifest = join(project, "Cargo.toml");
const dependency = name => local
  ? `{ path = ${JSON.stringify(resolve("crates", name))}, version = "=${version}" }`
  : `"=${version}"`;
writeFileSync(manifest, `[workspace]
[package]
name = "release-check"
version = "0.0.0"
edition = "2021"
[dependencies]
kumosql = ${dependency("kumosql")}
kumosql-api = ${dependency("kumosql-api")}
kumosql-protocol = ${dependency("kumosql-protocol")}
`);
mkdirSync(join(project, "src/bin"), { recursive: true });
for (const guide of ["getting-started", "contracts", "violation-sql", "assertion-facts", "embedding", "inline-protocol"]) {
  const text = read(guide).split("## The manifest:")[0];
  const blocks = [...text.matchAll(/^```rust\n([\s\S]*?)^```/gm)];
  assert.ok(blocks.length, guide);
  blocks.forEach(([, code], i) => {
    const source = code.includes("fn main(") ? code : `fn main() {\n${code}\n}\n`;
    writeFileSync(join(project, "src/bin", `${guide}${i}.rs`), source);
  });
}
cargo("build", "--manifest-path", manifest, "--bins");
// Skip programs that require the caller's own Dataform directory.
for (const bin of ["getting-started0", "getting-started1", "getting-started2", "contracts0", "violation-sql0", "violation-sql1", "embedding0", "inline-protocol0"]) {
  cargo("run", "--manifest-path", manifest, "--bin", bin);
}
