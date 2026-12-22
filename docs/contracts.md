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

## Trying a proof with inline assumptions

With `kumosql = "=0.4.4"` from crates.io, declare each assumption on a
`TableSchema`. This program checks two rewrites independently. The first needs
a unique key and the second needs a non-null column.

```rust
use kumosql::prover::{prove_equivalent, ProveOptions, ProverSchema, TableSchema};

fn options(orders: TableSchema) -> ProveOptions {
    let mut schema = ProverSchema::new();
    schema.add_table("orders", orders);
    ProveOptions { schema: Some(schema), ..Default::default() }
}

fn main() {
    let opts = options(TableSchema::new(["id"]).with_unique_key(["id"]));
    let proof = prove_equivalent("SELECT DISTINCT id FROM orders", "SELECT id FROM orders", &opts);
    assert!(proof.proven());
    assert!(proof.assumptions.iter().any(|a| a.contains("(id) is unique in orders")));

    let opts = options(TableSchema::new(["id"]).with_not_null(["id"]));
    let proof = prove_equivalent("SELECT COUNT(id) AS n FROM orders", "SELECT COUNT(*) AS n FROM orders", &opts);
    assert!(proof.proven());
    assert!(proof.assumptions.iter().any(|a| a.contains("orders.id is NOT NULL")));
}
```

Since 0.3.2 you can replace the two `options(...)` calls with
`ProveOptions::default().with_unique_key("orders", ["id"])` and
`ProveOptions::default().with_not_null("orders", ["id"])`, respectively.
These chainable methods also work on `ProverSchema::new()` and leave the
full column list unspecified.

A key such as `["tenant", "id"]` is unique as a tuple, with NULLs compared
as equal. Declare non-nullness separately.

**A proof that uses an inline fact is conditional on that fact holding.** Read
`assumptions` even for `Proven` results. The separate `conditions` field reports
additional facts the prover proposes. Inline declarations carry no verification
or authorization. For governed proofs, build a clean schema from the bridge
below and retain its admission report.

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
| `enforcement` | `none` (default), `detective`, `enforced`. `enforced` is accepted only with origin `warehouse`: a person cannot make the warehouse enforce a fact. It is a **claim** until the caller authorizes it (see [Claims and authorization](#claims-and-authorization)) |
| `disabled` | `true` makes admission ignore it and say so |
| `expires_at` | Unix seconds; at or after it the source is expired |
| `observations` | recorded verification runs: `result` (`passed`, `failed`, `inconclusive`), `observed_at`, optional `snapshot`, `population` (`unknown`, `empty`, `non_empty`) and `checked` (the id of the fact the run actually checked: `fact1:` and 32 hex digits, `ContractSet::fact_id(label)`). A `passed` run is a **claim** until authorized, and counts only with `checked` and `population: non_empty` |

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

`ContractSet::to_json` writes the normalized form (sorted columns, defaults omitted). `from_json(to_json(set)) == set` for scoped, composite facts, as long as no authorization is in force: the authorization is not part of the text and a reload starts with none ([What a grant binds to](#what-a-grant-binds-to)).

### Rust builders

```rust
use kumosql::contracts::{Contract, ContractSet};
use kumosql::facts::Fact;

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

`Contract::declared`, `asserted`, `warehouse_enforced` and `hypothesis` pick the origin; `.label`, `.expiring_at`, `.disabled` and `.observed(Observation)` refine it. `ContractSet::graph()` and `evidence()` are the inputs of `kumosql_facts::admit`; `into_parts` hands them over to callers that add derivations of their own. `evidence()` holds what the authorization lets through, so `Contract::warehouse_enforced` and `.observed(..)` are claims here exactly as in a manifest.

## Claims and authorization

A manifest vouches for itself, so two of its statements would otherwise let a proof rest on a fact with **no assumption** under the strict policy: `enforcement: enforced` ("the warehouse rejects violating writes") and a `passed` observation ("a check of exactly this fact found nothing"). Nothing in this crate can see the warehouse or run the check, so by default both stay **claims**:

| In the manifest | Default | Authorized by the caller |
| --- | --- | --- |
| `origin`, `declared`/`asserted` | admitted as a live claim by the contractual policy, with its assumption | unchanged |
| `enforcement: enforced` | read as `none`: strict excludes the fact, contractual admits it as an assumption | evidence of enforcement (strict admits it) |
| a `passed` observation | left out of the evidence | evidence of verification, if it also states `checked` = the contract's fact id, `population: non_empty`, and is dated no later than the authorization's moment |
| a `failed` observation | **always kept**: the fact is excluded. One without `checked` counts against this contract's fact | unchanged |
| an `inconclusive` observation | kept, verifies nothing | unchanged |

The caller promotes claims with [`--trust-checks` and `--trust-enforcement`](cli.md#checking-contracts) on the command line or in Rust, never in the manifest (a manifest key that tries is an unknown field):

```rust
use kumosql::contracts::{Authorization, Target};
use kumosql::facts::Timestamp;

let mut set = ContractSet::from_json_named("kumosql.facts.json", text)?;
set.authorize(
    Authorization::none()
        // the warehouse really enforces this (the caller read the table DDL)
        .trust_enforcement(Target::label("orders_pk"))
        // check results produced by this caller's job, which ran no later than this moment
        .trust_observations(Target::label("customers_key"), Timestamp::from_unix_seconds(1_700_000_000)),
)?;
let bridge = ProverBridge::from_contracts(&set, SelectionPolicy::strict(), &AdmissionContext::new());
```

* `Target` is a label, a fact id (the grant ends when the fact is edited) or `Target::all()` (only for a manifest your own program produced). A target the set does not have is an error, not a silent no-op. Authorizations replace each other; `Authorization::none()` revokes everything.
* Every claim and what became of it is in `ContractSet::claims()` (`Authorized`, `NotAuthorized`, `CheckedNotStated`, `PopulationNotStated`, `DatedAfterAuthorization`). `Authorized` means only that the claim passed the caller's gate and entered the evidence. It does **not** mean a proof used it: see [What a proof relied on](#what-a-proof-relied-on).
* Authorization is only an input to admission. A hypothesis, a disabled or expired source, a failed check, a check of another fact, scope or snapshot and a stale check are still handled by the policy.
* `checked` is the point: a pass that names the exact fact id stops covering the contract the moment its fact is edited, instead of silently vouching for the new text. Compute ids with `ContractSet::fact_id(label)`.

### What a proof relied on

A fact used by a proof is not evidence that every claim authorized for it was used. It can be admitted on another source, and an authorized claim can still be stale, over no rows (`population: empty`), dated on another snapshot, ignored by the policy (a snapshot proof does not rest on enforcement now), on an expired or disabled contract, a check of a different fact, or one of several that would each suffice. `ProverBridge::from_contracts` therefore attributes each authorized claim by re-judging the fact on its own evidence with the same policy and context, three ways: with every authorized claim (which must reproduce the bridge's own verdict), without this claim, and with only this claim. `ProverBridge::claim_effects()` gives the role of each:

| `ClaimRole` | When | Notes line |
| --- | --- | --- |
| `Relied` | the fact's support gets worse without this claim | `assumptions`: `contract "<label>" (fact "<id>"): ... is relied on: ..., authorized by the caller and not checked by KumoSQL` |
| `Shared` | alone it gives the same support, and so does another authorized claim | one `assumptions` line for the fact: any of *n* would suffice, **no single claim is relied on** |
| `Superseded` | applicable, but another authorized claim gives stronger support (an enforcement claim next to a pass) | `exclusions` |
| `NotApplicable` | no use here, with admission's reason (`stale_observation`, `vacuous_observation`, `other_snapshot`, `enforcement_ignored`, `expired`, ...), or the fact was not admitted, or the policy is exploratory | `exclusions` |
| `Unattributed` | the fact's own evidence does not reproduce the bridge's verdict (for example a conflict elsewhere changed it) | `assumptions` for a used fact: rests on caller-authorized claims that could not be attributed; **no specific reliance is claimed** |

`ProverBridge::rests_on_caller_claim(fact)` is true for `Relied` and `Shared`. In a manifest, `Support::Enforced` and `Support::Verified` can only come from a claim the caller authorized, so they mean "the caller said so", never "KumoSQL or BigQuery established it". The wording of the notes follows: the caller's statement that the warehouse enforces it, the claim that a check passed. A bridge made with `ProverBridge::build` (hand-assembled evidence) has no claims and no effects.

Text from a manifest is data. A label in a note is double-quoted with `"`, `\`, `` ` `` and angle brackets escaped, control, line-separating and invisible characters (bidirectional overrides, zero width) written as `\u{..}`, and cut at 60 characters; a fact is identified by its id, and an observation by its position **and** its `observed_at`.

### What a grant binds to

| Grant | Binds to | Consequence |
| --- | --- | --- |
| `Target::label("k")` | the name `k` | edit the fact behind `k` and the grant follows the name to the new fact; the old fact id is not consulted. Observations are read by position (`observations[1]`), so reordering a manifest changes which run a position names |
| `Target::fact(id)` | the fact's id | ends when the fact is edited, and `authorize` fails with `UnknownFact` for an id the set no longer has. It covers **every** contract that states that fact, including a duplicate under another label |
| `Target::all()` | the whole set, **also what is added afterwards** | `add` vets a new contract by the authorization in force, so anything added to a set authorized with `all` (or a duplicate of a pinned fact) inherits the grant |
| none (reload) | nothing | `to_json` writes the claims as claims and never the authorization. `from_json(to_json(set))` has the same contracts but no authorization, so the claims become `NotAuthorized`, strict excludes the facts and the set is no longer `==` to the authorized one |

Recommended: pin grants to fact ids (`Target::fact(set.fact_id("k")?)`, or ids your own code computes from the facts you reviewed), call `authorize` after the last `add`, and authorize again after every reload, treating an `UnknownFact`/`UnknownLabel` error as "the manifest changed since it was reviewed". Use a label only for a name your program owns and a fact you did not edit, and `all` only for a set your own program produced and will not extend. `to_json` is not a way to keep an authorization.

### Remaining requirements for consumers

This crate answers for the contracts crate only. The `compare_queries` and pipeline wiring in `kumosql-mcp` has a separate owner and was not changed:

* It maps `Support::Enforced` to its `ENFORCED` status and `Support::Verified` to `CHECKED_BY_USER`. For a loaded manifest those mean "the caller authorized a claim", so it should consult `bridge.rests_on_caller_claim(fact)` (or `claim_effects()`) before it shows a fact as enforced by the warehouse or verified, and carry `notes().assumptions` to the answer.
* `bridge.admission().explain(..)` and `Decision::reasons` still read "the warehouse enforces it" and "a passing check of exactly this fact" (fixed texts of `kumosql-facts`). Do not show them for a manifest fact without the caller qualification.
* A consumer that drops `notes()` shows an unconditional verdict whose premises are the caller's word. Surface the notes, in particular the `" is relied on:"`, `"no single claim is relied on"` and `"could not be attributed"` lines.
* Notes carry manifest labels (escaped as above). Clip them and render them as plain text; do not interpret them as Markdown or HTML.
* Keep the authorization in the program that loads the manifest and re-apply it after a reload; this crate cannot see a reload.

## Admission and the bridge

```rust
use kumosql::contracts::ProverBridge;
use kumosql::facts::{AdmissionContext, SelectionPolicy};

let bridge = ProverBridge::from_contracts(&set, SelectionPolicy::contractual(), &AdmissionContext::new());
let (schema, report) = bridge.to_schema();      // or bridge.apply(&mut existing_schema)
let notes = bridge.notes(&report);              // residual assumptions and exclusions, as text
```

`ProverBridge::for_analysis(&set, &ctx)` uses the default one-day observation window.
Supply the current time in `ctx`. An authorized, matching pass over a nonempty
population that qualifies except for age leaves a `stale_observation` assumption
in `bridge.notes(&applied).assumptions`. Keep those notes with the result.
For strict freshness, pass `SelectionPolicy::strict().with_max_observation_age(86_400)`
to `from_contracts`. Explicit policies retain their own admission rules.

Under every policy a failed check excludes a fact, a disabled or expired source is ignored, and a check of another fact or scope, of another snapshot, a stale one or one over no rows never counts as verification. A **hypothesis is never adopted**: only the exploratory policy admits one, and it never authorizes (`bridge.admission().authorizes(id)` is always false), so `apply` writes nothing under it and `notes().exclusions` lists every fact as not applied. Only admitted facts reach the prover. Everything else is listed:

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
| unique, scoped | `scoped_unique_keys` (columns, scope conjuncts, matching) | the scope filter can be written as exact SQL conjuncts. Never a table key; see [Keys unique within a scope](#keys-unique-within-a-scope) |
| inclusion | `foreign_keys` | child **and** parent are unfiltered; `sql` matching (the schema's key is `MATCH SIMPLE`) or the stronger `null_safe` |
| functional dependency | `functional_dependencies` | always: the scope filter is written as SQL conjuncts and the determinant matching (`null_safe` or `sql`) is kept, so the prover applies it only where its scope and `NULL` semantics hold (see [functional-dependencies.md](functional-dependencies.md)) |
| row predicate | `row_conditions` (scope, predicate, `unknown_permitted`) | the prover can read it: columns and literals, comparisons, `IS NULL`, `IN`, `NOT`/`AND`/`OR`. Scope and UNKNOWN handling are kept; see [Row conditions in proofs](row-conditions.md) |

A schema `ForeignKey` is set inclusion into the **whole** parent. It does not say the parent columns are unique: the bridge never adds a unique key because an inclusion exists, and the prover removes a join only when the parent's own admitted unique key is there too. A foreign key does not change a `LEFT JOIN` unless the referencing columns are also `NOT NULL`. A filtered child, a filtered parent, an unscoped non-null-safe unique key, a scoped unique key whose filter has no exact SQL text, row predicates the prover cannot read and custom facts are **carried**, not converted. A functional dependency is converted together with its scope; it is carried only if its filter has no exact SQL text (a control character in a string literal).

### Keys unique within a scope

`customer_id` may repeat among inactive customers and still be unique among active ones. Declare that as a unique fact with a filter:

```rust
let active = Fact::unique("shop.customers")
    .columns(["customer_id"])
    .filter(Predicate::eq(col("status"), lit("active")))
    .build()?;
```

The bridge writes it as a `ScopedUniqueKey` with the scope `` `status` = 'active' `` and the fact's matching. It is never added to `unique_keys`, so no rule reads it as a key of the whole table (`DISTINCT`, grouping, `INNER JOIN` removal and tie analysis ignore it). One rule reads it: a `LEFT JOIN` to the table can be removed when nothing else reads the joined table, the `ON` pins every key column with `=` and the `ON` also applies **every** scope conjunct to the joined table itself:

```sql
SELECT o.order_id, o.amount FROM shop.orders o
LEFT JOIN shop.customers c ON o.customer_id = c.customer_id AND c.status = 'active'
-- proves equal to
SELECT o.order_id, o.amount FROM shop.orders o
```

Each matched customer row is then active, and at most one active row has that id. The conjuncts must match after canonical formatting (letter case of names, the alias, conjunct order); a different value, `IN`, `OR`, a function of the column, an unqualified column or a filter in `WHERE` keeps the join. `=` never matches a `NULL` key, so `sql` matching (active rows with a `NULL` id may repeat) suffices as well as `null_safe`. The proof lists `(customer_id) is unique in shop.customers among the rows where `` `status` = 'active' `` (declared scoped key)`, a declared fact: `AdmissionPolicy::default()` refuses it and `authorized_facts` admits it. `ApplyReport::sources_of(premise)` names the contract fact that wrote it. Counterexample search and the synthetic oracle discard databases that break a declared scoped key, so a refutation never rests on one.

### Tables

Join proofs also need compatible comparison types. The standalone example supplies `INT64` for both `customer_id` columns with `TableSchema::with_types`. The manifest alone gives no guarantee about coercion or collation. Callers with an existing typed schema can use `bridge.apply(&mut schema)` directly.

Use the same fully qualified, case-sensitive table name in contracts, schemas, and queries. An exact schema match takes precedence. An abbreviated name can resolve to one unambiguous longer path, but a contract on `other.sales.orders` cannot supply facts for a schema entry named only `sales.orders`. The bridge withholds ambiguous matches instead of guessing. You can still build a schema from contracts alone with `to_schema`.

Use one spelling for each table and column throughout the manifest. Mixing `ds.orders` with `p.ds.orders`, or `id` with `ID`, can cause the bridge to withhold facts even when only one spelling was admitted. This prevents a declaration under another spelling from bypassing a failed check. Review the apply report and make the names consistent before retrying.

### What a rule changes

To see what one contract is worth, supply a few query pairs and compare their verdicts with and without it. On the command line, use [`kumosql contracts-withdraw`](cli.md#checking-contracts). `compare_withdrawal` proves every pair twice, once with the set as given and once with the selected contract disabled. Both runs share the `SelectionPolicy`, the `AdmissionContext`, the `ProveOptions` (the base schema with types and columns, the timeout, counterexample search) and the `AdmissionPolicy` that decides whether a proof may be applied. Only the selected contract differs.

```rust
use kumosql::contracts::{compare_withdrawal, QueryComparison, WithdrawalEffect, WithdrawalQuestion};

let ctx = AdmissionContext::new();
let question = WithdrawalQuestion::new(&set, "active_customers_key", SelectionPolicy::contractual(), &ctx)
    .with_options(ProveOptions::default().with_schema(typed_schema))   // types and columns
    .with_admission(AdmissionPolicy { authorized_facts: true, ..Default::default() });
let report = compare_withdrawal(&question, &[
    QueryComparison::new("filtered_join", active_join_sql, orders_only_sql),
    QueryComparison::new("unfiltered_join", unfiltered_join_sql, orders_only_sql),
])?;
for line in report.lines() {
    println!("{line}");   // plain text: no SQL, literals or premises
}
```

With the [active-customer key](#keys-unique-within-a-scope) as the selected contract:

| Pair | With the rule | Without it | Effect |
| --- | --- | --- | --- |
| `LEFT JOIN ... ON o.customer_id = c.customer_id AND c.status = 'active'` vs. orders only | proven, the proof cites the rule, may be applied under `authorized_facts` | a counterexample (two active rows with one id) | `Changed` |
| the same join without the status filter | a counterexample (duplicate inactive customers) | a counterexample | `Unchanged` |
| the join filtered to `'trial'` | a counterexample | a counterexample | `Unchanged` |
| a query compared with itself | proven, the proof does not cite the rule | proven | `Unchanged` |
| text the prover does not read | unsupported | unsupported | `Unsupported` |

Each pair gets one `WithdrawalEffect`:

| Effect | When |
| --- | --- |
| `Changed` | the verdict differs in a direction a rule explains: proven only with the rule (a traceable proof must cite it through `ApplyReport::sources_of`), or a counterexample only without it (counterexample search discards databases that break the rule) |
| `Unchanged` | the same verdict both ways. Also when another contract states the same fact (`still_supplied`) |
| `Unsupported` | the prover does not read the input |
| `Excluded` | the rule does not reach the prover under this policy, so nothing is proved. `rule_use` says why: `NotAdmitted` (disabled, expired, a hypothesis, a failed check, a declaration under `strict`), `NotAuthorized` (the exploratory policy), `Carried` (no exact SQL text for its scope) or `Unresolved` (an ambiguous table name) |
| `Inconclusive` | a run timed out; a proof gained does not cite the rule; the verdict is weaker with the rule than without it; or withdrawing the rule changed which other facts reach the prover (`other_facts_changed`) |

The report also keeps what [attribution](#what-a-proof-relied-on) says of the selected contract's authorized claims (`claim_roles`, from `claim_effects()` of the run with the rule). For a functional dependency, whose premise cannot be traced, `cites_rule` is `None` and a proof gained is still `Changed`, since the rule is the only input that differs.

What it keeps and what it shows:

* `ComparisonOutcome::results` holds both full `EquivalenceResult`s: the evidence, including the caller's SQL, normalized queries, premises with literals and counterexample rows. Keep it local.
* `RunSummary` (verdict, timeout, unsupported, counterexample found, premise count, whether a premise cites the rule, admission with reason codes), `ComparisonOutcome::detail`, `WithdrawalReport::lines` and every `WithdrawalError` contain no SQL, literal or premise. They name the rule by its quoted label and fact id and each pair by its quoted name, escaped as for [notes](#what-a-proof-relied-on). Name pairs with plain identifiers, never with SQL or data.
* At most `MAX_COMPARISONS` (16) pairs, each query at most `MAX_QUERY_BYTES` (64 KiB), names unique, nonempty, printable and at most 64 bytes. Anything else is refused before any proof runs. Each pair costs two proofs; set `ProveOptions::timeout` to bound each one.
* Nothing is read from a file, a clock or the network. A changed verdict says what the prover can show with the rule as a premise. It is not evidence that the warehouse data meets the rule.

## The two prover entry points

Both call `ProverBridge::apply`, so they give the prover identical premises:

* **Pipeline prover.** `ProveModelsOptions::contracts = Some(Arc<ProverBridge>)`, or `kumosql_refactor::pipeline_equivalence::prover_schema_with_contracts(&pipeline, &bridge)`. A result's `assumptions` include the residual assumptions of the contract facts; `PipelineResult::excluded_contracts` lists what was left out and why.
* **`compare_queries` (MCP).** `Inputs::contracts = Some(Arc<ProverBridge>)`. Foreign keys now appear as needed facts of an `equivalent` answer (`rests_on`, with `standalone contract ... (admitted under the <policy> policy)` as origin and, where nothing checks it, the query that counts violations), and `contract_facts_not_used` lists the rest. On the command line, give the manifest to `kumosql mcp serve --contracts` or `kumosql mcp call --contracts`.

### The models' own config facts

A model's `unique_keys` mixes the merge `uniqueKey` of an incremental table, which Dataform uses to match rows and never checks, with the keys of its `assertions`, which Dataform runs. Both entry points read a model's config through `pipeline_equivalence::model_proof_facts` and give the prover only the second kind:

* A merge key alone is not a premise and is never labelled a checked assertion. When a `.sqlx` config can be read again the merge key is told apart exactly; for a compiled graph or `.js` action, a key beyond the model's `assertions` is used only on a table or view (where it can only be an assertion Dataform generated), not on an incremental or computed-type model, where it cannot be told from the merge key.
* Both consumers withhold keys and `nonNull` claims when the model is disabled or its status is unknown. They check the recorded status even when no SQLX text survives. A claim copied from a generated assertion also needs a live action with the matching parent. Without the pipeline, `model_proof_facts` cannot confirm that action and withholds the generated claim.
* Without a bridge the remaining assertions are used as before (`schema.notes()` still says they are declared). With one, they follow its policy through `assertions_denied`, an allow list: only `contractual` admits them, as the declared and asserted facts it is for. `strict` and `snapshot` do not, since a Dataform assertion is neither enforced nor verified here. `exploratory` does not either: it never authorizes a proof (`ProverBridge::apply` writes nothing under it), so a legacy fact must not turn a suggestion into a premise.
* What was left out is listed with its reason (`excluded_contracts`; `model_facts_not_used` in `compare_queries`). The loaded pipeline keeps every key for its other uses (grain, incremental fit, documentation). `compare_queries` builds its proof facts from a copy of the project that holds only the usable keys, so a grain derived from a merge key does not reach the prover either.

`compare_queries` also writes the project's **grains** as unique keys: a declared `uniqueKey`, an assertion file, Malloy and docs keys, `--assume-grain`, and the grain a model's query derives (which may rest on a declared key upstream). With a bridge whose policy is not `contractual`, none of them is written, derived ones included, and each is listed in `model_facts_not_used` with its origin. Under `exploratory` the schema snapshot's REQUIRED columns are left out too. The schema keeps its tables, columns and types. A key can still reach the proof through the bridge, as a contract the caller authorized. Without a bridge nothing changes.

The residual assumptions of the contract facts a proof used are given in the bridge's own words (`assumptions` of the pipeline result and `contract_assumptions` of a `compare_queries` answer). Admission checks whether the premises establish the conclusion under its supported rules. For example, it can extract one conjunct in the same scope. An enforced fact about a different column cannot justify that conclusion. Both consumers flag derived facts because they rely on admission and do not independently validate the derivation.

`compare_queries` never calls a contract fact checked by BigQuery or by this server. A manifest's enforcement and passing checks are claims until the caller authorizes them (`Authorization`), and an authorized claim stays the caller's word: `rests_on` shows `enforcement authorized by the caller, not checked here` or `check result authorized by the caller, not run here`, with the query that counts the violations, and `contract_assumptions` says the claim is `authorized by the caller and not checked by KumoSQL`. `enforced by BigQuery` is kept for a REQUIRED column of the schema snapshot.

`contract_assumptions` is never shortened silently. Its lines are exact and are cut only after every other list. When the answer's `max_bytes` (about 2 KB by default) cannot hold all of them, the answer carries an `incomplete` field (which list, how many lines of how many) and `more` names the `max_bytes` that shows them whole. Read an `equivalent` verdict with an `incomplete` field as resting on premises you have not seen.

Lifting the project's own facts into the bridge's representation is separate work. `consolidate --contracts` proves with a manifest, and `shared_models` still uses `prover_schema(pipeline)` without contracts.

## Typed FD contracts: `kumosql/fd-contract/v1`

`kumosql_contracts::fd::FdContract` parses strict JSON or YAML functional dependency contracts (`#[serde(deny_unknown_fields)]`, Draft 2020-12 schema in `crates/kumosql-contracts/schemas/fd-contract.schema.json` and `crates/kumosql-api/schemas/v1/requests/fd-contract.schema.json`).

| Field | Meaning |
| --- | --- |
| `schema` | required, must be `kumosql/fd-contract/v1` |
| `id` | required contract identifier (non-empty, max 128 chars, no control chars) |
| `table` | required canonical unquoted identifier (`table`, `dataset.table`, or `project.dataset.table`) |
| `kind` | required: `entity`, `rollup`, `pick`, or `as_of` |
| `determinant` | required non-empty list of unique SQL column identifiers |
| `dependents` | required non-empty list of unique SQL column identifiers, disjoint from `determinant` |
| `null_semantics` | optional: `ignore_nulls` (default), `distinct_nulls`, or `not_null` |
| `filter` | optional read-only SQL boolean predicate scoping checked rows |
| `tie_breaker` | required and non-empty when `kind: pick` (`column`, optional `direction: asc \| desc`, optional `nulls_first`); rejected for other kinds |
| `as_of` | required when `kind: as_of` (`effective_from`, optional `effective_to`, optional `granularity`, optional `inclusive_end`); rejected for other kinds |
| `owner`, `description` | optional metadata |
| `source_table` | optional, `rollup` and `pick` only: the table the owner's dependents derive from (with `rule`, which it requires) |
| `rule` | with `source_table`: `source_grain` (optional columns of one source row; they must include the source columns of the determinant), `method` (required for `rollup`, refused for `pick`), `scope_filter` (optional read-only predicate over the source), `order_by` (`latest`/`earliest` only) and `columns` (owner column to source column or scalar expression) |
| `pick_predicate` | optional, `pick` only: a read-only predicate that marks the picked row, instead of or beside `tie_breaker` |
| `dependent_null_semantics` | optional map of dependent to `null_is_value` (default), `ignore_nulls` or `not_null` |
| `aliases` | optional map of determinant or dependent to other names: a name, or `{column, table}` for a name used in one table |
| `related_owners` | optional list of other tables that carry the same FD: a table name, or `{table, filter, check}` (`check: false` only reports it) |

Unfiltered `entity` contracts convert directly to `kumosql_facts::Fact` via `FdContract::to_fact`. `entity` contracts (with or without `filter`) convert to `kumosql_prover::FunctionalDependency` via `FdContract::to_prover_fd`. Every valid contract emits a read-only BigQuery violation query via `violation_sql()` (checked with `kumosql_sql::validate_generated_readonly_query`) and a Dataform `.sqlx` assertion via `dataform_assertion(name)`.

Every field after `description` in the table is optional and additive: a contract without them parses, validates and emits exactly the SQL it did before (`FdContract::is_basic`).

**Derived values (`source_table`, `rule`).** The check SQL recomputes each dependent from the source and compares it with the owner, besides the owner's own FD check. A `rollup` reduces the source rows of a determinant with `rule.method`: `sum`, `min`, `max`, `avg`, `count`, `count_distinct` (a determinant without source rows counts 0), `logical_or`, `logical_and`, `any_value` (every source row must hold one value, `ambiguous_source_value` otherwise), and `latest` / `earliest` (the value of the source row with the highest / lowest `rule.order_by`, nulls last). A `pick` with a source takes the picked row's value (`tie_breaker` or `pick_predicate`). Only rows within `rule.scope_filter` derive the owner. With `rule.source_grain`, a source that is not unique on it is reported (`source_grain_not_unique`). An owner value that differs from the derived one, or a determinant on one side only, is `derived_value_mismatch`. `rule.columns` names the source column (or scalar expression) of an owner column; an unlisted column is read under its alias for `source_table`, else under its own name. Derived values are checked, never used as proof premises.

**Predicate picks (`pick_predicate`).** The picked row is the one row of a determinant within the predicate: the check SQL reports a determinant with more than one such row (`multiple_picked_rows`), and a picked value that disagrees with the rest as before. Without a `tie_breaker` there is no order to analyse, so `check_pick_fd_ties` reports it as `unsupported` (MCP `tie_status: predicate`) and the check SQL decides it. A pick with neither is refused.

**Per-dependent nulls (`dependent_null_semantics`).** `null_is_value` (the default) treats `NULL` as one value: `NULL` beside a value violates, as before. `ignore_nulls` lets `NULL` mean "unknown": only the non-null values of a determinant must agree. `not_null` reports any `NULL` (`null_dependent`) and then agrees as `null_is_value`. A proof cannot rest on an `ignore_nulls` dependent, so `to_fact` and `to_prover_fd` leave it out of the FD; a contract whose every dependent is `ignore_nulls` does not convert (field `dependent_null_semantics`). The contract-wide `null_semantics` still governs the determinant.

**Aliases.** A column with aliases is the same column under another name, in every table (a name) or in one table (`{column, table}`). The check SQL reads a table's columns under its scoped aliases, and `check_fd_contracts` matches consumers that read a dependent under any of its names. Aliases must not collide with other contract columns.

**Related owners.** Each related owner (other than `table` and listed once) gets its own check query, the owner's FD over that table and its optional `filter`, with columns renamed by its scoped aliases (`FdContract::related_owner_checks`). `check: false` only lists the table as related and resolves its name.

### Header-less contract files

Semantic repositories often keep contracts without a `schema` header. Two such shapes are read and mapped onto v1 (`kumosql_contracts::contract_files`); a document that declares `schema` is always read strictly, unknown members refused, and any member a header-less shape does not know is refused too.

* **FD specs**: `version: 1`, `id`, `kind`, `source` (the table), `determinant`, `dependent` (the dependents), and optionally `description`, `where` (the `filter`) and `tie_breaker` as an `ORDER BY` string (`updated_at DESC NULLS LAST, id`). A description over 1,024 characters is shortened, with a note. `check_fd_contracts` reads them (`shape: fd_spec`).
* **Equivalence files**: `version: 1` and `contracts`, a list of entries with `id`, `stand_in`, `canonical`, `mode`, `keys`, `column_map` (stand-in column to canonical column), `rationale`, and optionally `key_coverage` (`both` = `exact`, `stand_in_in_canonical` = `subset`, `canonical_in_stand_in` = `superset`; `equivalent` defaults to `exact`), `grouped`, `stand_in_scope`, `canonical_scope` and `preconditions`. Each entry becomes one stand-in contract. A key mapped to another name becomes a renamed key; an `equivalent` entry with partial coverage, or with a scope written in prose (left out), is read as `consistent`; `preconditions` and `grouped: true` are kept as notes only. `check_stand_ins` and every `--stand-ins` / `stand_ins` / `semantic.contracts` reader take them, and FD tools skip them.

### Contract table names

A contract's table names resolve in the project in this order: the exact key (or the project's own resolution), then the target a model had before the Dataform naming settings (`datasetSuffix`, `namePrefix`: `core.orders` names the `core_dev.orders` a suffix builds), then the one model or declared source with that table name (`method: unqualified`). Several matches are `ambiguous` with their `candidates`; none is `unresolved` (`kumosql_analysis::contract_tables`). Logical names, such as a semantic layer's source names, resolve to their table first when the caller supplies them (MCP `logical_tables`). Rewrites (`replace_stand_in`) resolve strictly: a qualified name is never matched by its table name alone. `check_fd_contracts` emits its check SQL against the resolved keys.

## Typed stand-in contracts: `kumosql/stand-in/v1`

`kumosql_contracts::stand_in::StandInContract` declares that a `stand_in` table/model can substitute for a `canonical` table/model (Draft 2020-12 schema in `crates/kumosql-contracts/schemas/stand-in.schema.json` and `crates/kumosql-api/schemas/v1/requests/stand-in.schema.json`).

| Field | Meaning |
| --- | --- |
| `schema` | required, must be `kumosql/stand-in/v1` |
| `id` | required contract identifier |
| `stand_in`, `canonical` | required distinct canonical table identifiers |
| `mode` | required: `equivalent` (null-safe full parity) or `consistent` (non-null agreement on matched keys) |
| `key_coverage` | required: `exact`, `subset`, or `superset` (`mode: equivalent` requires `key_coverage: exact`) |
| `keys` | required non-empty list of unique join keys: a column name both sides share, or `{ stand_in, canonical }` when the key is named (or computed) differently on each side |
| `column_map` | list of `{ stand_in, canonical, tolerance?, aggregate? }` mappings with distinct source and target columns and optional finite non-negative `tolerance`; required and non-empty unless `pivot` or `stand_in_function` is given. Either side may be a column name or a scalar SQL expression over that table's columns |
| `preconditions` | optional list of read-only SQL boolean predicates scoping both sides before reconciliation |
| `stand_in_scope`, `canonical_scope` | optional lists of read-only SQL boolean predicates over one side only |
| `grouped`, `grouped_side` | optional: with `grouped: true`, the finer side (`grouped_side`: `stand_in`, the default, or `canonical`) is aggregated to the keys before comparing; every mapping then needs an `aggregate` |
| `pivot` | optional: `{ attribute_column, value_column, attributes: [{ attribute, canonical, value?, tolerance? }] }`, stand-in rows of one attribute each that pivot into canonical columns; every mapping then needs an `aggregate` |
| `stand_in_function` | optional: `stand_in` names a SQL function checked against the `canonical` crosswalk table: `{ output, arguments?, tolerance? }` |
| `owner`, `description` | optional metadata |

A contract that uses only shared key names, bare column renames and `preconditions` (`StandInContract::is_basic`) is checked with exactly the query it always was; every field below is optional and additive.

**Expressions.** A `column_map` side, or a side of a `{ stand_in, canonical }` key, may be a scalar expression such as `CAST(legacy_amount AS INT64)` or `UPPER(TRIM(region_code))`. It is parsed, must read only that table's columns (unqualified), and may not contain a subquery, an aggregate, a window function, a lambda, a query parameter or a nondeterministic function (`RAND`, `CURRENT_DATE`, ...). The check query evaluates it on its side.

**Scopes.** `preconditions` filter both sides. `stand_in_scope` filters the stand-in only and `canonical_scope` the canonical table only, so a contract can say that the stand-in rows within its scope are the canonical rows within the canonical scope (for example, a stand-in that holds only active rows of a canonical table that holds every row: `canonical_scope: [status = 'active']`).

**Grouping.** `grouped: true` says the finer side has several rows per key. Each mapping's `aggregate` (`sum`, `min`, `max`, `avg`, `count`, `count_distinct`, `logical_or`, `logical_and` or `any_value`) reduces that side's value to one per key before the comparison. With `any_value`, a key whose rows disagree is reported as `ambiguous_stand_in_value` (or `ambiguous_canonical_value` with `grouped_side: canonical`).

**Pivot.** `pivot` describes a stand-in that stores one row per key and attribute, `(keys..., attribute_column, value_column)`. Each listed attribute becomes a value compared with its `canonical` column, with the optional `value` expression converting `value_column` (for example `SAFE_CAST(attribute_value AS INT64)`). Rows of other attributes are not compared; a key that repeats an attribute is `ambiguous_stand_in_value`.

**Function stand-ins.** With `stand_in_function`, `stand_in` is a function such as `my_dataset.region_of` and `canonical` is a crosswalk table. For every crosswalk row within `preconditions` and `canonical_scope`, `stand_in(arguments...)` must equal `output` (null-safe for `equivalent`, on non-null values for `consistent`). `arguments` default to the keys in order. A function contract has no `column_map`, `pivot`, `grouped` or `stand_in_scope`, its keys are shared names, and `key_coverage` is `exact` or `superset`. Its check reports `function_mismatch` rows.

Every query reports one row per violation with the key and a `violation_reason`: `missing_in_stand_in`, `missing_in_canonical`, `column_mismatch`, `ambiguous_stand_in_value`, `ambiguous_canonical_value` or `function_mismatch`. Errors name the field (`keys[1].canonical`, `pivot.attributes[0].value`, `stand_in_scope[0]`) and never echo SQL text or values.

**Consumers and rewrites.** `check_stand_ins` (MCP) and `check_stand_in_compliance` call a reader compliant when it reads only the stand-in's bare keys and mapped columns, the pivot's attribute and value columns, and the columns `preconditions` and `stand_in_scope` filter on; a column that appears only inside a mapped expression is not covered. The model that builds the canonical table (the model keyed by it, or one that writes it) is listed as an excluded consumer rather than flagged. `replace_stand_in` (and `--stand-ins` on `reduce`, `verify`, `apply-plan`, `plan-refactor`) rewrites a basic contract's readers by renaming columns; a contract with expressions, renamed keys, a `canonical_scope` or `grouped_side: canonical` is rewritten by pointing the reader at a derived table over the canonical table, once its `WHERE` is proved to imply the `preconditions` and `stand_in_scope`. A `pivot`, a function stand-in and a contract grouped on its stand-in side are checked but never rewritten (`pivot_not_rewritten`, `function_stand_in`, `grouped_stand_in_finer`). See [the CLI reference](cli.md#reduce-verify-and-apply-plan-stand-in-contracts).

`violation_sql()` emits a read-only BigQuery reconciliation query (using `FULL OUTER JOIN` for `exact` coverage and `LEFT JOIN` for `subset` or `superset`, validated via `kumosql_sql::validate_generated_readonly_query`). `dataform_assertion(name)` renders the query as a Dataform `config { type: "assertion", ... }` `.sqlx` file without writing to disk or executing any query.

## Unsupported

* Manifest v1 has no derivations (every contract is given), a single evidence record per contract (write two contracts with the same fact for more), values beyond `NULL`, `BOOL`, `INT64` and `STRING`, and no TOML.
* A manifest's `observations`, `enforcement` and `origin` are its author's statements. Enforcement and passing checks count only when the caller authorizes them; nothing here queries the warehouse or runs a check, and an authorization is the caller's word. `origin: warehouse` is provenance only: it grants nothing. Produce evidence with your own checks.
* An authorization is judged with the moment the caller passes (`as_of`), not a clock: a wrong `as_of` lets a future-dated pass through. The admission context's `now` is still used by the policy for expiry and age limits.
* A passing observation with `population` omitted or `unknown` never counts, even when authorized. Admission itself treats an unknown population as non-vacuous; this adapter is stricter because a manifest cannot be audited.
* `ProverBridge::build(graph, evidence, ..)` trusts the evidence table it is given. Fed from `ContractSet::evidence()` it is safe, but only `from_contracts` carries the claim notes.
* Implication between facts: a scoped fact never substitutes for an unscoped one and a stronger check never covers a weaker claim. A contract is used only when exactly its own fact is admitted.
* Facts the schema cannot express (scoped inclusions, unscoped SQL-matching keys, custom kinds) are carried but not yet used by any prover rule. Scoped unique keys are used only to remove a `LEFT JOIN` filtered to exactly their scope. Row predicates are used: [Row conditions in proofs](row-conditions.md). Functional dependencies are used for grouping, `DISTINCT` and tie determinism; see [functional-dependencies.md](functional-dependencies.md).
* Consistency checking is the bounded one described in [facts.md](facts.md).
* Attribution judges one fact at a time, on its own evidence. A fact whose admission changed because of another fact (a conflict, a derived premise a caller added through `into_parts`) is reported `Unattributed`, never as relied on. An uncertain attribution is a missing claim in the notes, not a guess.
