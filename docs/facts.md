# Facts and derivations

`kumosql-facts` (`kumosql::facts`) is the shared representation of warehouse guarantees: what must be true of a table, where that guarantee came from, and what else follows from it. It is plain data. It does not load projects, run SQL or search for proofs, so Dataform loaders, standalone manifests, Rust builders and provers all feed and read the same types. It makes no network calls and touches no files.

```text
cargo run -p kumosql-facts --example standalone
```

## Fact kinds

Every fact is about the **bag** of rows of one or more relations, restricted by a **scope**: the rows of a relation for which the scope filter is `TRUE` (the `WHERE` rule, so `FALSE` and `UNKNOWN` rows are out of scope).

| Fact | Builder | Holds when |
| --- | --- | --- |
| Row predicate | `Fact::row_predicate(rel, pred)` | every in-scope row makes `pred` `TRUE`, or with `.unknown_permitted()` not `FALSE` |
| Unique | `Fact::unique(rel).columns([..])` | no two in-scope rows agree on the key under the chosen null matching |
| Non-null | `Fact::not_null(rel, col)` | no in-scope row has `NULL` in `col` |
| Inclusion | `Fact::inclusion(child, [..]).references(parent, [..])` | each in-scope child tuple occurs among the in-scope parent tuples |
| Functional dependency | `Fact::functional_dependency(rel, [det], [dep])` | in-scope rows that agree on `det` agree on `dep` |
| Custom | `Fact::custom("vendor/kind")` | defined by the owner of the kind |

### Semantics that matter

- **Comparison and NULL.** `Matching::Sql` is `=`: a tuple with a `NULL` agrees with nothing, so it neither conflicts in a key nor needs a parent (SQL `UNIQUE`, `MATCH SIMPLE`). `Matching::NullSafe` is `IS NOT DISTINCT FROM`: `NULL` agrees with `NULL` (`GROUP BY`, Dataform `uniqueKey`). Unique facts default to `NullSafe`, inclusions to `Sql`. Null-safe uniqueness implies SQL uniqueness, not the reverse.
- **Dependent agreement is always null-safe.** A group that mixes `NULL` and a value violates a functional dependency, the case `HAVING COUNT(DISTINCT b) > 1` misses.
- **Predicate truth.** Predicates evaluate under Kleene three-valued logic (`Truth`). `UnknownHandling::Violates` (default) requires `TRUE`; `Permitted` only forbids `FALSE`, which is how a Dataform `rowConditions` assertion and a SQL `CHECK` behave. A passing `Permitted` check does not prove non-nullness. `IN` follows SQL: a `NULL` on either side yields `UNKNOWN` unless a value matches. Errors (missing column, comparing different types) are errors, never `UNKNOWN`.
- **Multiplicity.** Duplicates are legal unless a unique fact forbids them. A functional dependency holds on identical duplicate rows and does not imply uniqueness. Inclusion is **set** inclusion by default; `.bag()` requires each tuple to occur in the child no more often than in the parent. Mutual inclusion does not imply uniqueness.
- **Both sides of an inclusion carry a scope.** Filtering the child keeps an inclusion true; filtering the parent may break it.

`Fact::check(&Instance)` is the executable specification of the above: it replays a fact on small in-memory rows and returns violations as relation, row indexes and reason. It never reports row values.

## Identity

`Fact::id()` is a `FactId` (`fact1:` plus 128 bits of SHA-256) over `Fact::canonical_text()` of the **normalized** fact. Normalization sorts and deduplicates columns, flattens and orders `AND`/`OR`, rewrites `>`/`>=` as `<`/`<=`, orders symmetric comparisons, removes double negation, and keeps inclusion column pairs aligned. Origin, evidence, verification state and freshness are **not** part of identity; layers above attach those by `FactId`. Changing the canonical text of an existing kind is an identity break and requires a new prefix.

## Derivation graph

`FactGraph` holds facts keyed by id. A fact is **given** (`assume`) and/or has derivations (`derive(conclusion, rule, premises)`), each recording a rule name and exact premise ids. Alternatives accumulate; adding the same derivation twice is a no-op.

- **Support.** A fact is supported when it is given, or some derivation has only supported premises. `supported_without(&[disabled])` and `lost_without(&[disabled])` answer "which proofs are lost if this contract is switched off?"; a fact with a surviving alternative is not lost.
- **No circular support.** A derivation that would make a fact depend on itself, directly or through other facts, is refused with the cycle, even if the fact is also given elsewhere. Deserialization applies the same rule and also rejects mismatched ids and unknown premises.
- **Explanations.** `explain(id)` lists the proof closure once per fact, premises first, with every alternative derivation and exact premise step numbers, in a deterministic order. A diamond shows its shared premise once. `render()` gives text; the struct is serializable.

Serialized graphs use the schema `kumosql/facts/v1`, with facts sorted by id.

## Extension points

1. **A new fact kind without changing this crate.** Use `Fact::custom("vendor/kind")` with `scopes` and JSON `parameters`. Identity, serialization, graph membership and explanations work; `check` returns `UnsupportedKind`. Parameters sort object keys for identity, so document the parameter schema where the kind is defined.
2. **Promote a kind into this crate.** Add a struct and a `Fact` variant (the enum is `#[non_exhaustive]`), then extend `validate`, `normalized`, `canonical_text`, `scopes`, `Display`, `kind_name` and `check`, with a builder in `builder.rs` and tests for normalization, identity, semantics and round trip. Never reuse an existing canonical prefix.
3. **A new inference rule.** Pick a stable rule name (`lineage/rename`, `join/left_to_inner`) and call `derive` with the exact premises consumed. Rules live in the crate that implements them; this crate only records the result.
4. **Evidence and policy.** Keep origin, enforcement, verification and freshness in a side table keyed by `FactId`. Do not add them to `Fact`.
5. **More value types.** `Value` covers `NULL`, `BOOL`, `INT64` and `STRING`. A type with a total SQL order and unambiguous literals can be added as a variant; floating point, dates and timestamps need an agreed comparison semantics first.

## Unsupported cases

- Expressions: predicates compare columns and literals only. No arithmetic, functions, `LIKE`, regular expressions, subqueries or cross-column expressions inside facts; use a custom fact.
- Value types beyond `NULL`, `BOOL`, `INT64` and `STRING`.
- Uniqueness with an empty key (at most one row) and inclusion with `MATCH FULL` semantics.
- Cross-relation predicates and aggregate facts such as conservation or cardinality bounds.
- Implication between facts (for example, that a scoped fact follows from an unscoped one) and any proof search. These belong to the propagation and prover layers.
- SQL generation: `Display` output is for diagnostics, not SQL. Use [`kumosql-checks`](violation-sql.md) to turn a fact into a zero-row check or a Dataform assertion.
