# Changelog

## Unreleased

- `workflow_configs::scheduled_models` no longer lists disabled actions, and `resolve_schedules` applies each schedule's release compilation overrides and reports unresolved cases. See [production schedules](docs/pipeline-analysis.md#production-schedules).
- `Model::policy_tags` keeps the BigQuery policy tags declared on columns and nested fields, and `diff_pipelines` reports tag-only changes. See [policy tags](docs/pipeline-analysis.md#policy-tags).
- A unique contract limited to some rows (say, active customers) now reaches the prover as a [scoped key](docs/contracts.md#keys-unique-within-a-scope) (#401). A `LEFT JOIN` whose `ON` pins the key and applies exactly the contract's filter can be removed; the proof names the scoped key, and `ApplyReport::sources_of` traces it to the contract. The key is never used as a table key. Counterexample search and the synthetic oracle discard databases that break it.
- The prover now treats `KEYS.NEW_KEYSET` as volatile. Queries that generate fresh keys could previously receive equivalence and containment proofs even when independent runs could return different keys.
- `contracts::compare_withdrawal` shows [what a rule changes](docs/contracts.md#what-a-rule-changes) (#411): it proves up to 16 supplied query pairs with and without one contract under the same policy, context, options and admission policy, and reports each pair as changed, unchanged, unsupported, excluded or inconclusive. Full proof results stay with the caller; the summaries and report lines carry no SQL or literals.

### Migrating from 0.3.2

- `ProverBridge` converts an admitted scoped unique fact with an exact SQL filter instead of carrying it. `ProverFact::ScopedUniqueKey`, `TableSchema::scoped_unique_keys` and `search::TableSpec::scoped_unique_keys` are new: exhaustive matches and struct literals need updating.
- Rust struct literals of `pipeline::Model`, `TableDiff` and `ReleaseConfig` need the new fields; use `..Default::default()` where available.

- Each module of the `kumosql` crate has a Cargo feature, with profiles for applications that only parse and format SQL (`parser`, `formatter`), prove queries (`proof`), or read Dataform projects and lineage (`dataform`, `lineage`). The default `local` feature keeps every module except `mcp`. See [feature profiles](docs/feature-profiles.md).

### Migrating

- `kumosql` with `default-features = false` now exposes only `kumosql::core`. Add the features you use, or `local` for every module.
- `kumosql-bq` builds its RS256 signer with the new `rs256` feature, which its defaults and `reqwest-transport` turn on. With `default-features = false` and without `rs256`, `Authenticator::new` refuses service-account keys unless a signer is supplied with `with_signer`.

## 0.3.2

- The [offline CLI](docs/cli.md) now supports formatting, verified rewrites, proof and containment decisions, lineage, asset inspection, project comparisons, local MCP tools and contract checks.
- Rust callers can declare keys and non-null columns directly with [chainable builders](docs/contracts.md#trying-a-proof-with-inline-assumptions).

### Migrating from 0.3.0

- Negating an ordered comparison is no longer proven equal to the opposite comparison when an operand may be a FLOAT64 NaN (#301). `NOT (x < 0)` keeps a NaN row that `x >= 0` drops. Such pairs return unknown with a `not_nan` condition, and rewrites relying on them are unproven. Declare a type without NaN or call `with_not_nan` to supply evidence. `ConditionKind::NotNan` and `DifferenceKind::NanValues` are new variants.
- Automatic use of a proof now requires a separate [admission decision](docs/equivalence-contract.md#admission-in-rust) (#302). Rewrites and the optimizer refuse changes that depend on declared facts or successful execution unless the caller explicitly accepts those premises through `AdmissionPolicy`. Unknown premises still block use. A manually constructed `Verification` needs `with_admission` for changed SQL.
- Rust callers using struct literals should account for new fields on `Verification`, `OptimizeOptions`, `EquivalenceResult`, `SmtEquivalenceResult` and `ContainmentResult`. The CLI and MCP expose admission decisions and reason codes alongside proof evidence.
- [Project proof admission](docs/project-proof-admission.md) now gates refactors, model reuse, shared models, reductions and materialization choices. Project results and JSON include admission decisions. Use `admitted()` or `holds()` before applying a change. Initialize option structs with `..Default::default()` and proof caches with `ProofCache::default()`.

## 0.3.0

Changes since `v0.2.1`:

- The new [CLI](docs/cli.md) and [Python bindings](docs/python.md) share offline analyses for Dataform actions and transforms, Malloy models and field paths, target coverage, and containment from saved profiles. Reports include a versioned schema identifier.
- Rust callers can track [facts](docs/facts.md) from Dataform assertions, select [standalone contracts](docs/contracts.md) for proofs, and generate [violation SQL or Dataform assertions](docs/violation-sql.md) without executing them.
- The prover supports more conditional rewrites, including [grouping by functional dependencies](docs/functional-dependencies.md). The [equivalence contract](docs/equivalence-contract.md) explains what a proof guarantees. [Local certificate replay](docs/proof-certificates.md) covers a restricted set of rules, not every prover result.

### Migrating from 0.2.1

- The local evaluator now applies the same output limits when `LPAD` or `RPAD` shortens a value as when it extends one. A result over 1,000,000 bytes is unsupported unless the requested length exceeds 1,048,576 units, which raises a runtime error. Large positive INT64 sizes and search positions no longer wrap on 32-bit targets.
- Extreme array positions now follow the usual out-of-bounds rules, including `ORDINAL` at the minimum INT64. `GENERATE_ARRAY` handles NUMERIC endpoints across the full range without overflowing and reports unsupported results above 16,000 elements.
- The local evaluator now propagates failures in interval count expressions passed to `SAFE.` date, time and array functions. It also preserves leading NUL characters in `ERROR` messages, including text that matches the internal argument marker.
- New fields can break exhaustive Rust struct literals and patterns. Use `..Default::default()` for options where available, initialize new fields explicitly on types such as `pipeline::Model`, and use `..` in patterns. Strict JSON consumers should allow additional output fields.
- Qualify `pipeline::RowCondition` and `prover::RowCondition` when importing both modules. They describe different conditions.
- Some proofs now return unknown rather than accepting unsupported inputs. Treat this as inconclusive, not evidence that queries differ. Certificate replay is experimental.
