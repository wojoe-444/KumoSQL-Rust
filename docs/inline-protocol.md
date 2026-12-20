# Inline JSON requests

Applications that already have the SQL text can call `kumosql_protocol::dispatch(bytes)` or `kumosql.request_json(text)`. Both return a decoded JSON value. Each call takes one UTF-8 document up to 1,048,576 bytes. Requests contain no file paths, credentials, execution options or tool names. All analysis stays in the process.

```json
{"version":1,"operation":{"op":"format","sql":"select 1 as n"}}
```

For a Rust application, run `cargo add kumosql-protocol@=0.4.3` and pass the UTF-8 bytes directly.

```rust
fn main() {
    let request = br#"{"version":1,"operation":{"op":"format","sql":"select 1 as n"}}"#;
    let response = kumosql_protocol::dispatch(request);
    assert_eq!(response["status"], "ok");
    assert_eq!(response["report"]["sql"], "SELECT 1 AS n");
}
```

Try the same request from a shell in this repository.

```sh
echo '{"version":1,"operation":{"op":"format","sql":"select 1 as n"}}' | cargo run --quiet -p kumosql-protocol --example request
```

```json
{"version":1,"status":"ok","report":{"changed":true,"sql":"SELECT 1 AS n"}}
```

## Choose an operation

| Operation | Extra fields | Report |
| --- | --- | --- |
| `capabilities` | None | Supported operations and byte limit |
| `analyze` | `sql` | Structural complexity, including joins, predicates and nesting |
| `format` | `sql` | Formatted SQL or SQLX and a change flag |
| `check` | `sql` | Static findings, gaps and ties |
| `lineage` | `sql` | Source tables, columns, row conditions and unresolved references |
| `prove` | `left`, `right` | Bag equivalence, assumptions, proof outcome and admission decision |
| `rewrite` | `sql` | Verified output, rules and admission decision |

The portable build (`--no-default-features`) supports the first three operations. Native builds also support the remaining four through the [shared API](embedding.md). These four return the corresponding [v1 reports](cli.md), including their own schema identifiers. SQLX templates are never executed. Standalone comparisons require literal relation references. A successful request can still report an inconclusive proof or a rejected rewrite.

## Handle results

Use the [request schema](../crates/kumosql-protocol/request.schema.json) and [response schema](../crates/kumosql-protocol/response.schema.json) for the outer contract. An `ok` or `partial` response carries a report. Check gaps and unresolved columns before using partial results. Error responses contain only a code, version and status. Successful reports can include the caller's SQL or data identifiers and should stay out of diagnostics.

`invalid_request` covers malformed JSON, bad UTF-8 and unexpected fields. Other codes distinguish an unsupported operation or version, oversized input, invalid SQL, cancellation and internal failure. The Rust `dispatch_until` callback can discard a request before dispatch or suppress an obsolete result on completion. It cannot interrupt a running engine. Native formatting and analysis use a worker thread with a 256 MiB stack reservation. WebAssembly uses the host-provided stack. The input byte cap does not bound execution time or memory. Run expensive analysis in an isolated worker when the application requires a hard limit.

The [shared fixtures](../crates/kumosql-protocol/tests/corpus.json) exercise both capability profiles. With the matching Python package and `jsonschema` installed, build the example and compare both hosts.

```sh
cargo build --locked -p kumosql-protocol --example request
python crates/kumosql-protocol/tests/conformance.py target/debug/examples/request
```
