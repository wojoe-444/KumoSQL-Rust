# Source translation for rewrite authorization and containment

## Result

The production policy consumes an assessment supplied by Rust. Its decision can be checked over **all** modeled assessments and policies, including arbitrary premise list lengths. The [source extractor](src/admission.rs) emits [RustAdmission.lean](../sql-foundations/behavior/RustAdmission.lean). Lean checks the projection against the separately written [policy model](../sql-foundations/behavior/ProofAdmission.lean). Only development tooling depends on this workflow.

| Rust entry | What the translation checks | Lean result |
| --- | --- | --- |
| [Registry::premise and Structure::classify](../../crates/kumosql-prover/src/admission.rs) | Lookup fallback, ordered structural discharges, duplicate removal, fact detection and the declared-facts note update | `classified_iff` characterizes use from raw labels. `missing_refused` and `unknown_adds_refusal` cover arbitrary registries, labels and policies. |
| [check_premises](../../crates/kumosql-prover/src/admission.rs) | Match order, discharge, declared fact versus other external evidence, policy guards and push destinations | `step_agrees` and `loop_agrees` characterize both vectors for any initial contents. |
| [decide and Admission::refuse](../../crates/kumosql-prover/src/admission.rs) | Terminal refusals, missing conditions, determinism with or without authorized facts, output names, ordering and final refusal check | `admission_agrees` gives equality with `ProofAdmission.permits` for every projected input. |
| [Verification::trusted](../../crates/kumosql-rewrite/src/rewrite.rs) | Attached decision and status pattern | `trust_agrees` and `automatic_iff` characterize automatic use when the admission comes from the translated decision. |

[AdmissionCorrespondence](../sql-foundations/behavior/AdmissionCorrespondence.lean) retains refusals and authorized reliance in input order with duplicates. It erases diagnostic payloads. For example, an external declared fact can be authorized by policy. An unrecognized external premise must still cause refusal under the same policy.

[AdmissionClassification](../sql-foundations/behavior/AdmissionClassification.lean) composes the upstream classification with the decision. It starts with arbitrary text labels, a lookup function and three structural judgments. Duplicate removal preserves membership, so every premise must still pass the policy. A declared key or similar fact other than the general note requires authorization when the queries differ.

The note exception previously checked only the text and discharge. An assessment supplied with the exact declared-facts note but no schema could turn a registry miss into a proof. The production fix requires the note to be classified as a declared fact. [Integration tests](../../crates/kumosql-prover/tests/containment_admission.rs) exercise both admission APIs with a deliberately inconsistent result and the recognized note with and without a consumed key. This test makes no claim that ordinary proof generation emits an inconsistent result.

[AdmissionPipeline](../sql-foundations/behavior/AdmissionPipeline.lean) composes the decision with the SQL, SQLX and rewrite evidence models. For a trusted changed rewrite, meaningful changed sections have static masks and pass the layout shortcut or the parsed route. On the parsed route every corresponding changed query pair preserves final order, has a positive verdict and satisfies the policy. Config and other block contents are preserved. The theorem requires the modeled verification flow. A caller attaching a separate decision is responsible for it.

## Independent semantic check

[AdmissionRecheck](../sql-foundations/behavior/AdmissionRecheck.lean) strengthens the modeled SQLX path with a separate executable check. It uses [containment rules](../sql-foundations/behavior/ContainmentRules.lean) to simplify an INTERSECT ALL when one side is included in the other. Then it requires bag inclusion in both directions. Unsupported lowerings fail. For all fuel bounds, databases and projection keys in this fragment, a changed query pair accepted along the parsed route has equal multiplicities. The proof does not assume that a positive verdict is correct.

The examples accept removal of the weaker threshold branch of an INTERSECT ALL and reject dropping DISTINCT when membership agrees but multiplicities can differ. This check is confined to Lean. A production correspondence result would also require verifying the lowering of each SQLX section to the query fragment and showing that the actual verifier enforces the check.

## Directional containment

The [containment extractor](src/admission/containment.rs) reads [production Rust](../../crates/kumosql-prover/src/containment.rs) and generates [RustContainment](../sql-foundations/behavior/RustContainment.lean). Its templates check the surrounding control flow and translate the expressions that select a mode, reject a use or narrow a premise. [ContainmentAdmission](../sql-foundations/behavior/ContainmentAdmission.lean) proves the exact conditions for authorization using the shared premise classifier.

| Evidence from the prover | Valid bag use | Valid set use |
| --- | --- | --- |
| Bag inclusion | Yes | Yes |
| Set inclusion | Requires more evidence | Yes |
| Bag counterexample | Refutes | May be only a duplicate deficit |
| Set counterexample | Refutes | Refutes |

The table describes multiplicities only. Use requires positional approval, a successful parse and pairing, sufficient determinism and an authorized discharge for every recorded premise. Two executions with identical text still need these checks. A counterexample blocks approval even if it cannot refute the requested mode.

The [set-operation extractor](src/admission/containment/steps.rs) covers the suffix of `prove_contained` and the recursive `branches` helper. [ContainmentSteps](../sql-foundations/behavior/ContainmentSteps.lean) checks the wrapper guard, candidate sides and mode changes for EXCEPT and INTERSECT, and the expansion of nested UNION branches. Its independent checker uses those choices with the existing threshold-filter model for leaves. For all recursion bounds, `checked_use_sound` establishes pointwise inclusion under the requested semantics for a pair accepted by both checks. A checked counterexample excludes acceptance at every bound in each applicable mode.

The [replay runner](../check_lean.py) passes the same query terms and witness rows to both checkers for 116 inclusions and 64 refutations across SQL and SQLX. These are finite checks. The implementation still needs evidence for SQLX binding, query lowering, grouping equality, shape judgments, registry construction and proof metadata. Earlier equality and stronger-filter shortcuts and the DISTINCT root transformation are outside the translated set steps. The additional checker runs only during development.

## Reproduce

```sh
python3 -ISB experiments/proof-coverage/check_admission.py
python3 -ISB experiments/check_lean.py
```

The first command regenerates both modules in memory and compares them with the committed files. The second builds the original modules and translates temporary copies with deliberate errors.

- Seven admission mutations restore the old note exception, use infallibility to exclude NaN, reverse fact consumption, authorize an external premise, record a refusal as reliance, invert the output-name check or accept planner-only evidence.
- Eight containment mutations reverse mode or witness transfer, allow identity discharge, overstate the observation, invert positional authorization, skip the pipe guard, take the wrong side of EXCEPT or flatten the wrong union.

Each modified module must compile and then break its designated theorem in the unchanged proof file. Replacing the entire premise check with a vector clear must fail at extraction. The tests leave production Rust untouched.

For an intentional Rust change, inspect the extracted guards and matched statement shapes. Run `python3 -ISB experiments/proof-coverage/check_admission.py --regenerate` and review the Lean diff. Follow the [inventory change protocol](README.md#change-protocol) and rerun both commands above. Unsupported syntax needs an explicit extension and control before regeneration.

## Approach and limits

A syntax-directed translator works here because the decision has a small finite vocabulary and accumulates reasons without inspecting their payloads. It reuses the development scanner's Rust parser. It translates Boolean expressions and ordered matches, checks fixed surrounding statements and enum shapes, and maps the premise loop to a list fold. A new arm or effect outside the supported fragment stops extraction. Even some changes to diagnostic text require review. The generated source is compared with the checkout independently of the inventory lock.

The remaining assumptions are substantive.

- The translator, syntax parser, name and type resolution, standard macros, normal termination, Boolean operations, enum mapping, iteration, allocation and vector semantics are trusted. The kernel checks the generated functions. No Rust compiler correctness, typed intermediate representation correspondence or executable equivalence proof is provided.
- Rust supplies the assessment. Proof status, completeness of the premise registry, resolution of declared facts, same-query checks, floating-point exclusion, failure analysis and determinism remain open. In particular a wrongly classified `Proved` premise can still pass policy.
- The modeled SQLX flow takes source identities, static masks, parsed statements, layout, routine agreement, proof evidence, independence and planner status as inputs. Linking those values back to exact SQL and the caller's policy remains open. Authorization alone cannot prove that two queries return equal results.

The next steps for this route are to check the registry against the bound schema, verify the completeness of the supplied premise list and establish the structural judgments from the actual queries. For larger Rust fragments, type-resolved extraction would reduce the reliance on spelling and manual control-flow templates. It would still need semantics for the selected library operations and a checked relation to the Lean input types.
