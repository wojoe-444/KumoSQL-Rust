# Standalone contracts and the prover

`kumosql-contracts` (`kumosql::contracts`) loads **contracts** that do not come from a Dataform project (a manifest checked in next to plain SQL, a dbt repo or a library caller's Rust code) into the shared fact representation of [`kumosql-facts`](facts.md), and gives the equivalence prover only the facts a selection policy admits.

```text
cargo run -p kumosql-contracts --example standalone
```

It reads no file, clock or network: callers pass the manifest text and, for freshness, an `AdmissionContext`. `kumosql-facts` does not depend on it and the prover works without it.

```text
manifest or builders ──▶ ContractSet (FactGraph + EvidenceTable)
                              │  admit under a SelectionPolicy
                              ▼
                        ProverBridge ──▶ converted (not_null, unique_keys, foreign_keys) ──▶ ProverSchema
                                     ├─▶ carried   (admitted, schema cannot say it)
                                     └─▶ excluded  (not admitted, with the reasons)
```

## The manifest: `kumosql/contracts/v1`

A JSON document, conventionally `kumosql.facts.json` ([example](../crates/kumosql-contracts/examples/kumosql.facts.json)).

```json
{
  "schema": "kumosql/contracts/v1",
  "contracts": [
    { "id": "customers_key", "origin": "asserted", "enforcement": "detective",
      "fact": { "kind": "unique", "relation": "sales.customers", "columns": ["customer_id"] } },
    { "id": "orders_reference_customers",
      "fact": { "kind": "inclusion",
                "child":  { "relation": "sales.orders",    "columns": ["customer_id"] },
                "parent": { "relation": "sales.customers", "columns": ["customer_id"],
                            "where": { "op": "compare", "cmp": "eq",
                                       "left":  { "term": "column", "name": "is_active" },
                                       "right": { "term": "value", "value": { "type": "bool", "value": true } } } } } }
  ]
}
```

| Contract key | Meaning |
| --- | --- |
| `fact` | required, see below |
| `id` | the evidence label echoed in explanations; unique; default `<source>#<index>` |
| `origin` | `declared` (default), `asserted`, `warehouse`, `hypothesis` |
| `enforcement` | `none` (default), `detective`, `enforced`. `enforced` is accepted only with origin `warehouse`: a person cannot make the warehouse enforce a fact |
| `disabled` | `true` makes admission ignore it and say so |
| `expires_at` | Unix seconds; at or after it the source is expired |
| `observations` | recorded verification runs: `result` (`passed`, `failed`, `inconclusive`), `observed_at`, optional `snapshot`, `population` (`unknown`, `empty`, `non_empty`) and `checked` (the id of the fact the run actually checked, default this contract's fact) |

| Fact `kind` | Fields (every `where` is a predicate, default always true) |
| --- | --- |
| `unique` | `relation`, `columns`, `where`, `matching` (`null_safe` default, `sql`) |
| `not_null` | `relation`, `column`, `where` |
| `inclusion` | `child`, `parent` (each `relation`, `columns`, `where`), `matching` (`sql` default, `null_safe`), `multiplicity` (`set` default, `bag`) |
| `functional_dependency` | `relation`, `determinant`, `dependent`, `where`, `determinant_matching` |
| `row_predicate` | `relation`, `predicate`, `where`, `unknown` (`violates` default, `permitted`) |
| `custom` | `name` (`vendor/kind`), `scopes`, `parameters` |

Semantics are exactly those of [Facts and derivations](facts.md): scopes, `NULL` matching, set versus bag inclusion, predicate truth. A predicate is the JSON form of `kumosql_facts::Predicate`.

**The reader is strict.** An unknown key, a wrong type, an unknown enum word, a duplicate `id`, another `schema`, an ill-formed fact (arity mismatch, empty key, trivial dependency) or a predicate that does not read back exactly as written is refused with the place (`contracts[2].fact.parent.columns`). Nothing is skipped silently. Error text names keys and indexes and never repeats a literal value of the file. Text over 8 MiB or 20,000 contracts is refused before it is read.

`ContractSet::to_json` writes the normalized form (sorted columns, defaults omitted). `from_json(to_json(set)) == set` for scoped, composite facts.

### Rust builders

```rust
use kumosql_contracts::{Contract, ContractSet};
use kumosql_facts::Fact;

let mut set = ContractSet::named("contracts.rs");
set.add(Contract::declared(Fact::unique("sales.customers").columns(["customer_id"]).build()?))?;
set.add(
    Contract::asserted(
        Fact::inclusion("sales.orders", ["customer_id"])
            .references("sales.customers", ["customer_id"])
            .build()?,
    )
    .label("orders_reference_customers"),
)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Contract::declared`, `asserted`, `warehouse_enforced` and `hypothesis` pick the origin; `.label`, `.expiring_at`, `.disabled` and `.observed(Observation)` refine it. `ContractSet::graph()` and `evidence()` are the inputs of `kumosql_facts::admit`; `into_parts` hands them over to callers that add derivations of their own.

## Admission and the bridge

```rust
use kumosql_contracts::ProverBridge;
use kumosql_facts::{AdmissionContext, SelectionPolicy};

let bridge = ProverBridge::build(set.graph(), set.evidence(), SelectionPolicy::contractual(), &AdmissionContext::new());
let (schema, report) = bridge.to_schema();      // or bridge.apply(&mut existing_schema)
let notes = bridge.notes(&report);              // residual assumptions and exclusions, as text
```

The caller chooses the policy; there is no default. Under every policy a failed check excludes a fact, a disabled or expired source is ignored, and a check of another fact or scope, of another snapshot, a stale one or one over no rows never counts as verification. A **hypothesis is never adopted**: only the exploratory policy admits one, and it never authorizes (`bridge.admission().authorizes(id)` is always false), so every note then says it is a suggestion. Only admitted facts reach the prover. Everything else is listed:

| Bucket | Meaning |
| --- | --- |
| `converted()` | admitted and exactly expressible: written to the schema by `apply` |
| `carried()` | admitted but not expressible. Kept with its conditions for rules that can use it, never rounded to something the schema can state |
| `excluded()` | not admitted (or withheld for a conflict) with admission's reasons |
| `ApplyReport::unresolved` | converted, but the table name fits several tables of the schema |

### What converts

| Fact | Becomes | Only when |
| --- | --- | --- |
| non-null | `not_null` | every row is in scope |
| unique | `unique_keys` | every row is in scope **and** matching is `null_safe` (a schema key treats `NULL`s as equal; SQL `UNIQUE` lets `NULL` keys repeat) |
| inclusion | `foreign_keys` | child **and** parent are unfiltered; `sql` matching (the schema's key is `MATCH SIMPLE`) or the stronger `null_safe` |

A schema `ForeignKey` is set inclusion into the **whole** parent. It does not say the parent columns are unique: the bridge never adds a unique key because an inclusion exists, and the prover removes a join only when the parent's own admitted unique key is there too. A foreign key does not change a `LEFT JOIN` unless the referencing columns are also `NOT NULL`. A filtered child, a filtered parent, a non-null-safe unique key, functional dependencies, row predicates and custom facts are **carried**, not converted.

### Tables

`apply` finds a table the way the prover does: the normalized dotted name, or the one table that has the name as a suffix (or the other way round). A name that fits two tables is left unresolved, not guessed. A name that fits none registers a new table with unknown columns, so a schema can be built from contracts alone (`to_schema`).

## The two prover entry points

Both call `ProverBridge::apply`, so they give the prover identical premises:

* **Pipeline prover.** `ProveModelsOptions::contracts = Some(Arc<ProverBridge>)`, or `kumosql_refactor::pipeline_equivalence::prover_schema_with_contracts(&pipeline, &bridge)`. A result's `assumptions` include the residual assumptions of the contract facts; `PipelineResult::excluded_contracts` lists what was left out and why.
* **`compare_queries` (MCP).** `Inputs::contracts = Some(Arc<ProverBridge>)`. Foreign keys now appear as needed facts of an `equivalent` answer (`rests_on`, with `standalone contract ... (admitted under the <policy> policy)` as origin and, where nothing checks it, the query that counts violations), and `contract_facts_not_used` lists the rest. No server flag reads a manifest yet.

### The models' own config facts

A model's `unique_keys` mixes the merge `uniqueKey` of an incremental table, which Dataform uses to match rows and never checks, with the keys of its `assertions`, which Dataform runs. Both entry points read a model's config through `pipeline_equivalence::model_proof_facts` and give the prover only the second kind:

* A merge key alone is not a premise and is never labelled a checked assertion. When a `.sqlx` config can be read again the merge key is told apart exactly; for a compiled graph or `.js` action, a key beyond the model's `assertions` is used only on a table or view (where it can only be an assertion Dataform generated), not on an incremental or computed-type model, where it cannot be told from the merge key.
* A model with `disabled: true`, or a `.sqlx` model whose `disabled` is computed, has no live assertions: neither its `nonNull` nor its keys are used.
* Without a bridge the remaining assertions are used as before (`schema.notes()` still says they are declared). With one, they follow its policy: the `contractual` and `exploratory` policies admit them (the latter marks them as suggestions), while `strict` and `snapshot` do not, since a Dataform assertion is neither enforced nor verified here.
* What was left out is listed with its reason (`excluded_contracts`; `model_facts_not_used` in `compare_queries`). The loaded pipeline keeps every key for its other uses (grain, incremental fit, documentation). `compare_queries` builds its proof facts from a copy of the project that holds only the usable keys, so a grain derived from a merge key does not reach the prover either.

The residual assumptions of the contract facts a proof used are given in the bridge's own words (`assumptions` of the pipeline result; `contract_assumptions` of a `compare_queries` answer, never shortened). A fact admitted only as the product of a derivation also gets a line saying the derivation rule is not validated here; the admission of its premises does not make the rule sound.

Declarations, Malloy and docs keys, `--assume-grain` and the schema snapshot's REQUIRED columns are not part of this: they enter as before and are not subject to the bridge's policy; lifting them into the same representation is separate work. `consolidate` and `shared_models` still use `prover_schema(pipeline)` without contracts.

## Unsupported

* Manifest v1 has no derivations (every contract is given), a single evidence record per contract (write two contracts with the same fact for more), values beyond `NULL`, `BOOL`, `INT64` and `STRING`, and no YAML or TOML.
* A manifest's `observations` and `origin` are its author's statements. The bridge trusts them exactly as far as the policy does; nothing here runs a check. Produce evidence with your own checks.
* Implication between facts: a scoped fact never substitutes for an unscoped one and a stronger check never covers a weaker claim. A contract is used only when exactly its own fact is admitted.
* Facts the schema cannot express (scoped facts, functional dependencies, row predicates, SQL-matching keys) are carried but not yet used by any prover rule.
* Consistency checking is the bounded one described in [facts.md](facts.md).
