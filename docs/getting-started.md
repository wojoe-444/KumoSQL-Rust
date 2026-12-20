# Getting started with KumoSQL-Rust

In brief: add KumoSQL to your Rust project with `cargo add`, then call its functions from your code. For example, `kumosql::prover::prove_equivalent` checks whether changing a SQL query preserves its result.

Use Rust 1.90 or newer and create a project outside the KumoSQL workspace. For an existing project, run only the last command in its directory.

```sh
cargo new kumo-demo
cd kumo-demo
cargo add kumosql@=0.4.3
```

## Prove a SQL change

Replace `src/main.rs` with this program and run `cargo run`. It needs no tables, credentials or BigQuery connection.

```rust
use kumosql::prover::{prove_equivalent, ProveOptions};

fn main() {
    let proof = prove_equivalent("SELECT 1 + 2 AS n", "SELECT 3 AS n", &ProveOptions::default());
    println!("{:?}", proof.status);
    assert!(proof.proven());
}
```

This prints `Proven`. By default, column names and duplicate counts matter, but row order does not. For your own queries, inspect `status`, `reason` and `assumptions` instead of asserting success. For `NotEquivalent`, look for a `counterexample`. Treat `Unknown` as inconclusive. See [proofs and rewrites](rewrite-rules.md) and the [limits of a verdict](equivalence-contract.md).

To try a proof that needs a unique key or a non-null column, use the
[inline assumptions example](contracts.md#trying-a-proof-with-inline-assumptions).
For automated edits, check the [admission decision](equivalence-contract.md#admission-in-rust) before using a proof.

Try each remaining snippet separately inside an empty `fn main() { ... }`.

## Generate a check for a key

Suppose a rewrite depends on each order ID occurring at most once. Generate SQL to find duplicate groups before relying on that assumption:

```rust
use kumosql::checks::{violation_sql, CheckOptions};
use kumosql::facts::Fact;

let key = Fact::unique("orders").columns(["order_id"]).build().unwrap();
let check = violation_sql(&key, &CheckOptions::new()).unwrap();
println!("{}", check.sql);
```

This only prints SQL. If you run it, zero rows means the checked data satisfies the fact at that point in time. Generating the query neither enforces the key nor adds it to a proof. Review the [NULL and scope rules](violation-sql.md) and use a [contract selection policy](contracts.md) to decide which declarations the prover may rely on.

## Evaluate a query locally

```rust
use kumosql::eval::{evaluate, Database, EvalOptions, Value};

let result = evaluate("SELECT 1 + 2 AS n", &Database::new(), &EvalOptions::default())
    .expect("the query evaluates");
assert_eq!(result.rows, vec![vec![Value::Int64(3)]]);
```

See [GoogleSQL evaluation and types](gsql-eval.md) to add tables.

## Load a Dataform project

Replace `path/to/dataform` with your local project directory. The report can contain project details, so choose where to send its output.

```rust
use std::path::Path;

use kumosql::pipeline::{load_sqlx_project, ReportOptions};

let pipeline = load_sqlx_project(Path::new("path/to/dataform"), None)
    .expect("the project loads");
let report = pipeline.report(&ReportOptions::default());
println!("{report}");
```

See [project lineage and impact](pipeline-analysis.md) to explore the result or include scheduled jobs.
