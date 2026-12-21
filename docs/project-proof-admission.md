# Admission in project consumers

Before using a project proof to make an edit, check the admission decision.
The [Rust policy](equivalence-contract.md#admission-in-rust) evaluates the
proof under the caller's assumptions. Project consumers also check the
dependencies and output names involved in the edit.

The observation covers row values and names. Callers that depend on exact
output types must check those separately. Model reuse verifies the SQL
with the model definition substituted. Before reading a stored result,
the caller must also establish that it represents that definition on the
same input snapshot. An admission cannot certify a table's freshness.

Every consumer follows the same rules.

* **Check permission separately.** Status fields and `proven()` helpers still
  say what was proved. Acceptance reads `admitted()`, `holds()` or `ok`.
  Each of these requires a permitted `Admission`. A proof that is found but
  refused is reported with its outcome, premises and reasons.
* **Strict by default.** Each consumer takes an `AdmissionPolicy`, and the
  default admits only a proof over the named observation whose premises are
  all discharged. The prover discharges a scope note itself when no
  operation of either query can raise an error, or when the queries are the
  same once parentheses are removed. A positional proof can still read
  `scoped` if a separate name check establishes the required observation.
  For example, inlining a view verbatim expands to
  the same query, so it is admitted even over arithmetic. Rewriting
  `amount * 2` as `2 * amount` is not admitted.
  `authorized_facts` allows the operation to rely on the caller's declared
  keys, NOT NULL constraints, no-NaN guarantees, equivalences and contract facts.
  `accept_error_scope` admits a proof that holds only for inputs on which
  both sides succeed.
* **Fail closed without provenance.** A result whose options are unknown is
  reported but never admitted. This covers a caller-supplied prover, a
  hand-written evidence label and a deserialized result. A planner check,
  a sample of past runs or a solver suggestion never discharges a premise.
* **No weaker fallback.** When a consumer has several routes to a proof,
  such as layered lemmas, inlined queries, a shared-table stop or another
  candidate, a refused proof stays the reported verdict. A different route
  is used only when it is itself proved and admitted. An unadmitted lemma
  makes every proof that reads through it unadmitted.
* **Unchanged is distinct.** Unchanged text is admitted with the code
  `unchanged` and carries no proof. A downstream model whose text is
  unchanged is `unchanged` only when every edited input it reads is
  admitted. Otherwise it inherits their refusal.

## Positional proofs and names

The pipeline, minimizer and model-reuse proofs compare columns by position
(`compare_names = false`), and the default policy refuses a positional
proof. The consumer widens it to the named observation in two cases only:

* Both output name lists are statically known and equal, ignoring case as
  BigQuery name resolution does.
* The consumer compared the names itself before proving. The layer-lemma
  search and the table minimizer do this.

The admission records the name check. Callers that require exact output
types must verify those separately. The minimizer refuses a changed query
that depends on table names differing only by case, including through an
upstream model. Unrelated edits remain eligible.

## Sites

| Site | Policy | Accepts | Refused proof is reported as |
| --- | --- | --- | --- |
| `pipeline_equivalence::prove_models` | `ProveModelsOptions::admission`, `stable_selection` | `PipelineResult::admitted()`: the final pair, every lemma it reads through (transitively), declared equivalences and contract notes | `status = "equivalent"`, `admission.permitted = false`, `proofs[]` with each step's outcome, premises, missing conditions and decision |
| `pipeline_equivalence::prove_queries` | default | none (a report) | `admission` next to `status` |
| `refactor::search`, `check_observable_admitting` | `SearchOptions::admission` | a move only when every changed observable model is admitted. The state carries the conjunction in `admission` | a rejected move whose `why` says `automatic use does not admit the proof: ...` |
| `consolidate::consolidate_tables` | `ConsolidateOptions::admission`, `stable_selection`, `admit_execution` | `status = "equivalent"` only when admitted | `status = "unknown"` with the refusal and `admission`. `tier` is `conditional` with `unlockers` when a proof was found and refused (see [tiers](refactor.md#proof-routes-tiers-and-unlockers)) |
| `table_minimizer::{minimize_tables, verify_tables}` | `MinimizeOptions::admission`, `admit_execution` | a step or kept table only with an admitted proof. `ProtectedProof::holds()` requires it | the step is not taken. `verify_tables` gives `unknown` with `admission` |
| `project_reduction::reduce_project` | `ReduceOptions::admission`, `admit_execution` | passes the policy to the minimizer for rewrites and re-verification | `verified = false` with the note |
| `project_reduction` stand-in moves (`ReduceOptions::stand_ins`, `verify`, `replace_stand_in`) | `ReduceOptions::admission.authorized_facts` (`--admit data`) | a reader rewritten onto the contract's `canonical` table only with data admitted, a compliant reader (keys and mapped columns, no `SELECT *`), an `equivalent` contract with `exact` key coverage and no tolerance, and preconditions the reader's `WHERE` implies. The rewritten project is then reduced and proved as usual; the moves, proofs and outputs that rest on the contract list it as a `data` assumption and are `proven_with_assumptions` | no rewrite; `stand_in_checks` with typed `reasons` (code and a redacted detail) and the contract's read-only check `sql` |
| `shared_models` extraction | `ExtractOptions::admission` | `proven` only when admitted. `SharedModelPatch::admission()` conjoins the checks | `proven_with_assumptions` with `outcome` and `admission`. A caller-supplied `prove` is never admitted |
| `materialization::{select, upper_bound}` | the evidence's own decision | `Evidence::admitted()`: label `proven` and a permitted admission | the candidate is listed and never counted |
| `advisor` evidence | freshness check | a deterministic model with no stored inputs | matching schedules or observed build times leave the candidate `conditional` because refresh order and intervening reads remain unknown |
| `model_reuse::rewrite_over_model` | `ReuseOptions::admission` | `rewritten()` only with an admitted proof. Later candidates are still tried | `status = "proven_not_admitted"`, `sql = None`, with `strategy`, `inlined_sql`, `outcome` and `admission` |
| `model_reuse::check_replacement` | `ReuseOptions::admission` | `status = "proven"` only when admitted | `proven_with_assumptions` |
| `shared_logic::verify_consumer` | default | the ready label `proven` only when admitted | `proven_with_assumptions`, which is not ready |

A stand-in contract is a premise the consumer adds, not one the prover
found. No proof shows that the canonical table returns the stand-in's rows:
the contract says so, and its check SQL is how to test it. That is why only
data admission enables it, and why a subset or superset key coverage, a
tolerance, a `consistent` contract read beyond its keys, or a precondition
the reader does not imply is refused rather than admitted with a weaker
claim.

Some premises are added by the consumer rather than by the prover:

* `model_reuse` adds the view-merging note. Merging can drop or move a
  failing expression, so the note is admitted only with
  `accept_error_scope`.
* `model_reuse` adds the ORDER BY note. A bag comparison never admits an
  order, so the note is always refused.
* The stable-selection contract applies only when every unresolved tie is
  at a `LIMIT`. It cannot authorize an unstable window, aggregate or array.
  The decision records use of the contract as an `authorized_premise`.

## Compatibility

* `PipelineResult::proven()`, `ConsolidationResult::proven()` and
  `Evidence::proven()` keep their meaning: what was proved or labelled.
  Callers that apply edits should read `admitted()` instead.
* `PipelineResult`, `ConsolidationResult`, `RefactorState`, `ModelCheck`,
  `ProtectedProof`, `Evidence`, `ModelReuse` and `ReplacementCheck` gain an
  admission field, and their JSON gains `admission`. Option structs gain
  `admission`. Construct them with `..Default::default()`.
* Initialize `ProofCache` with `ProofCache::default()`. Changing the pipeline
  binding, schema, declared equivalences or authority invalidates cached
  decisions. This prevents a proof from surviving the withdrawal of a key.
* With the default policy, refactors, folds, minimizer steps, shared-model
  patches and model reuse that rest on declared keys, on operations that can
  fail (arithmetic, casts, SUM), on view merging or on an order now come
  back refused. An `AdmissionPolicy` can authorize declared facts or the
  successful-execution scope. Neither option authorizes an ordering change.
* `Evidence::new("proven", ...)` is no longer selected on its label alone.
  Attach the decision with `Evidence::with_admission`.
* `ModelReuse` and `ReplacementCheck` serialize `outcome` and `admission`
  but do not read them back. The prover's admission types have no
  `Deserialize`, so a deserialized result is never `rewritten()`.
