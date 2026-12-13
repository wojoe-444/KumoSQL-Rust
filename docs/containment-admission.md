# Containment admission

`kumosql_prover::containment::check_containment` asks whether every row of a
narrow query is a row of a broad one. Its `ContainmentStatus::Contained`
describes a proof. It does not grant permission to rely on that proof. This
page covers the decision that does (#302). It applies the policy of
[Admission in Rust](equivalence-contract.md#admission-in-rust) to the
containment question and keeps that question separate from equivalence.

## The claim

A containment result states one claim. For bags, `broad` returns every row of
`narrow` at least as often. For sets, `broad` returns every row of `narrow`.
The claim has these limits.

* **Direction.** Only `narrow` within `broad` is claimed
  (`ContainmentDirection::NarrowWithinBroad`). The converse is a separate
  check with its own premises.
* **Semantics.** Bag containment implies set containment. Set containment
  says nothing about multiplicities. A bag witness, a row returned too
  often, does not refute set containment. A set witness refutes both.
* **Positions only.** Rows are compared by column position. Output names and
  types are never compared, and the schema is not checked.
* **Successful runs.** Unless every operation of both queries is shown unable
  to fail, the proof covers only inputs on which both queries succeed.
* **Premises.** The proof holds under every recorded assumption.
* **Not equivalence.** Containment in both directions is still not
  equivalence. `SELECT a FROM t` and `SELECT DISTINCT a FROM t` contain each
  other as sets, yet `prove_equivalent` refutes them as bags. Prove a
  replacement with `prove_equivalent` and decide it with `admission`.

## API

```rust
use kumosql_prover::containment::{ContainmentPolicy, ContainmentSemantics};
use kumosql_prover::{check_containment, AdmissionPolicy};

let result = check_containment(narrow, broad, Some(&schema));
let decision = result.decision(
    narrow,
    broad,
    Some(&schema),
    &ContainmentPolicy {
        semantics: ContainmentSemantics::Bag,
        columns_by_position: true,
        admission: AdmissionPolicy::default(),
    },
);
if decision.admission.permitted {
    // rely on narrow ⊆ broad, by position, as bags
}
```

* `assess_containment(narrow, broad, &result, schema)` returns a
  `ContainmentAssessment`. It holds the `ProofOutcome`, the direction, the
  observation (`semantics`, `names: false`, `types: false`), the method,
  every consumed `Premise` with its `PremiseKind` and `Discharge`, an
  `UnresolvedCause`, and whether each query is deterministic on its own,
  with and without declared facts.
* `decide_containment(&assessment, &policy)` returns one `Admission` with
  machine-readable `AdmissionReason`s.
* `ContainmentResult::decision` does both and returns a
  `ContainmentDecision { assessment, admission }`. It serializes to JSON.
* `ContainmentResult::unsupported` (JSON `unsupported`, omitted when false)
  marks an unknown result caused by input the checker could not read or
  model.

Pass the same `narrow`, `broad` and `schema` that produced the result. SQLX
inputs are paired and bound the way the check read them.

## Outcomes

| Result | Outcome |
| --- | --- |
| `NotContained` | `witnessed_difference`. The witness takes precedence over any premise attached to the result |
| `Unknown`, `unsupported` | `unresolved`, cause `unsupported` |
| `Unknown` | `unresolved`, cause `inconclusive`. Containment has no time budget, so the cause is never `timed_out` |
| `Contained` with an external premise | `conditional` |
| `Contained` otherwise | `scoped`. Names and types are not compared, so a containment is never `unconditional` |

## Decision

`ContainmentPolicy::default()` relies on bag containment over named, typed
columns and authorizes no premise. It refuses every containment, because
names and types are never compared. Set `columns_by_position` when the caller
reads the columns by position, or after it has checked separately that both
queries return the same columns in the same order with the same names and
types.

The decision refuses each of these cases.

* A witness that refutes the semantics the caller relies on (`witness`). A
  bag witness for a set use is `out_of_scope`.
* An unresolved result (`unsupported`, `inconclusive`).
* A set containment for a bag use (`out_of_scope`).
* Positional evidence without `columns_by_position` (`out_of_scope`).
* A query whose rows depend on how ties are broken (`out_of_scope`). The tie
  check reads declared keys only when `admission.authorized_facts` is set.
* The successful-results scope, unless `admission.accept_error_scope` is set
  (`out_of_scope`).
* An external premise (`external_premise`), unless it is a declared key,
  foreign key, NOT NULL or no-NaN fact and `admission.authorized_facts` is
  set. A recognized NaN, float-ordering, tie-breaking, routine, exact
  arithmetic or name-resolution premise stays external. So does any text
  `admission` does not recognize, such as the stable `CURRENT_*` note or the
  masked SQLX note.

A permitted decision lists `proven` first, then each authorized premise as
`authorized_premise`.

### Discharges

Premise kinds are recognized as `admission` recognizes them, by identity
with the recorded texts and the supplied schema. Discharges hold for every
database.

* `ERRORS_ASSUMPTION` is discharged only when no operation of either query
  can raise an SQL error (`admission::query_cannot_fail`). Otherwise it is a
  scope.
* `NAN_ASSUMPTION` is discharged only when neither query can read or compute
  a FLOAT64 value (`admission::query_has_no_float`). That requires every
  table to be declared with a complete column list of known types.
  `stronger filter over the same rows` always records this note.
* `DECLARED_FACTS_NOTE` is discharged when no declared key, foreign key, NOT
  NULL or no-NaN fact is consumed.
* Declared types and column lists are inputs.

Containment does not use the equivalence discharge for queries that parse to
the same tree. That discharge suits an unchanged query, where one execution
replaces another of identical text. A containment compares the rows of two
executions. Two runs of `SELECT a FROM t ORDER BY b LIMIT 1` can return
different rows, and two runs of `RAND()` or `CURRENT_DATE()` can differ. Every
premise and the tie check therefore stand on their own, and identical text is
never admitted on that ground alone.

## Audit

Read at `a2c005c`.

| Site | Finding | Status |
| --- | --- | --- |
| `ContainmentResult::contained` | Status read only. The workspace's only callers outside the module are tests (`crates/kumosql/tests/sqlx_public_api.rs`). No production code edits on a containment result | Documented as evidence only. `ContainmentResult::decision` is the decision |
| `prove_contained` "equal" | A positional bag proof (`compare_names: false`) reported as containment. Read as an equivalence, it would skip names and the second direction | Assessed as `scoped`, with refusal unless `columns_by_position`. No path turns it into an equivalence |
| Set semantics | The set check proves bag equality of the raw queries first, then compares `DISTINCT` observations. A set proof was not marked as unusable for a bag use | The policy names the semantics relied on. `Set` never serves `Bag` |
| Witnesses | A bag witness was not distinguished from a set refutation | A bag witness for a set use is `out_of_scope`, not `witness` |
| `stronger_filter` | Always records `NAN_ASSUMPTION` and `ERRORS_ASSUMPTION` | Discharged only structurally. Otherwise conditional or scoped |
| Judged inner limits, tie-breaking | Declared-key and `SAME_TIE_BREAKING_ASSUMPTION` premises | External until authorized (keys) or always (tie-breaking). The tie check runs per query |
| Identical tie-dependent text | `SELECT a FROM t ORDER BY b LIMIT 1` is proved within itself by "equal" with no tie premise recorded, with or without `same_tie_breaking`. Two runs can return different rows | Refused by the per-query tie check, even with every premise authorized. The equivalence same-text discharge would call it deterministic |
| Dynamic SQLX identity | Records the masked-expression premise | Unrecognized, so external |
| Unknown results | No way to tell unsupported input from an inconclusive search | `ContainmentResult::unsupported` for unreadable or unpaired input, and for a top-level equality attempt the prover could not read |

Suggested replacement for the `containment.rs` row in the consumer audit of
`docs/equivalence-contract.md`:

> | `kumosql-prover` `containment.rs` | Containment results | `ContainmentResult::decision`, `assess_containment` and `decide_containment` classify and decide containment under a `ContainmentPolicy`. `contained()` stays evidence. No production consumer. See [containment admission](containment-admission.md) |

## Limits

* The decision does not check names, types or arity. `columns_by_position`
  states that the caller has handled them.
* No time budget exists, so search cost is unbounded by this API.
* NaN is disclosed, not modeled. Without a declared complete non-FLOAT64
  schema, every `stronger filter` proof stays conditional.
* The `unsupported` flag reads the top-level equality attempt and input
  errors only. A construct that defeats only the stronger-filter or
  set-operation steps stays `inconclusive`.
* A witness is checked on the local evaluator (`kumosql-eval`). It makes no
  claim about how a warehouse orders evaluation.

Run `cargo test --offline -p kumosql-prover --test containment_admission`.
