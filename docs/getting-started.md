# Getting started with KumoSQL-Rust

Use Rust 1.90 or newer and add KumoSQL to your own Cargo project.

```sh
cargo add kumosql@0.2
```

## Prove a SQL change

```rust
use kumosql::prover::{prove_equivalent, ProveOptions};

let proof = prove_equivalent("SELECT 1 + 2 AS n", "SELECT 3 AS n", &ProveOptions::default());
assert!(proof.proven());
```

Inspect the returned proof status and evidence before applying a change. See [proofs and rewrites](rewrite-rules.md).

## Evaluate a query locally

```rust
use kumosql::eval::{evaluate, Database, EvalOptions, Value};

let result = evaluate("SELECT 1 + 2 AS n", &Database::new(), &EvalOptions::default())
    .expect("the query evaluates");
assert_eq!(result.rows, vec![vec![Value::Int64(3)]]);
```

See [GoogleSQL evaluation and types](gsql-eval.md) to add tables.

## Load a Dataform project

```rust
use std::path::Path;

use kumosql::pipeline::{load_sqlx_project, ReportOptions};

let pipeline = load_sqlx_project(Path::new("path/to/dataform"), None)
    .expect("the project loads");
let report = pipeline.report(&ReportOptions::default());
println!("{report}");
```

See [project lineage and impact](pipeline-analysis.md) to explore the result or include scheduled jobs.
