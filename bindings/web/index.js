import base64 from "./dist/core.js";

const encode = new TextEncoder();
const decode = new TextDecoder("utf-8", {fatal: true});
let compiled;

export class Kumo {
  #wasm;

  static async init() {
    compiled ??= WebAssembly.compile(Uint8Array.from(atob(base64), c => c.charCodeAt(0)));
    const instance = await WebAssembly.instantiate(await compiled);
    return new Kumo(instance.exports);
  }

  constructor(wasm) {
    this.#wasm = wasm;
  }

  request(input) {
    const w = this.#wasm;
    const bytes = encode.encode(JSON.stringify(input));
    const ptr = w.reserve_input(bytes.length);
    if (!ptr) return {version: 1, status: "error", code: "too_large"};
    new Uint8Array(w.memory.buffer, ptr, bytes.length).set(bytes);
    const length = w.run();
    // Running the parser can grow memory and detach the previous view.
    const output = w.response();
    return JSON.parse(decode.decode(new Uint8Array(w.memory.buffer, output, length)));
  }

  capabilities() { return this.request({version: 1, operation: {op: "capabilities"}}); }
  analyze(sql) { return this.request({version: 1, operation: {op: "analyze", sql}}); }
  format(sql) { return this.request({version: 1, operation: {op: "format", sql}}); }
}
