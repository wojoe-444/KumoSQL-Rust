import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { gzipSync } from "node:zlib";

const target = "wasm32-unknown-unknown";
execFileSync("cargo", [
  "rustc", "--locked", "--target", target, "--target-dir", "target", "--release",
  "--", "-C", "link-arg=-z", "-C", "link-arg=stack-size=33554432"
], { stdio: "inherit" });
const bytes = readFileSync("target/" + target + "/release/kumosql_web.wasm");
const imports = WebAssembly.Module.imports(new WebAssembly.Module(bytes));
if (imports.length) throw new Error("WebAssembly must have no host imports");
mkdirSync("dist", {recursive:true});
writeFileSync("dist/core.js", "export default " + JSON.stringify(bytes.toString("base64")) + ";\n");
console.log({wasmBytes: bytes.length, gzipBytes: gzipSync(bytes).length});
