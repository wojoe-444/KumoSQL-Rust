# Proving a grouping rewrite and generating checks

Install the [0.4.4 CLI](cli.md#published-cli-044) to run this walkthrough.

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

Read `reason`, `method`, `limitations`, `assumptions` and `contract_assumptions` together. Suggested `conditions` are additional premises. Their `check_sql` counts violations and a zero count means success. The command never assumes those suggestions. It omits raw parser diagnostics and normalized queries. The rows of a counterexample can hold literals of both queries, so they are left out unless you add `--counterexample`.

Supplying a manifest selects the contractual policy. Live declarations and assertions are assumptions. KumoSQL grants no trust to claims of enforcement or passing checks. Failed checks, disabled sources and hypotheses cannot justify a proof. A source with an expiry lacks a clock to establish freshness here. The bridge preserves scope and NULL matching. `applied_facts` lists fact IDs supplied to the prover, which can include facts unnecessary for this particular comparison. `excluded_contracts` explains exclusions and ignored claims. A refutation with excluded facts applies only to the premises that reached the prover.

## Prove an edit by congruence

A whole-query proof fails on blockers that have nothing to do with the edit: a `QUALIFY ROW_NUMBER()` over tied rows in one CTE keeps the whole model `unknown` even when the edit rewrites a different CTE. Congruence mode proves the edit where it is made:

1. It aligns the two parse trees and finds the changed subtrees: a CTE body (`with:name`), a derived table that opens a `FROM` clause (`from:alias`), a set-operation branch (`branch:N`), or the query of a block whose own select changed (`body`). A changed projection item, `WHERE` or `GROUP BY` sits in the block that holds it; `changed` names the clauses.
2. It proves each changed subtree with the same prover as `prove`. The CTEs a subtree reads are opaque tables, so the proof holds whatever they contain, and unchanged deterministic CTEs are spelled out when a proof needs their definition. The subtree must return the same bag with the same output column names in the same positions. A later CTE, `SELECT *`, `UNION`, `USING` or positional read therefore sees the same columns; a swapped-order variant is never proven.
3. It proves the context outside the changed subtrees is the same tree on both sides and is stable.

`semantic-parity --congruence` runs it and adds a `congruence` object to the report: `applied`, `fallback_reason`, the `subtrees` (path, kind, changed clauses, status, proof method and assumptions each) and `shared_nondeterminism`. The proof method is `proven by congruence`. When the contexts differ anywhere (another CTE list, another join, a changed subtree that is not proven, a CTE that shares a declared table's name, dynamic SQLX), the whole-query proof is used and `fallback_reason` says why. Congruence reads bag comparisons with output names only; ordered or positional-name comparisons use the whole-query proof.

**Nondeterminism.** A changed subtree that is tie-dependent or volatile is refused unless the ordinary prover proves it under its own rules (a unique key that covers the ordering, for example): BigQuery may evaluate each reference to a CTE separately. A context that holds `RAND`, `LIMIT` without `ORDER BY` or another hard blocker is refused. A tie-dependent clause that both sides share unchanged (`ROW_NUMBER()` over tied rows, `ANY_VALUE`) is admitted only when you state the assumption with `--shared-choice`: *the engine makes the same arbitrary choice for identical inputs*. The assumption is listed in `assumptions` and is not one the admission policy recognizes, so no default or authorized policy permits automatic use of such a proof. A relation that holds such a clause and is read more than once refuses congruence. Changing the `ORDER BY` of the tied window changes the clause itself: the subtree is not proven.

Each shared clause is reported under `shared_nondeterminism` as a data-quality finding with its `location`, the `clause`, the output `columns` whose values can change from run to run and a `suggestion` (the window's `ORDER BY` extended until it is a unique key). The finding is reported even when the proof is not made.

```bash
kumosql semantic-parity "$model" "$edited_model" --congruence --shared-choice --pretty
```

The Rust entry point is `kumosql_prover::prove_by_congruence(left, right, &CongruenceOptions)`. The refactor and reduction checks take the same option: `ProveModelsOptions::congruence` and `shared_choice` (the refactor check, [`prove_models`](refactor.md)) and `MinimizeOptions` and `ReduceOptions` `congruence` and `shared_choice` (the reduction check), all off by default. On the command line, `minimize`, `reduce`, `verify`, `apply-plan` and `plan-refactor` take `--congruence` and `--shared-choice` too. `consolidate` does not: a fold adds `WITH` tables, so its two queries never share the identical context congruence needs. A proof that rests on the shared-choice assumption is reported as proven and never admitted.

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
