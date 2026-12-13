# Calling KumoSQL from C

Build the shared library in this directory with `cargo build --release --locked`. Distribute [kumosql.h](include/kumosql.h) with the matching library from `target/release`. Its name is `libkumosql_c.so` on Linux, `libkumosql_c.dylib` on macOS and `kumosql_c.dll` on Windows. Link with the matching import library on Windows. The crate is an independent workspace and is never published by Cargo.

## Try the C and Python hosts on Linux

```sh
export LD_LIBRARY_PATH="$PWD/target/release"
cc -std=c11 -Iinclude examples/request.c -Ltarget/release -lkumosql_c -o target/request
echo '{"version":1,"operation":{"op":"format","sql":"select 1"}}' | ./target/request
python3 -B tests/hosts.py "$PWD/target/release/libkumosql_c.so" "$PWD/target/request"
```

[The C client](examples/request.c) reads stdin once. [The Python client](examples/client.py) demonstrates the same API with ctypes. Each request uses the [inline JSON protocol](../../docs/inline-protocol.md). The library never runs SQL against a warehouse, opens a project, or persists requests. Keep sensitive output out of logs.

## ABI v1

Check `kumosql_abi_version()` before the first request. Major ABI changes require a new version. Additive functions can coexist with v1. JSON protocol versions are independent of the ABI version.

Supply an immutable byte range, valid for the duration of the call. Lengths count bytes. Requests and responses do not need NUL terminators. The function returns null for null pointers or failure to create a result. Invalid JSON and UTF-8 produce error documents, and a length over `kumosql_request_limit()` produces a `too_large` error document without reading the bytes, matching the Python and web bindings. Only read the exact returned length. Do not mutate, free or retain borrowed bytes after releasing the result. Return each result exactly once to the same loaded library with `kumosql_response_free`. Null access and release are safe.

Threads can issue independent requests. Synchronize readers before releasing a shared result. Invalid pointers and use after release violate the ABI. The request function catches unwinding panics. As with other in-process Rust libraries, process aborts, out-of-memory termination, or foreign memory errors cannot be recovered by that guard.
