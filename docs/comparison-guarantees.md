# Comparison guarantees for keys

The Rust API in [comparison.rs](../crates/kumosql-prover/src/comparison.rs) answers local questions on full scalar domains, under the [successful-results contract](equivalence-contract.md). It does no I/O. Use only `Established` for proof. `Violated` gives a synthetic countermodel to a specific implication. A filter may exclude that witness and a downstream consumer may hide its effect. `Unknown` leaves the obligation open.

## Orders and a grouped dimension

Suppose a dimension groups by customer ID and region. For a fixed order p, two TRUE matches M(k1,p) and M(k2,p) must imply that k1 and k2 belong to one original group. Check each required component independently. Two tests on ID leave region unconstrained. A unique key under a different equivalence needs its own implication. A uniqueness declaration that permits repeated NULLs also needs a separate NULL exclusion for null-safe joins.

```rust
use kumosql::prover::comparison::{compare, composite_bound, Domain::*, Relation::*, Transform};

let id = compare(Int64, Numeric, Numeric, SqlEquality);
let region = compare(Int64, Int64, Int64, SqlEquality);
assert!(composite_bound(&[Some(id), Some(region)]).established());
assert!(!composite_bound(&[Some(id), None]).established());
assert!(id.coverage_compatible.established());
let rounded = compare(Int64, Float64, Float64, SqlEquality);
assert!(!rounded.at_most_one_group.established());
let lower = Transform::LowerBinaryString.transfer();
assert!(lower.preserves.established());
assert!(!lower.reflects.established());
```

Bind the key first, regardless of SQL spelling. The remaining arguments are the original probe, effective comparison domain and relation. Supply the actual resolved coercion. The API checks supported conversions and does not resolve overloads. With FLOAT64 comparison the INT64 keys 2^53 and 2^53 + 1 can both match 2^53. If only the probe rounds, one float group suffices even though a match cannot recover the original integer.

## Calling rules

- **#61 projections**. Use `Transform::Widen { from: Int64, to: Numeric }.transfer().reflects` to carry a key through exact widening. Require forward preservation to carry equalities. Keep nullability separate via `null_faithful`. A full-domain collision may require a narrower theorem for filtered data. The pipeline fact bridge applies this to select items (#419). See [the SQL bridge](facts.md#the-sql-bridge-value-transformations-and-subqueries) for the supported subset.
- **#62 join bounds**. Combine `composite_bound` with one row per original group. Populate one slot per required bound column using resolved bindings. For a lower bound, `coverage_compatible` only says that identical non-NULL pairs match. Also prove inclusion, preserved child, non-NULL values and every residual predicate.
- **#63 rewrites**. A grouped semi join needs the upper bound and an unchanged match test. Dropping grouping inside EXISTS also requires that matching be invariant within each group. The current adapter admits only same-type exact columns, checks every moved conjunct before normalization and retains the existing shape and unused-column guards. A LEFT join can use a subset of conjuncts to bound multiplicity. Removing an INNER join needs both bounds.
- **#64 predicates**. Consult `SqlEquality.two_nulls()` and `NullSafeEquality.one_null()`. Preserve UNKNOWN under negation. FLOAT64 NaN fails ordinary self-equality. Never substitute a grouping test for a projected predicate.
- **#65 dependencies and ties**. Require reflection to recover a determinant from a transform. `compare(UndCiString, UndCiString, UndCiString, Grouping)` bounds groups but fails `reflects_identity`. Under `ResultIdentity`, 'A' and 'a' remain different outputs. Check order peers and the observed outputs separately.

### Anti joins and group representatives

The null marker permits converting a left join to `NOT EXISTS` over the **original** derived table. Removing `DISTINCT` or ordinary `GROUP BY` needs a separate implication. For each fixed probe, if two right rows belong to the same group, the entire `ON` must be TRUE for both or for neither. An upper bound on matching groups does not establish this.

For example, [GoogleSQL collation](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/collation-concepts) allows a STRING column to use `und:ci`. [GoogleSQL's comparison examples](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/operators#like_operator) equate U+00C5 with U+0061 U+030A under this collation. With probes 1 and 2 and `ON LENGTH(d.k) = a.x`, one representative can match only one probe. Exposing both input spellings matches both. This argument requires no particular choice of representative.

The anti-join rule accepts literals and direct exact group columns. For STRING it also accepts a single direct equality with another STRING column. Binary grouping preserves the spelling, and a nonempty key collation governs a compatible direct comparison. A residual predicate can still distinguish spellings. When the rule cannot establish invariance it retains grouping inside `NOT EXISTS`. This exception for direct equality gives no multiplicity or coverage guarantee.

## Resolution boundary and costs

For the private #99 shadow plan (#142), map known Int64, Bool and Float64 directly. Map String(Some("")) to BinaryString and the resolved und:ci specification to UndCiString. Leave String(None), other collations and unresolved Column types unknown. Preserve bound column identities separately, including any same-binding evidence. Never equate unrelated unknowns. Carry original key, probe and effective type before folding IF/CASE. Keep null extension, barriers and evaluation hazards in the plan. This change adds no plan dependency.

The legacy schema lacks resolved mixed comparison metadata. Its join adapter retains #91 refusals for floats, strings, computed operands, mixed types and null-safe predicates. The wider API does not authorize new rewrites. Remaining consumers include redundant DISTINCT in canonical.rs, equality chains in logic.rs (#145), tie_determinism.rs, conditional facts in smt.rs and evaluator/search semantics. Arrays, structs, arbitrary casts, restricted ranges and general collation resolution remain outside this API.

Scalar decisions use constant space and time on enums with static evidence. Composite checks scan k slots without allocating. The existing foreign-key pairing step still takes O(k?) time and O(k) scratch space. Run the following twice for a warm local check.

```sh
cargo test --offline -j1 -p kumosql-prover --test comparison --test join_comparisons --test prover_canary --test verdict_contract
```

One warm Windows debug run took 1.82 s wall time for these 25 tests, including Cargo and process startup. Harness times were 0.00 s at displayed precision for the four API tests, 0.32 s for eight join tests, 0.16 s for four canaries and 0.02 s for nine verdict tests. These are suite timings, not a per-call benchmark.
