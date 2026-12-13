# Walkthrough: removing an unused customer join

An orders model left-joins customers but no longer reads any customer column.
Can you delete the join without changing revenue, and who would notice if you
were wrong? This page follows that question through KumoSQL's Rust APIs. It
reports what each API actually returns, including what it cannot establish.

Everything is synthetic and in memory: a Dataform project as file text, a
Tableau workbook as XML text and a few hand-written rows. Nothing connects to a
warehouse, reads credentials, writes a file or edits the project. The example
uses APIs on `main` after #302, not 0.3.0. Run it with:

```text
cargo test --offline -p kumosql --test join_removal_walkthrough -- --nocapture
```

The source is [`crates/kumosql/tests/join_removal_walkthrough.rs`](../crates/kumosql/tests/join_removal_walkthrough.rs).

## The project

| Model | Query |
| --- | --- |
| `raw.orders`, `raw.customer_records` | Declarations with INT64 keys. A customer can have several records |
| `mart.customers` | `customer_id, MAX(region)` grouped by `customer_id` |
| `mart.orders_enriched` | `order_id, customer_id, amount` from orders, `LEFT JOIN customers ON customer_id` |
| `mart.revenue_summary` | `SUM(amount) AS revenue`, `COUNT(*) AS order_lines`, `COUNT(DISTINCT order_id) AS order_count` |
| `mart.customer_regions` | Customers per region. Reads `customers`, never the orders model |
| `mart.finance_export` | An `EXECUTE IMMEDIATE` operation over the orders model |

The workbook has an **Executive Revenue** dashboard (Revenue, Revenue per
Order, Order Lines), a **Customer Footprint** dashboard on
`customer_regions`, and a data source whose custom SQL does not parse.

The proposed edit deletes two lines:

```text
LEFT JOIN ${ref("customers")} AS c
  ON o.customer_id = c.customer_id
```

## 1. Dependency graph versus column impact

`load_from_files` builds the project. The graph says `orders_enriched` depends
on `customers`, and the edit removes that edge
(`build_change_report` lists `reads_removed: [mart.customers]`). Column lineage
(`Pipeline::explain_lineage`) shows that every output of `orders_enriched`
comes from `raw.orders`. The output columns are identical after the edit. A
graph edge alone does not show that any value changes.

`customer_regions` reads `customers` too. `assess_change_with_reports` for a
change to `customers.region` reaches only `customer_regions`, so it is not
affected by an edit to the orders model.

## 2. The safe case: the key comes from upstream grouping

| Evidence | API | Result |
| --- | --- | --- |
| Premise source | `fact_propagation::propagate_pipeline` | `unique(customer_id)` on `mart.customers`, rule `group/key_unique`, from no assumed fact |
| Unused joined columns | `output_columns`, lineage | `customers` offers `customer_id, region`. Only the `ON` reads `customer_id` |
| Multiplicity argument | `certificate::record`, `replay` | `GroupedInt64Unique`, `AtMostOneMatch`, `RemoveUnusedLeftJoin`, for the one-column shape `SELECT o.order_id ... LEFT JOIN (SELECT customer_id ... GROUP BY customer_id)` |
| Whole edited query | `pipeline_equivalence::inlined`, `prove_equivalent`, `assess` | **Unresolved** (inconclusive). The certificate returns `Unsupported` for it: version 1 records only the one-column shape |
| Orders model with the derived key as a schema fact | `prove_equivalent`, `assess`, `admission` | **Conditional**. The key is an external declared fact. Refused by default and with `authorized_facts` |
| Rows, including order 99 with no customer and two records for customer 10 | `evaluate_sql` | Same rows before and after. Revenue 220 both times |

The evaluation is evidence about one database. It is not a proof. KumoSQL can
explain why revenue should be preserved: grouping makes each customer unique,
so each order matches at most once, and the joined columns are never read. It
cannot yet prove the whole edited query, and it does not admit the removal.

## 3. Only a declared uniqueness contract

`ContractSet` with `Contract::declared(unique(customers.customer_id))` is
admitted by `ProverBridge::from_contracts` under the contractual policy. Its
note says it is "assumed, not established". The proof is **conditional** on
that key. The default policy refuses it as an `external_premise`.

A contract scoped to rows with a region is *carried*, not converted. The schema
cannot state a scoped key, so the prover gets nothing and finds a witness.

To establish the key, run the zero-row check from `violation_sql`, or add the
Dataform assertion from `dataform_assertion`:

```sql
SELECT _t.`customer_id` AS `customer_id`, COUNT(*) AS `violating_rows`
FROM ${ref("customers")} AS _t
GROUP BY _t.`customer_id`
HAVING COUNT(*) > 1
```

Without a contract, `prove_equivalent` names the same obligation in
`conditions`, with its own check query.

## 4. Fanout: one order, two customer records

If the orders model joins `raw.customer_records` directly, `prove_equivalent`
finds a checked witness. Both policies refuse the edit with reason `witness`.
On one order of 100 with two records for its customer:

| Measure | Before | After | Prover, per measure |
| --- | --- | --- | --- |
| `revenue` | 200 | 100 | Witnessed difference |
| `order_lines` (`COUNT(*)`) | 2 | 1 | Not proved separately |
| `order_count` (`COUNT(DISTINCT order_id)`) | 1 | 1 | Conditional on a key it does not need |

A distinct count cannot observe duplicated rows, so it keeps its value. As
bags of rows, `check_containment_with` refutes the edit. As sets, the result
is inconclusive, so the removal is still not admitted.

## 5. Impacted models, dashboard fields and cost

For each output column of the orders model, `assess_change_with_reports` reaches
`revenue_summary`. It lists `finance_export` as an unknown reader
(`unparsed_model`). The workbook's custom SQL source is reported as unread.
Neither is guessed.

Report declarations come from the workbook itself (`tables_read`,
`find_field`), with `partial` coverage. Changes on the orders model alone make
Executive Revenue only *possibly* affected. Asking about the summary columns
whose values change on the fanout rows makes these fields *affected*:

| Dashboard field | Evidence path |
| --- | --- |
| Revenue | `orders_enriched` → `revenue_summary.revenue` → Revenue → sheets Revenue KPI and Revenue per Order (through the calculation) |
| Order Lines | `orders_enriched` → `revenue_summary.order_lines` → Order Lines. Lineage has no source column for `COUNT(*)`, so only evaluation reveals it |

Orders (`order_count`) and Customer Footprint are not affected.

Cost: with no input, `build_change_report` reports `{"basis": "unavailable"}`.
A caller-supplied `{"basis": "estimate", "before": 12.5, "after": 7.5}` is
returned unchanged. KumoSQL does not compute or extrapolate savings.

## What is missing

* **Grouping as a key in proofs (#107).** The prover does not use uniqueness
  from an inlined `GROUP BY` for join removal. The certificate rule uses it, but
  only for its version 1 shape.
* **Join type premise (#302).** A declared-key join elimination records
  `join columns ... have the same INT64 type (declared)`. Admission does not
  recognize this text, so it stays external. Even with `authorized_facts`, both
  `admission` and `search_deletions_admitting` refuse the removal.
* **Distinct and set observations.** `COUNT(DISTINCT ...)` is proven only on
  the condition of the key, and set containment is inconclusive.
* **Row-count impact.** Column-level impact cannot represent a change in row
  multiplicity, and lineage does not trace `COUNT(*)`.
* **Workbook adapter.** No API converts a workbook's fields into report
  declarations with roles. This example builds them by hand from
  `find_field`.
