# Prometheus: replay, not search (#183)

Can an untrusted producer submit a chain of local rewrites without deciding
what was assumed? Here the answer is yes for seven oriented laws on a small
typed language. The checker accepts data, never producer-supplied Lean code.
Its conclusion is **successful result bag equality under the returned facts**,
not validation of those facts or permission to substitute SQL in production.

## Reproduce offline

From this directory, use Python 3.12 (standard library) and an existing Lean
4.24.0 executable. For example, in PowerShell:

```powershell
$lean = "$env:TEMP/kumo-lean-6cc5ed6838/lean-4.24.0-windows/bin/lean.exe"
python run.py --lean $lean
$case = 'smoke_count_column_vs_count_star'
Get-Content "certs/$case.cert" | python run.py --lean $lean --case $case
Get-Content certs/shared_join.cert | python run.py --lean $lean --case $case
```

The last command **should fail** (exit 1, unknown); the first two should
exit 0. Supply a trusted case name separately from stdin. Unknown case names
are argument errors. Only accept a successful exit with an `accepted:` result
in single-case mode. No SQL, database contents or submitted lines are logged.
The runner reads repository fixtures, sets a fresh private `LEAN_PATH`, builds
the module in a temporary directory and removes it on exit. No Cargo, package
installation, harness run, warehouse, remote proof service or cache required.

Expected suite: five accepted files plus a three-step nested-filter check,
30 rejections (including seven individual premise withdrawals), then
`bag controls passed`. Lean checks with warnings as errors. `#print axioms`
reports only `[propext, Quot.sound]` for `decreases`, `localSound`,
`checkSound` and `joinWitnesses`. No bounded enumeration justifies acceptance.

## What the fixed cases contribute

`run.py` pins the four complete `crates/kumosql/tests/fixtures/four_mode_smoke`
JSON inputs by SHA-256 after newline normalization and checks `proved` in
`four_mode_floor.json` at each fixture's weakest mode (base `15aa16db88e9`).
Drift stops the run. That floor records raw answers, **not** proof evidence.
Neither the floor nor the expected label participates in Lean replay.

| Fixed ID (without `smoke_`) | Raw mode | Manually bound typed trace |
| --- | --- | --- |
| `count_column_vs_count_star` | contracts | `COUNT(customer_id) AS n` → `COUNT(*) AS n` on orders filtered to present customer IDs → `COUNT(*) AS n` on all orders |
| `not_null_filter_is_redundant` | contracts | Project `order_id` after that filter → project it directly |
| `distinct_on_unique_key` | contracts | DISTINCT on `(order_id, amount)` → preserve multiplicities |
| `group_by_equals_distinct` | sql | Group `customer_id` without aggregates → DISTINCT, one group for NULL |

The count intermediate is a real change of input and aggregate. Its first
step uses no facts (`countP` equals filtered length); only the second needs
`orders.customer_id:NOT_NULL`, just as in the filter case. The key case uses
`orders.order_id:UNIQUE_NULLS_EQUAL` as in the harness, **not** a SQL uniqueness
constraint permitting repeated NULLs. The three contract cases are not on
the credited floor; the grouping case is. No new scoring, #177 coverage or
independent SQL verification is claimed. In particular this does not discharge
other assumptions in an existing prover's ledger.

## Checker and trust boundary

`Replay.lean` defines the semantics, trusted requests, decoder and proof.
The input is one header followed by one or more lines. Use LF or CRLF and
at most one final newline. Empty fact lists leave the final separator intact.

```text
case@snapshot/successful-bags-v1|conditional-or-scoped|fact;fact;...
rule|case@snapshot/successful-bags-v1|before|after|output-schema|step-facts
```

Only the rule name selects a candidate. `edge` regenerates the entire line
from the current typed query, trusted scope and `advance`; there is no free
identifier lookup, self-attestation, alternative schema or step reference.
`schema` includes ordered labels, types and nullability. Exact typed adjacency
and goal equality matter even for matching schemas. `decreases` proves a
strictly falling natural rank, so a valid cycle cannot exist. Nested redundant
filters allow arbitrarily long traces (`collapse`).

The Layer 1 identity is the trusted request scope together with a closed
`Fact` constructor. Its wire name binds the table, column, predicate and
reachability where applicable. The producer cannot create or authorize facts.
`walk` concatenates required facts in use order, including repeated uses;
`check` compares the whole header and verifies authorization. `scoped` means
no Layer 1 facts, **never** an all-errors claim. Invalid replay means unknown,
not a counterexample. The tests change snapshot, scope, intermediate schema,
goal, fact binding, predicate, reachability, authorization and claim strength;
they also try circular evidence, foreign and retargeted edges, reordered,
truncated, extended and malformed traces.

`checkSound` quantifies over every request, line list, returned fact list and
finite database. Given acceptance it proves the exact header and authorization,
then, assuming only the returned facts hold on that database, identical schema
and multiplicity for **each** output value. `localSound` proves each law;
`walkSound` composes these equalities by induction, with no chain or row bound.

Trusted outside this theorem: the Lean toolchain/runtime, IO, case selection,
fixture pinning, manual SQL-to-query and assertion-to-fact bindings, and the
interpretation of the types and operations. Snapshot 1 is a synthetic caller
label, not authenticated freshness. Refresh it and the authorization list when
inputs change. No SQL parser, actual Layer 1 service, catalog, credential or
producer is called. Cells use nullable mathematical integers; COUNT is an
unbounded natural with one output even for empty input. INT64 labels describe
successful, representable SQL results only. The model excludes overflow and
error behavior, order, casts, collations, volatile expressions, arbitrary joins
and predicates, and schema evolution. Inputs are synthetic text, not hardened
against resource exhaustion. An invalid certificate does not rule out another
proof or a different sufficient contract.

## Shared evaluation, not a discovery

`shared_join` projects a non-null string payload, including duplicates, after
an inner join `orders.customer_id = customers.id` and a left join on that
customer ID to `tags.customer_id` with `tags.active` true. `expand` uses the
ordinary nullable integer equijoin multiplier: zero for NULL, otherwise
`parents(k) * max(1, active(k))`. No right columns survive. This multiplier
is the **definition** of this specialized join model, not a verified lowering
from general SQL. The two steps remove the tags, then the parent join.

`joinWitnesses` proves four isolated failures. Each row below gives one order,
keeps the other three facts, violates the named fact, and changes multiplicity
of payload `x` relative to one copy. All multiplicity bounds concern only
non-null keys referenced by orders.

| Withdrawn fact | Order key | Parent IDs | Active tag keys | Copies after joins |
| --- | --- | --- | --- | --- |
| Present | NULL | none | none | 0 |
| Covered | 1 | none | none | 0 |
| At most one parent | 1 | 1, 1 | none | 2 |
| At most one active tag | 1 | 1 | 1, 1 | 2 |

Separately, the suite retracts each authorization from the same good certificate
and checks rejection. A good bag keeps two `x` and one `y` despite inactive
and NULL activity and duplicates on unreachable keys. A balanced failure loses
`y` and doubles `x` while preserving total row count.
