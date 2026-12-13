# Source translation pilot for rewrite authorization

## Result

The production policy consumes an assessment supplied by Rust. Its decision can be checked over **all** modeled assessments and policies, including arbitrary premise list lengths. The [source extractor](src/admission.rs) emits [RustAdmission.lean](../sql-foundations/behavior/RustAdmission.lean). Lean checks the projection against the separately written [policy model](../sql-foundations/behavior/ProofAdmission.lean). Only development tooling depends on this workflow.

| Rust entry | What the translation checks | Lean result |
| --- | --- | --- |
| [check_premises](../../crates/kumosql-prover/src/admission.rs) | Match order, discharge, declared fact versus other external evidence, policy guards and push destinations | `step_agrees` and `loop_agrees` characterize both vectors for any initial contents. |
| [decide and Admission::refuse](../../crates/kumosql-prover/src/admission.rs) | Terminal refusals, missing conditions, determinism with or without authorized facts, output names, ordering and final refusal check | `admission_agrees` gives equality with `ProofAdmission.permits` for every projected input. |
| [Verification::trusted](../../crates/kumosql-rewrite/src/rewrite.rs) | Attached decision and status pattern | `trust_agrees` and `automatic_iff` characterize automatic use when the admission comes from the translated decision. |

[AdmissionCorrespondence](../sql-foundations/behavior/AdmissionCorrespondence.lean) retains refusals and authorized reliance in input order with duplicates. It erases diagnostic payloads. For example, an external declared fact can be authorized by policy. An unrecognized external premise must still cause refusal under the same policy.

[AdmissionPipeline](../sql-foundations/behavior/AdmissionPipeline.lean) composes the decision with the SQL, SQLX and rewrite evidence models. For a trusted changed rewrite, meaningful changed sections have static masks and pass the layout shortcut or the parsed route. On the parsed route every corresponding changed query pair preserves final order, has a positive verdict and satisfies the policy. Config and other block contents are preserved. The theorem requires the modeled verification flow. A caller attaching a separate decision is responsible for it.

## Independent semantic check

[AdmissionRecheck](../sql-foundations/behavior/AdmissionRecheck.lean) strengthens the modeled SQLX path with a separate executable check. It uses [containment rules](../sql-foundations/behavior/ContainmentRules.lean) to simplify an INTERSECT ALL when one side is included in the other. Then it requires bag inclusion in both directions. Unsupported lowerings fail. For all fuel bounds, databases and projection keys in this fragment, a changed query pair accepted along the parsed route has equal multiplicities. The proof does not assume that a positive verdict is correct.

The examples accept removal of the weaker threshold branch of an INTERSECT ALL and reject dropping DISTINCT when membership agrees but multiplicities can differ. This check is confined to Lean. A production correspondence result would also require verifying the lowering of each SQLX section to the query fragment and showing that the actual verifier enforces the check.

## Reproduce

```sh
python3 -ISB experiments/proof-coverage/check_admission.py
python3 -ISB experiments/check_lean.py
```

The first command regenerates in memory and compares with the committed file. The second builds the original modules, then translates temporary copies with four wrong changes. The mutations authorize an undeclared policy exception, record an external refusal as reliance, invert the output-name check and accept planner-only evidence. Each modified module must compile and then break its designated theorem in the unchanged proof file. Replacing the entire premise check with a vector clear must fail at extraction. The tests leave production Rust untouched.

For an intentional Rust change, inspect the extracted guards and matched statement shapes. Run `python3 -ISB experiments/proof-coverage/check_admission.py --regenerate` and review the Lean diff. Follow the [inventory change protocol](README.md#change-protocol) and rerun both commands above. Unsupported syntax needs an explicit extension and control before regeneration.

## Approach and limits

A syntax-directed translator works here because the decision has a small finite vocabulary and accumulates reasons without inspecting their payloads. It reuses the development scanner's Rust parser. It translates Boolean expressions and ordered matches, checks fixed surrounding statements and enum shapes, and maps the premise loop to a list fold. A new arm or effect outside the supported fragment stops extraction. Even some changes to diagnostic text require review. The generated source is compared with the checkout independently of the inventory lock.

The remaining assumptions are substantive.

- The translator, syntax parser, name and type resolution, standard macros, normal termination, Boolean operations, enum mapping, iteration, allocation and vector semantics are trusted. The kernel checks the generated functions. No Rust compiler correctness, typed intermediate representation correspondence or executable equivalence proof is provided.
- Rust supplies the assessment. Proof status, completeness of the premise registry, resolution of declared facts, same-query checks, floating-point exclusion, failure analysis and determinism remain open. In particular a wrongly classified `Proved` premise can still pass policy.
- The modeled SQLX flow takes source identities, static masks, parsed statements, layout, routine agreement, proof evidence, independence and planner status as inputs. Linking those values back to exact SQL and the caller's policy remains open. Authorization alone cannot prove that two queries return equal results.

The next step for this route is to derive discharge from premise kind and structural checks, including the declared-facts note exception in `Structure::classify`. For larger Rust fragments, type-resolved extraction would reduce the reliance on spelling and manual control-flow templates. It would still need semantics for the selected library operations and a checked relation to the Lean input types.
