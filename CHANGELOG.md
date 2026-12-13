# Changelog

## 0.3.0 (release candidate)

Changes since `v0.2.1`:

- The new [CLI](docs/cli.md) and [Python bindings](docs/python.md) share offline analyses for Dataform actions and transforms, Malloy models and field paths, target coverage, and containment from saved profiles. Reports include a versioned schema identifier.
- Rust callers can track [facts](docs/facts.md) from Dataform assertions, select [standalone contracts](docs/contracts.md) for proofs, and generate [violation SQL or Dataform assertions](docs/violation-sql.md) without executing them.
- The prover supports more conditional rewrites, including [grouping by functional dependencies](docs/functional-dependencies.md). The [equivalence contract](docs/equivalence-contract.md) explains what a proof guarantees. [Local certificate replay](docs/proof-certificates.md) covers a restricted set of rules, not every prover result.

Try the [offline smoke tests](docs/testing-0.3.md) with the candidate checkout.

### Migrating from 0.2.1

- New fields can break exhaustive Rust struct literals and patterns. Use `..Default::default()` for options where available, initialize new fields explicitly on types such as `pipeline::Model`, and use `..` in patterns. Strict JSON consumers should allow additional output fields.
- Qualify `pipeline::RowCondition` and `prover::RowCondition` when importing both modules. They describe different conditions.
- Some proofs now return unknown rather than accepting unsupported inputs. Treat this as inconclusive, not evidence that queries differ. Certificate replay is experimental.
- Negating an ordered comparison is no longer proven equal to the opposite comparison when an operand may be a FLOAT64 NaN (#301). `NOT (x < 0)` keeps a NaN row that `x >= 0` drops. Such pairs return unknown with a `not_nan` condition, and rewrites relying on them are unproven. Declare a type without NaN or call `with_not_nan` to supply evidence. `ConditionKind::NotNan` and `DifferenceKind::NanValues` are new variants.
