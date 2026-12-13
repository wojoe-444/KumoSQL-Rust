# Admission in project consumers

The prover reports what it proved. A project edit needs a separate decision:
may this change be applied without a person reviewing its premises?
`kumosql_prover::admission` makes that decision once (see
[Admission in Rust](equivalence-contract.md#admission-in-rust)). This page
covers the consumers in `kumosql-refactor` and `kumosql-analysis`. They take
an edit, a recommendation or a selection from a proof (#302).

Every consumer follows the same rules.

* **A claim is not permission.** Status fields and `proven()` helpers still
  say what was proved. Acceptance reads `admitted()`, `holds()` or `ok`.
  Each of these requires a permitted `Admission`. A proof that is found but
  refused is reported with its outcome, premises and reasons.
* **Strict by default.** Each consumer takes an `AdmissionPolicy`, and the
  default admits only a proof over the named observation whose premises are
  all discharged. The prover discharges a scope note itself when no
  operation of either query can raise an error, or when the queries are the
  same once parentheses are removed. Such a proof is admitted even though its
  outcome reads `scoped`. For example, inlining a view verbatim expands to
  the same query, so it is admitted even over arithmetic. Rewriting
  `amount * 2` as `2 * amount` is not admitted.
  `authorized_facts` admits the declared facts the caller supplied: keys,
  NOT NULL, no-NaN, declared equivalences and contract facts.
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

The widening is recorded as a reason on the admission.

## Sites

| Site | Policy | Accepts | Refused proof is reported as |
| --- | --- | --- | --- |
| `pipeline_equivalence::prove_models` | `ProveModelsOptions::admission`, `stable_selection` | `PipelineResult::admitted()`: the final pair, every lemma it reads through (transitively), declared equivalences and contract notes | `status = "equivalent"`, `admission.permitted = false`, `proofs[]` with each step's outcome, premises, missing conditions and decision |
| `pipeline_equivalence::prove_queries` | default | none (a report) | `admission` next to `status` |
| `refactor::search`, `check_observable_admitting` | `SearchOptions::admission` | a move only when every changed observable model is admitted. The state carries the conjunction in `admission` | a rejected move whose `why` says `automatic use does not admit the proof: ...` |
| `consolidate::consolidate_tables` | `ConsolidateOptions::admission`, `stable_selection` | `status = "equivalent"` only when admitted | `status = "unknown"` with the refusal and `admission` |
| `table_minimizer::{minimize_tables, verify_tables}` | `MinimizeOptions::admission` | a step or kept table only with an admitted proof. `ProtectedProof::holds()` requires it | the step is not taken. `verify_tables` gives `unknown` with `admission` |
| `project_reduction::reduce_project` | `ReduceOptions::admission` | passes the policy to the minimizer for rewrites and re-verification | `verified = false` with the note |
| `shared_models` extraction | `ExtractOptions::admission` | `proven` only when admitted. `SharedModelPatch::admission()` conjoins the checks | `proven_with_assumptions` with `outcome` and `admission`. A caller-supplied `prove` is never admitted |
| `materialization::{select, upper_bound}` | the evidence's own decision | `Evidence::admitted()`: label `proven` and a permitted admission | the candidate is listed and never counted |
| `advisor` evidence | n/a | a node that reads no stored table, or inputs on the same declared schedules | observed build times are a sample, so they give `conditional` with the condition listed |
| `model_reuse::rewrite_over_model` | `ReuseOptions::admission` | `rewritten()` only with an admitted proof. Later candidates are still tried | `status = "proven_not_admitted"`, `sql = None`, with `strategy`, `inlined_sql`, `outcome` and `admission` |
| `model_reuse::check_replacement` | `ReuseOptions::admission` | `status = "proven"` only when admitted | `proven_with_assumptions` |
| `shared_logic::verify_consumer` | default | the ready label `proven` only when admitted | `proven_with_assumptions`, which is not ready |

Some premises are added by the consumer rather than by the prover:

* `model_reuse` adds the view-merging note. Merging can drop or move a
  failing expression, so the note is admitted only with
  `accept_error_scope`.
* `model_reuse` adds the ORDER BY note. A bag comparison never admits an
  order, so the note is always refused.
* `consolidate` honors the stable-selection contract. It is the only
  authorization of tie-breaking, and it is recorded as an
  `authorized_premise`.

## Compatibility

* `PipelineResult::proven()`, `ConsolidationResult::proven()` and
  `Evidence::proven()` keep their meaning: what was proved or labelled.
  Callers that apply edits should read `admitted()` instead.
* `PipelineResult`, `ConsolidationResult`, `RefactorState`, `ModelCheck`,
  `ProtectedProof`, `Evidence`, `ModelReuse` and `ReplacementCheck` gain an
  admission field, and their JSON gains `admission`. Option structs gain
  `admission`. Construct them with `..Default::default()`.
* `ProofCache` now caches decided answers (`AdmittedHit`) keyed by the
  authority they were decided under.
* With the default policy, refactors, folds, minimizer steps, shared-model
  patches and model reuse that rest on declared keys, on operations that can
  fail (arithmetic, casts, SUM), on view merging or on an order now come
  back refused. Pass an `AdmissionPolicy` to authorize those premises for
  the operation.
* `Evidence::new("proven", ...)` is no longer selected on its label alone.
  Attach the decision with `Evidence::with_admission`.
* `ModelReuse` and `ReplacementCheck` serialize `outcome` and `admission`
  but do not read them back. The prover's admission types have no
  `Deserialize`, so a deserialized result is never `rewritten()`.
