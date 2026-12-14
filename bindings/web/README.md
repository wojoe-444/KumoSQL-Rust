# @kumosql/core

The local WebAssembly build supports SQL and Dataform SQLX structure analysis and formatting. It bundles the WebAssembly bytes in the installed package. Initialization needs no fetch, telemetry, filesystem access or service. Use a browser or Node 18+ with ESM and WebAssembly enabled.

```ts
import { Kumo } from "@kumosql/core";
const engine = await Kumo.init();
const result = engine.analyze("select id from orders");
if (result.status !== "error") console.log(result.report.complexity);
```

Call `engine.format(sql)` for a change flag and formatted text. Call `engine.capabilities()` before sending versioned JSON with `engine.request(input)`. Native-only operations such as lineage and equivalence return `unsupported`. Errors include a code. Successful output can contain SQL. Keep results out of logs when working with sensitive inputs.

Each initialization creates isolated linear memory with a 32 MiB stack. Methods run synchronously. Use a worker for interactive applications and discard the worker on a hard timeout. The UTF-8 request limit is 1 MiB. It does not bound evaluation time. The browser's content security policy must allow WebAssembly compilation.

## Build and test from a checkout

Run these commands in `bindings/web`. They create local build artifacts, a package in a temporary consumer directory and a browser test profile. No registry publication is performed.

```sh
rustup target add wasm32-unknown-unknown
npm run build
npm install --no-save --ignore-scripts --package-lock=false playwright-core@1.56.1 typescript@5.9.3
CHROME_PATH=/path/to/chrome npm test
npm pack
```

Install the tarball in your application with `npm install ./kumosql-core-0.3.6.tgz`. The version follows the source workspace. It does not indicate an npm release. The test uses an independent installation, type checks the TypeScript example and opens the editor example with networking disabled. To use the HTML in a project, resolve the package through your application's bundler or import map.

## Local measurements

The Windows release build produced 1,722,300 WebAssembly bytes (559,484 gzip). The installed package test reported a 798,669-byte tarball before this measurement note was added. Toolchain and documentation changes affect the result. The build and test print current measurements.
