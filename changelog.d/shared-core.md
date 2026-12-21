### New

- **`kumosql shared-core`.** Finds models that repeat the same joins and derived columns and proposes the one base they could read instead, with what each consumer keeps and a check per rewrite against that model's own old query (`kumosql/shared-core/v1`, `kumosql_api::shared_core`, MCP `shared_core`, Python `kumosql.shared_core`). Strictly offline: nothing is run or written, and a rewrite stays a hypothesis unless the prover shows it equal to the old query.
