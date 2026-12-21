# Embedding KumoSQL

Use `kumosql-api` for the same versioned offline reports as the CLI and Python package. Use the individual modules of `kumosql` for engine-specific settings and richer Rust types.

For hosts that exchange strings, see [inline JSON requests](inline-protocol.md). That interface accepts SQL and SQLX without exposing filesystem or tool operations.

## Try a local report

From an independent Cargo project, run `cargo add kumosql-api@=0.4.4`. The crate is new in 0.3.5. To try unreleased changes, add the path to your checkout instead: `cargo add --path ../KumoSQL-Rust/crates/kumosql-api`.

```rust
use kumosql_api::{format_sql, lineage, Command};

fn main() {
    let sql = "select customer_id from orders";
    let trace = lineage(sql).unwrap();
    assert!(trace.report.tables.contains("orders"));
    let formatted = format_sql(sql).unwrap();
    println!("{}", formatted.report.sql);
    assert_eq!(trace.schema, Command::Lineage.schema_id());
}
```

For uniform dispatch, construct a `Request` and call `run(&request, false)`. The returned `Output` holds the serialized report, optional error message and status. Nothing is printed until your application chooses to print it. Use `Command::json_schema()` to inspect a report's contract. Additive fields keep their version and incompatible changes require a new schema version.

A host that wants the project discovery of the CLI without running a command (for example to compare a `--project-dir` subfolder of a repository) calls `kumosql_api::find_project(root, &ignore)`: it returns the project folder relative to `root` and the folders skipped (`kumosql_pipeline::project_discovery::discover_project` is the same function without the error mapping). `run_with_options` takes a `RunOptions` with the `ignore` globs that `kumosql.yaml` would supply; `run` uses none. See [the CLI guide](cli.md#repository-roots-and-project-discovery).

Inline formatting and lineage need no project or network. Path-based operations read the local files you supply. The pipeline may read lineage time limits from the environment. Reports can contain sensitive SQL, names or data. Keep them out of logs. Treat proof outcomes and permission to apply an edit as separate fields.

## Compatibility and packaging

Applications that use `kumosql_cli` can keep their imports. The CLI enables the optional `cli` feature for clap support. Hosts using the default API and the Python extension do not need an argument parser or a built-in HTTPS client. Check with `cargo tree -p kumosql-api -e normal` from this repository.

Release the underlying engine crates first, then `kumosql-api`, then `kumosql-cli`. Build the Python wheel from the same revision. The API embeds its response schemas in the crate. Run `cargo test -p kumosql-cli --test shared_api` to compare typed calls, compatibility imports and the binary for successful and invalid input.
