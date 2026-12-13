# From a Dataform assertion to a safe rewrite

An analyst wants to remove an unused `LEFT JOIN` to `customers` from an orders
model. Nothing reads a customer column, but the join can still repeat orders.
The join is safe to remove if each order matches at most one customer.
A unique `customer_id` in `customers` guarantees that condition.

This walkthrough shows how KumoSQL turns a declared Dataform assertion
into a check and uses it as a premise for a conditional proof. The [runnable example](../crates/kumosql/examples/dataform_to_proof.rs)
holds the project as file text in memory. It reads and writes no files, needs
no credentials and makes no network call.

```sh
cargo run --offline -p kumosql --example dataform_to_proof
```

Run this from the repository root with the default `local` feature. If this is
your first build, run `cargo fetch --locked` to cache the dependencies first.

## 1. The Dataform project

`load_from_files` loads two source declarations, a `customers` table and the
orders model. The `customers` table carries one assertion.

```sqlx
config { type: "table", assertions: { uniqueKey: ["customer_id"] } }
SELECT customer_id, region FROM ${ref("customer_records")}
```

The edit removes the last two lines of the orders model.

```sql
SELECT o.order_id, o.customer_id, o.amount
FROM `synthetic-project.raw.orders` AS o
LEFT JOIN `synthetic-project.mart.customers` AS c
  ON o.customer_id = c.customer_id
```

## 2. Assertion facts

[`mine_pipeline`](assertion-facts.md) reads what each assertion guarantees
when it passes, and where it was written.

```text
unique synthetic-project.mart.customers (customer_id) [null_safe matching]
  <- definitions/customers.sqlx:1:50 assertions.uniqueKey
```

The fact says no more than the assertion checks. It is a statement about the
data at the time the assertion runs.

## 3. Checks

[`violation_sql` and `dataform_assertion`](violation-sql.md) turn the fact
back into SQL that returns zero rows exactly when it holds. Run the first
query on the warehouse yourself, or add the generated assertion to the
project.

```sql
SELECT
  _t.`customer_id` AS `customer_id`,
  COUNT(*) AS `violating_rows`
FROM `synthetic-project.mart.customers` AS _t
GROUP BY _t.`customer_id`
HAVING COUNT(*) > 1
```

The example only prints this SQL. It does not run it.

## 4. Contracts

[`ProverBridge::build`](contracts.md) admits the mined facts under the
contractual policy and writes them into a prover schema. The bridge reports
the fact as a premise that is **not authorized by evidence**. A written
assertion is not a measurement of the data.

```text
contract fact unique synthetic-project.mart.customers (customer_id)
  [null_safe matching] is assumed, not established (unverified)
```

## 5. Proof

`prove_equivalent` compares the whole edited model with the original.

| Premises | Result |
| --- | --- |
| Column types only | `NotEquivalent`. One order and two customers with ID 2 give two rows before the edit and one after. |
| Types and the asserted key | `Proven`, outcome `Conditional`. The proof rests on the key and lists it. |

The conditional proof also lists the declared types and two modeling limits.
Runtime errors are not modeled. BigQuery does not enforce keys, so the proof
holds only while the data satisfies them.

## 6. Is the rewrite safe?

`verify_rewrite_admitting` decides whether the edited model
may replace the original.

| Policy | Decision |
| --- | --- |
| `AdmissionPolicy::default()` | Refused. The proof depends on an external premise, the asserted key. |
| `authorized_facts: true` | Permitted. The caller accepts the asserted key. |
| Without the assertion, any policy | Refused. No fact is mined and the prover has a counterexample. |

**The rewrite is safe when the key holds.** The assertion states the key and
the check tests it on the data you run it against. Accepting the premise is
the caller's choice. A snapshot that passes today can fail later, so keep the
assertion in the project after you remove the join.

For a larger version of this decision, with upstream key derivation, report
impact and cost, see the [join removal walkthrough](join-removal-walkthrough.md).
