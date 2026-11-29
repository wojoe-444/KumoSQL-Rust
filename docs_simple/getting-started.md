# Getting started

From the Rust source folder, run `cargo install --locked --path crates/kumosql-cli`. After that, run `kumosql --help` to see what the tool can do.

Try this first. It asks whether two queries give the same result.

```sh
kumosql prove-sql-equivalent "SELECT 1 + 2 AS n" "SELECT 3 AS n"
```

You can use two SQL files in place of the quoted queries. If KumoSQL cannot decide, look at the reason it gives. If it gives conditions, check that they hold for your data.

The [full getting-started guide](../docs/getting-started.md) shows how to run a query and open a sample project. It also links to Windows build setup.
