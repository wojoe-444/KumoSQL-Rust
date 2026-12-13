# Can we remove the customer join?

**Yes, for the grouped customers model in this example.** The upstream
`GROUP BY customer_id` produces at most one row per customer. Both sides of
the join use INT64 keys. Each order therefore has either one match or one
NULL-padded row, and every selected value comes from orders. Removing this
`LEFT JOIN` preserves the rows, including duplicates and unmatched orders.

If the model reads raw customer records instead, a single order of 100 can
contribute 200 to revenue. Removing the join would change what the dashboard
reports. With only a declared key, the answer depends on that declaration.

## Reproduce the decision

The [Rust test](../crates/kumosql/tests/join_removal_walkthrough.rs) uses a
synthetic Dataform project, a Tableau workbook and a few rows, all in memory.
It requires the admission APIs added in [#385](https://github.com/wojoe-444/KumoSQL-Rust/pull/385).
It makes no warehouse calls and writes no project files.

```sh
cargo test --offline -p kumosql --test join_removal_walkthrough -- --nocapture
```

The edit removes the last two lines of the orders model.

```sql
SELECT o.order_id, o.customer_id, o.amount
FROM ${ref("orders")} AS o
LEFT JOIN ${ref("customers")} AS c
  ON o.customer_id = c.customer_id
```

The compiled graph loses the edge from `mart.orders_enriched` to
`mart.customers`. Column lineage traces every output back to `raw.orders`,
both before and after the edit. Neither check alone can tell us how many
times each order contributes to revenue.

## How the grouped case earns approval

1. `propagate_pipeline` derives the key from the upstream query, which groups
   customer records by ID and selects `MAX(region)`. The fact graph records
   the rule `group/key_unique`. There is no assumed key or warehouse evidence.
2. The strict contract bridge cannot certify grouping from a fact graph
   alone. The test independently compares both versions of the customer
   model with the exact parsed query that groups solely by customer ID.
   It rejects a raw projection and grouping by both customer ID and region.
   Only then does the test pass the derived key into the orders model schema.
   This check is specific to the example.
3. The prover checks the **entire edited orders model** against the original.
   Its theorem remains conditional on the key. The rewrite verifier accepts
   the edit when the caller authorizes the key checked in step 2.
   Runtime errors remain observable. The default policy alone cannot tell
   where a schema key came from.
4. On the sample rows, customer 10 has two raw records and order 99 has
   no match. Both versions produce the same three rows and revenue of 220.

The project proof uses the upstream derivation and the model proof together.
When every source is inlined into a single query, the prover still reports
`unresolved` ([#113](https://github.com/wojoe-444/KumoSQL-Rust/issues/113)).
A separate replayable certificate checks the multiplicity argument for a
single projected column. Certificate version 1 cannot represent the full model.

## What if uniqueness is only declared?

The contractual policy can pass an unverified declaration to the prover.
The default rewrite policy refuses the resulting conditional proof. A caller
who explicitly accepts that assumption can obtain the proposed deletion.
That choice does not establish that the data satisfies the key.

A contract covering only rows with a region cannot justify removal. The
bridge retains the restriction and leaves the whole-table key absent.
The prover then finds a counterexample.

The test generates a zero-row violation query and a Dataform assertion.
The following assertion body returns any duplicate customer IDs.

```sql
SELECT _t.`customer_id` AS `customer_id`, COUNT(*) AS `violating_rows`
FROM ${ref("customers")} AS _t
GROUP BY _t.`customer_id`
HAVING COUNT(*) > 1
```

A passing run checks the inspected data. A future snapshot could differ.

## What changes with duplicate matches?

Joining directly to `raw.customer_records` removes the grouping guarantee.
The prover finds a witness and both policies block the edit. The local
evaluator shows the following results for one order and two matching records.

| Measure in `mart.revenue_summary` | With join | Without join |
| --- | ---: | ---: |
| Revenue | 200 | 100 |
| Order Lines, using `COUNT(*)` | 2 | 1 |
| Orders, using `COUNT(DISTINCT order_id)` | 1 | 1 |

The extra row repeats the order ID. The distinct count stays the same,
although the prover currently asks for a key even for this measure
([#107](https://github.com/wojoe-444/KumoSQL-Rust/issues/107)). Bag
containment fails and set containment is inconclusive.

## Who would see the change?

The test follows the affected summary fields into the **Executive Revenue**
dashboard. It builds report declarations from workbook table reads and field
references. Coverage is partial.

| Path from `orders_enriched` | Evidence |
| --- | --- |
| `amount` → `revenue_summary.revenue` → Revenue KPI and Revenue per Order | Column lineage, the changed total and the workbook calculation |
| Row count → `revenue_summary.order_lines` → Order Lines | The evaluator exposes the change. Column lineage has no source column for `COUNT(*)` |

Orders is unchanged on these rows. The **Customer Footprint** dashboard
reads `customer_regions` through a separate branch and is unaffected.
The dynamic `finance_export` operation and a workbook source with unreadable
custom SQL remain unresolved.

**Cost is unavailable** unless the caller supplies figures. The test checks
that the change report preserves the caller's estimate and its stated basis.
