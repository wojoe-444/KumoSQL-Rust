# Proving a grouping rewrite and generating checks

This walkthrough requires the [CLI built from a checkout](cli.md#unreleased-commands-on-main).
The published 0.3.0 CLI lacks `prove`, `checks` and `facts`.

Suppose rows of table `t` with the same `a` always have the same `b`. This [functional dependency](functional-dependencies.md) allows a query to group by `a` and take one representative `b`. It still allows duplicate rows.

The [example files](../crates/kumosql-cli/tests/fixtures/proofs) contain two queries.

```sql
-- grouped.sql
SELECT a, b FROM t GROUP BY a, b
```

```sql
-- representative.sql
SELECT a, MAX(b) AS b FROM t GROUP BY a
```

Without the dependency, rows `(1, 10)` and `(1, 20)` produce two groups in the first query and one in the second. The [contract manifest](contracts.md) in `fd.json` states the premise explicitly.

```json
{
  "schema": "kumosql/contracts/v1",
  "contracts": [{
    "id": "a_determines_b",
    "fact": {
      "kind": "functional_dependency",
      "relation": "t",
      "determinant": ["a"],
      "dependent": ["b"]
    }
  }]
}
```

Run these commands from the example directory with `kumosql` on your path.

```sh
left='SELECT a, b FROM t GROUP BY a, b'
right='SELECT a, MAX(b) AS b FROM t GROUP BY a'
kumosql prove "$left" "$right" --schema schema.json
kumosql prove "$left" "$right" --schema schema.json --contracts fd.json --pretty
kumosql checks fd.json --pretty
kumosql facts project --pretty
```

The first comparison finds a counterexample. The second returns `proven` and lists the dependency in `assumptions`. The accompanying table schema provides column names and types. Keep table names consistent across the queries, schema and contracts. Keys, nullability and dependencies for this command come from contracts.

## How to read a proof

`prove` accepts [inline SQL or SQLX](cli.md#inline-queries). Use `-` on one side to read from stdin. Invalid query syntax is an input error. It compares bags of rows, including multiplicities and output column names, ignoring row order. The [prover's limitations](equivalence-contract.md) apply. A successful command exits with zero for all three results.

| `status` | Meaning |
| --- | --- |
| `proven` | Equivalent within the supported model, subject to the listed assumptions |
| `not_equivalent` | Different output columns or a checked counterexample under the applied facts |
| `unknown` | Inconclusive, including unsupported reasoning, unstable results and conditional proofs |

Read `reason`, `method`, `limitations`, `assumptions` and `contract_assumptions` together. Suggested `conditions` are additional premises. Their `check_sql` counts violations and a zero count means success. The command never assumes those suggestions. It omits raw parser diagnostics, normalized queries and counterexample rows.

Supplying a manifest selects the contractual policy. Live declarations and assertions are assumptions. KumoSQL grants no trust to claims of enforcement or passing checks. Failed checks, disabled sources and hypotheses cannot justify a proof. A source with an expiry lacks a clock to establish freshness here. The bridge preserves scope and NULL matching. `applied_facts` lists fact IDs supplied to the prover, which can include facts unnecessary for this particular comparison. `excluded_contracts` explains exclusions and ignored claims. A refutation with excluded facts applies only to the premises that reached the prover.

## Reuse Dataform assertions

`facts` reads a local Dataform project. Each `mined` record has a fact ID, source location when available, shape and enabled status. The [assertion miner](assertion-facts.md) reports unsupported claims in `unmined`, including incremental merge keys. Loader gaps appear in `unread`. The `manifest` entries follow the mined records in order. Disabled and indeterminate assertions export as disabled contracts.

Both `checks` and `prove --contracts` accept a manifest (8 MiB maximum) or a saved facts report (32 MiB maximum, with the same manifest limit). Only the embedded manifest supplies evidence. Review it before using it. To save the report yourself, redirect stdout to a UTF-8 file or use Python.

```python
import json
from pathlib import Path
import kumosql

left = "SELECT a, b FROM t GROUP BY a, b"
right = "SELECT a, MAX(b) AS b FROM t GROUP BY a"
proof = kumosql.prove(left, right, contracts="fd.json", schema="schema.json")
print(proof["status"], proof["assumptions"], proof["contract_assumptions"])

report = kumosql.facts("project")
path = Path("assertions.json")
path.write_text(json.dumps(report), encoding="utf-8")
for check in kumosql.checks(path)["checks"]:
    print(check["id"], check["violation_sql"], check["dataform_assertion"])
```

## Review generated checks

`checks` renders every contract in order, including disabled entries marked `disabled`. Each format independently reports `generated` or `unsupported` with a reason. For generated checks, `violation_sql.sql` returns zero rows when the fact holds. The dependency check detects both multiple distinct values and a mix of NULL and non-NULL values under one key. `dataform_assertion.source` contains SQLX with a suggested `file_name`. One- and two-part names use Dataform references. Fully qualified paths stay literal tables with no implicit Dataform dependency. Review any required dependencies before installing an assertion. Duplicate facts share a suggested filename.

These operations read local files only. They never execute a warehouse query, write an assertion, or verify a claim against live data. Reports can contain identifiers, predicate values and generated SQL. Treat saved output as sensitive. See [violation SQL](violation-sql.md) for detailed semantics and `kumosql schema facts`, `kumosql schema prove` and `kumosql schema checks` for the output schemas.
