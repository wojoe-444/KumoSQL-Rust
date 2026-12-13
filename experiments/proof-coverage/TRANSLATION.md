# Source translation for prover verdicts, rewrite authorization, containment, SQLX and read-only validation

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

## Registry construction and lookup

The [registry projection](src/admission/registry.rs) reads all twelve fixed premise constants and the general fact note from their defining Rust files. It checks the complete insertion sequence in `Registry::new` and the formats in three schema helpers. Each schema-dependent insertion becomes a tag and arbitrary text before its final literal suffix. The two scoped-key endings have separate tags. This lets the proof cover arbitrary identifiers, type names, scopes and key lists without assuming that the resulting text is unique.

[RegistryProof](../sql-foundations/behavior/RegistryProof.lean) checks the intended kinds independently of the generated map. Twelve trailing characters suffice to distinguish the type and fact families, including the column-list, NOT NULL and non-NaN texts ending in `(declared)`. This is a proof technique only. Lookup compares the complete string. Fixed labels and the note lie outside both families. For every order of writes, `registered` proves that a lookup succeeds with a particular kind exactly when the corresponding pair was inserted. Two writes can still give the same text for different facts of the same kind.

The proof derives the declared-type origins, requires an actual fact write and policy authority for a used fact on distinct queries, and rejects labels missing from the registry. `guarded_projection` and `guarded_containment` supply the NaN lookup to the FLOAT64 proofs below for every schema trace, including absence of a schema.

The general theorem takes an arbitrary [input trace](../sql-foundations/behavior/RegistryInput.lean). The catalog proof below constructs that trace from declarations.

### Bound catalogs

The [schema translator](src/admission/registry/schema.rs) projects the registry loops, type aliases, comparison domains, name parsing and foreign-key resolution into [RustSchema](../sql-foundations/behavior/RustSchema.lean). The [input](../sql-foundations/behavior/SchemaInput.lean) starts with the bound tables in iteration order. It includes only the fields the registry reads. In particular a row condition or functional dependency does not, by itself, create an individual entry in these loops.

[SchemaProof](../sql-foundations/behavior/SchemaProof.lean) checks the scanner against a recursive specification. Backticks toggle whitespace handling, dots separate components even inside backticks, and empty components disappear. Grouping the leading parts into the project field preserves every component of the dotted result. For foreign keys, an exact match wins. Otherwise only one matching suffix can supply a resolved key. Ambiguity and absence both preserve the original parent text in the label. This fallback does not establish that a parent exists.

For every modeled catalog, `lookup_iff` characterizes all recognized text and kind pairs. A type premise requires a nonempty declared column list or a supported column type. Floating and unknown domains cannot produce ordinary per-column type evidence. The separate exact decimal text needs NUMERIC or BIGNUMERIC. A fact other than the general note requires a matching non-null, non-NaN, unique, scoped or foreign key declaration. The proof preserves the NULL exemption for SQL equality on scoped keys. It derives the policy requirement for a used fact in distinct-query admission, directional containment and checked SQLX restoration.

The [schema certificate](../sql-foundations/behavior/SchemaCertificate.lean) also checks for collisions before building the registry. For example, a table named `a.b` with column `c` and a table named `a` with column `b.c` can produce identical text. A map comparison alone loses this distinction. The checker conservatively rejects even repeated identical writes. For accepted certificates, equal restored labels of table declarations imply the same masked text and source table. This development check is stricter than production. The example uses synthetic catalog fields and makes no claim that a particular parser or warehouse accepts those identifiers.

The [replay runner](../check_lean.py) independently compares the complete private Rust map with the model on six fixed inputs. They cover no schema, an empty schema, unique, ambiguous and exact parent lookup, and a dotted-name collision. Lean checks all 102 observed rows and rejects each map after one entry is removed. These are finite comparisons. The universal model proofs still rely on the translator, string operations, Unicode whitespace, ASCII case conversion, iteration, formatting and map semantics. Catalog binding, validation of caller declarations, their truth in the data and complete disclosure by proof producers remain open.

## FLOAT64 and NaN discharge

An integer argument can be coerced by its container. For example, `STRUCT<x FLOAT64>(1)` has a floating field. The earlier visitor checked the child and missed the annotation. In the [containment regression](../../crates/kumosql-prover/tests/containment_admission.rs), the filter implication still succeeds, but the decision now reports the external NaN premise and refuses automatic use. The example demonstrates a faulty discharge. It does not show that the two result bags violate containment.

The [extractor](src/admission/float.rs) checks the visitor structure, reads the schema and function allowlists, and translates the relevant field of `Structure::pair`, the expression tests and recursive type checks into [RustFloat](../sql-foundations/behavior/RustFloat.lean). [FloatGuardProof](../sql-foundations/behavior/FloatGuardProof.lean) proves both directions of the path criterion for every finite type tree. An unknown or floating leaf anywhere under a cast, array, range or record blocks the check. Either side suffices. The proof also covers missing tables, empty declarations, missing or unreviewed types, unreviewed calls, parameters, floating literals, division and unsupported table factors.

For distinct queries with the NaN label registered correctly, `projection_blocked` combines predicate disclosure for a differing projection with classification and admission. The proof starts from a successful modeled verdict and a hazard on either trace. For directional containment, `containment_refused` starts from a report carrying the premise. Neither policy can waive this external premise.

The [trace](../sql-foundations/behavior/FloatInput.lean) still comes from Rust. Completeness of table collection and AST traversal, schema binding, base-type normalization, function resolution, implicit conversions and actual evaluation of allowed operations remain open. In particular an accepted trace alone cannot establish the absence of NaN in every intermediate value.

## Closed query comparison

[VP-02.O2](../verdict-inventory/inventory.json) now has a partial model. The [extractor](src/admission/closed.rs) matches nine function bodies across `closed.rs`, `eval.rs` and `value.rs`. The [projection](../sql-foundations/behavior/RustClosed.lean) starts at the results of inference and evaluation. Failure on either side yields no success. For a result, Lean computes output types, the name guard, tagged row keys, multiplicities and non-null runtime kinds. It receives no Rust bag-equality decision.

[ClosedProof](../sql-foundations/behavior/ClosedProof.lean) uses [BagObservation](../sql-foundations/bags/BagObservation.lean) to relate equality of counts on the combined support to permutation. Nonempty, distinct cell encodings without a raw U+001F separator make the joined key uniquely decodable. This assumes injective decimal and Debug rendering without that separator. Under those assumptions, success is equivalent to matching finalized types, matching widths, any required name agreement and a permutation of typed rows. Its reported count equals both lengths. Each count fits the bound on the source vector length.

The development-only `recheck` validates widths, cell types, signed integer range and the claimed count. It compares typed rows directly, independently of the formatter. A passing recheck implies projected success for **any** formatter. In `collision_refused`, a deliberately broken formatter maps two distinct strings to the same key and the projection accepts. The recheck rejects. This checker consumes supplied observations and does not authenticate them against the SQL.

[Finite replay](../../crates/kumosql-prover/tests/closed_bags.rs) observes 18 synthetic SQL pairs through the public prover and evaluator, including nine closed successes. It checks actual keys, per-key counts, bag comparisons, the closed route and reported sizes. Inferred schemas are fixture annotations. Other proof methods do not count as closed successes.

The projection trusts the extractor, vector and map semantics, rectangular rows and the representation of sorted, deduplicated type names by membership. Only NULL, BOOL, INT64 and STRING are modeled. The inventory keeps exclusion of other values, closure, inference, evaluation, BigQuery equality, order policy, deadline handling and correspondence with compiled Rust open.

## Closed expression typing and projection checks

The [expression extractor](src/admission/closed_types.rs) matches `closed_expr`, `unify_type`, `resolve_column` and `infer_expr`. The [generated functions](../sql-foundations/behavior/RustClosedTypes.lean) take expression trees and scopes. They compute lookup and typing decisions directly. The projection takes normalized identifier parts and source names, a list of columns for each source and decoded literal payloads. It groups operators with identical typing rules and maps unsupported forms to rejection.

[ClosedTypeProof](../sql-foundations/behavior/ClosedTypeProof.lean) characterizes lookup by the list of matching occurrences. An unqualified name needs exactly one column across all sources. A qualified reference first needs exactly one matching alias, even if only one of two identically named sources contains the column. Equal types do not excuse ambiguity. For arbitrary scopes and expression depth, inference returns a type exactly when the independent typing rules assign it. Every such expression passes the projected syntax check.

[ClosedProjection](../sql-foundations/behavior/ClosedProjection.lean) independently evaluates nonempty, named SELECT lists without sources or other clauses. It checks the signed range of integer literals and arithmetic results. It evaluates both operands before applying three-valued logic. It checks comparisons, negation and null tests. On success each result fits its inferred type. The checker constructs both observations, including their schemas, and feeds them to the typed comparison above. `verify_iff` characterizes acceptance without any formatting assumption. `projected_iff` connects the same computed observations to the projected closed comparison under the formatter assumptions.

The [replay](../../crates/kumosql-prover/tests/closed_bags.rs) sends parsed expression trees and compares the independently computed rows and closed-route decisions on 21 synthetic pairs. Five expressions fail during evaluation. For `NULL * TRUE`, the evaluator returns NULL but inference refuses the type mismatch. The replay checks the two outcomes separately. This finite exercise uses no annotated types. It trusts the AST bridge, literal decoding and projection of names. Neither the reference evaluator nor the accepted query shape is a translation of the Rust evaluator. Full SELECT handling, derived scopes, filters, set operations, string ordering in BigQuery and compiled correspondence remain open.

## Aligned predicate verdicts

The [predicate extractor](src/admission/verdict.rs) checks the aligned branch of `static_proof_with` in [smt.rs](../../crates/kumosql-prover/src/smt.rs) and the string specialization of `util::dedup`. It starts after canonicalization and earlier exits. [VerdictProof](../sql-foundations/behavior/VerdictProof.lean) proves that every differing projection of an accepted alignment has a value proof. Filter agreement alone can drop both FALSE and UNKNOWN. Projection must distinguish them. The loop preserves declared labels, scoped premises, proof notes and the NaN restriction through deduplication. A registered fact in the resulting list requires fact authority under the hypotheses of `fact_required`.

[VerdictBoolean](../sql-foundations/behavior/VerdictBoolean.lean) independently lowers nullable Boolean columns, constants, AND, OR, NOT and IS TRUE to truth and falsity tests. Lean constructs the mismatch formula itself and checks both branches of each certificate split. For WHERE it tests truth agreement on all inputs. For each projected value it tests both bits on rows kept by the left WHERE. [VerdictRecheck](../sql-foundations/behavior/VerdictRecheck.lean) composes these checks with the translated decision for a single filter and an arbitrary list of Boolean projections. It proves equal result lists for any common input, including duplicates and NULLs, even if supplied solver answers or identity flags are wrong.

[VerdictAlignment](../sql-foundations/behavior/VerdictAlignment.lean) checks the translated length, compact text and masked structure comparisons in `align_impl`. On success, unzipping the submitted pairs recovers both complete ordered streams. For a single resolved source with only Boolean projections, Lean rebuilds those streams from the SELECTs. It checks the source key, column names, slot order and claimed identities before accepting certificates. The resulting theorem quantifies over all databases in that model. The fixture replay supplies equal dummy compact texts so that the structural check must stand on its own.

The development replay exports the two canonical SELECTs separately from the aligned pairs in five fixtures over two input columns, comparing solver inputs and outputs with the translated decision and independent certificates. It includes a rejected change in the second projection. This is finite evidence. Production does not run Lean or require proof trees. The SQL parser, column mapping, normalization, general slot extraction, supplied premise lists, row conditions and meanings of other operators remain trusted. Grouping, errors and joins lie outside this query theorem.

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

### Stronger filters and DISTINCT

The [filter extractor](src/admission/containment/filter.rs) generates [RustFilter](../sql-foundations/behavior/RustFilter.lean) from the containment code and aggregate registry. It checks the surrounding Rust statements and projects the stage tests, per-slot decisions, fact contributions and DISTINCT placement. The following three regressions motivated the production fixes.

| Input | Former result | Checked behavior |
| --- | --- | --- |
| Values 8 and 12, WHERE thresholds 10 and 5, HAVING COUNT(*) = 1 | Contained even though only the narrower query returned a row | The aggregate in HAVING blocks WHERE narrowing even without a separate HAVING slot. |
| SUM(a) OVER () in a star replacement | Treated as row-local | Window detection includes replacements and qualified wildcard expressions on both sides. |
| A LEFT JOIN condition equivalent only under a NOT NULL declaration, plus a stricter WHERE | The successful result omitted the declaration. | Admission requires authority for the declared fact even though it came from an equivalent slot. |

[FilterStages](../sql-foundations/behavior/FilterStages.lean) compares the stage tests with all normalized calls supplied for the projection, replacements, qualifiers, HAVING and QUALIFY. It also proves that placing DISTINCT after a LIMIT or pipe preserves membership for any suffix transformation. Equality of transformed bags then suffices for original set inclusion. This result assumes the equality evidence is sound.

[FilterProof](../sql-foundations/behavior/FilterProof.lean) proves disclosure for any contributing slot in an arbitrary successful alignment and composes it with containment admission. The projection tracks the slot contribution before deduplication. Other assumptions are supplied separately and deduplication must preserve membership.

[FilterRecheck](../sql-foundations/behavior/FilterRecheck.lean) independently checks implied and equivalent nullable integer thresholds. It composes the guards with the existing grouping, window and projection model. For common input rows, common deterministic phases and aligned projection keys, success implies inclusion of the projected results for both multiplicity conventions. The check rejects an incorrect successful implication, an implicit COUNT group and a window on the broad side only.

The threshold check runs only in Lean. Parsing, normalized names, shallow call traversal, completeness of the aggregate list, canonicalization, volatility, slot alignment, predicate decisions beyond the checked fragment, schema truth and report construction remain open. The Rust regression tests exercise the public API on finite cases.

## Dynamic SQLX identity

The [identity extractor](src/admission/identity.rs) follows the dynamic branch of [prove_equivalent](../../crates/kumosql-prover/src/equivalence.rs) through [dynamic_identity](../../crates/kumosql-prover/src/smt.rs). It projects the success bit and ordered assumptions. It checks the shapes of the failure constructors, the public status mapping, the absence of oracle fallback and the restoration calls. It translates guards for parsed equality, blocking diagnostics, output compatibility and the structural and arithmetic assumptions. The [generated model](../sql-foundations/behavior/RustIdentity.lean) uses the existing pair, restoration, deduplication and registry projections. It omits diagnostics and distinctions among unsuccessful statuses.

[IdentityProof](../sql-foundations/behavior/IdentityProof.lean) characterizes success in both directions for this branch. A success requires identical source, equal blocks, matching name maps and equal parsed queries. Both validations must succeed and neither analysis may report blockers. If both column lists are supplied, their lengths must agree. With name comparison enabled and no empty names, the lists must also agree. The proof determines the exact list of assumptions including the final claim about deterministic compilation.

For a common compilation function and deterministic executions on the same database, `observations` proves equality of the resulting observations. `contexts_matter` gives two independent contexts with different results on a successful example. Compilation and determinism, including volatility and tie analysis, remain external obligations. The [verdict ledger](../verdict-inventory/inventory.json) records only partial evidence for VP-01.O1. The volatility proof below provides partial evidence for VP-01.O2.

The compilation premise is absent from every modeled registry, including schemas with arbitrary names and constraints. When restoration preserves it, `no_automatic_rewrite` proves refusal for every policy and structural classification. The development checker compares the submitted label list and checks restoration directly. It rejects a missing premise and a synthetic name map that changes its text. [Public API tests](../../crates/kumosql-prover/tests/dynamic_identity.rs) exercise both schema modes and all four policy combinations, as well as a changed template and a volatile query.

The projection starts from prepared inputs, parser results and supplied side analyses. It assumes correct AST equality, effective options, input validation, output inference and primitive operations. The admission proof derives selection of the plain registry for every dynamic success, even for an arbitrary restored registry. It assumes assessment of the same prepared pair, report and options. The direct SMT API, statement wrappers and external backends have separate obligations.

## Volatility and dynamic success

The [volatility projection](src/admission/volatility.rs) checks the scanner callbacks, the call classifier, the construction of hard and tie-dependent diagnostics and the control flow of `nondeterminism_with_keys`. It extracts the seven relevant name lists and the guards for sampling, arrays, inner limits, windows, unordered outer limits and the tie policy. The [generated model](../sql-foundations/behavior/RustVolatility.lean) retains whether the blocker vector is nonempty and the ordered assumption list. It omits blocker text and multiplicity.

[VolatilityProof](../sql-foundations/behavior/VolatilityProof.lean) specifies the fresh draws independently and proves that ordinary calls in the two approximation namespaces are hard blockers. The check recomputes blocker presence for both traces before accepting a dynamic success report. It rejects an omitted fresh draw blocker even with shared tie breaking. Sampling and an unordered outer LIMIT also block under either policy. The theorem spells out the supported analysis needed for observed array construction with expansion, inner limits and positional or ordered ROWS windows. With shared tie breaking disabled, relevant reported ties must be absent.

The [regression tests](../../crates/kumosql-prover/tests/volatile_identity.rs) arose from a counterexample. Identical queries selecting `KEYS.NEW_KEYSET` received a canonical proof and a containment verdict even though [BigQuery creates a new key](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/aead_encryption_functions#keysnew_keyset). The prover now treats this as a fresh draw. The tests submit SQL to local analysis only.

[Disclosure](../sql-foundations/behavior/Disclosure.lean) derives a trace from the root, ordered visits and tie findings. An inner query with both a direct LIMIT and a limiting pipe counts once. The array trigger requires both expansion and construction. A deciding aggregate order requires one of three eligible names and equality with the first expression after removing parentheses. These tests establish what the gate checks. Whether the gate suffices for SQL equality still depends on the expression semantics.

The development checker takes validation and output metadata for each side. It reconstructs the ordered volatility premises and blocker presence from the evidence. For every clear trace, `premise_iff` characterizes the use of tie facts, shared time, routine and tie-site assumptions. A relevant tie on either side requires opt-in and the corresponding rendered label. For any checked success, `labels_iff` accounts for every public label in both directions. When both analyses agree, `direct_iff` fixes the full sequence after deduplication, arithmetic qualifications and restoration. Distinct labels may collide after restoration. The compilation premise must retain its text and automatic rewriting remains forbidden.

[Public API replay](../../crates/kumosql-prover/tests/dynamic_identity.rs) compares eight complete lists and four refusals with [handwritten visits](../sql-foundations/behavior/DisclosureExamples.lean). It challenges the result by flipping success, removing or duplicating labels and reversing multi-label lists. These fixtures assume successful preparation and parsing. They cover repeated and distinct ties, an ordering witness and its absence, clock calls, a routine and volatile and approximate calls.

The trace starts at function, table and pipe visits. It assumes complete traversal, the correct normalized name, accurate printed calls, expression equality, window metadata and correct tie reports. Repeated unkeyed tie checks share the same report in the model. The window report is a separate input even when the dynamic branch passes no keys. Its consistency with the unkeyed report is open. A window visit can divert a call before classification. The proof leaves the validity of that diversion open. Shared time, session, routine and tie assumptions still require independent justification. A clear trace alone cannot establish determinism.

## SQLX binding and premise restoration

The [SQLX extractor](src/admission/sqlx.rs) reads [Input](../../crates/kumosql-prover/src/sqlx.rs) after both constructors succeed. [SqlxBinding](../sql-foundations/behavior/SqlxBinding.lean) checks the [generated functions](../sql-foundations/behavior/RustSqlx.lean) over arbitrary prepared pairs, ordered name maps and table values.

- Pairing requires identical blocks and name maps. Either dynamic flag forces equality of the entire source. Static query selection also requires interpolation, no blocks and no dynamic flag.
- Effective table lookup keeps a caller's entry. A missing key can acquire only the value at its target in the original catalog. A newly inserted alias cannot supply another alias. The theorem assumes unique target-map keys and erases allocation, insertion order in the output and the optional clone.
- Restoration replaces quoted occurrences first and bare occurrences second, in key order. This describes the loop. Textual replacement alone cannot distinguish a literal occurrence from a generated one.

Two additional checks run **only in Lean**.

1. [SqlxRegistry](../sql-foundations/behavior/SqlxRegistry.lean) requires matching targets as well as a static pair. Each proposed premise decomposition must reconstruct its masked text, name every reference correctly, reproduce the original through replacement and preserve the special facts note. The resulting registry must retain every supplied kind. For example, a quoted and a bare key can restore to identical text. If the two kinds disagree, both iteration orders fail the check. With this check and the translated admission decision, a used declared fact other than the note requires explicit authority when the structural identity flag is false.
2. [SqlxTargets](../sql-foundations/behavior/SqlxTargets.lean) accepts a narrow spelling such as `${ref('orders')}`. It compares the interpolation with the target, checks catalog membership and excludes normalized collisions. Under both checks, every right-hand reference has the corresponding original table value on the left and resolves to the exact registration in the evaluator model. This uses [Resolution.exact_read](../sql-foundations/behavior/Resolution.lean) for a constructed one-argument request.

[RegistrySqlx](../sql-foundations/behavior/RegistrySqlx.lean) adds a stricter development checker. It requires one masked entry per distinct write key, matches labels and kinds in both directions against the translated registry, preserves fixed labels and the note, and rejects any two distinct keys that collapse after restoration. With those checks, an actual schema fact still requires authority after restoration and a hazardous differing projection still prevents admission. Executable examples accept a complete certificate and reject missing, extra, duplicated or misclassified rows. A synthetic quoted and bare pair with the same kind passes the earlier checker and fails the new one. Reachability from a real schema is open.

[SchemaBinding](../sql-foundations/behavior/SchemaBinding.lean) starts from the original caller catalog. The [ordered projection](../sql-foundations/behavior/RustSchemaBinding.lean) retains the optional clone, the order of insertions and the fallback in the static arm of `assess`. The translator pins the wrapper, prefix and static branch around the selected expressions. On unique map keys, lookup agrees with the earlier effective projection. Missing targets produce no insertion. If nothing is inserted the assessment keeps the original schema, including the distinction between an empty schema and no schema.

The development checker applies the literal-target and restoration checks to the derived catalog. In the forward direction a masked key receives the caller's exact payload and using one of its declared facts requires authority for a distinct query. In reverse, every restored declared fact except the general note has a unique masked table and label. Restoring that table's caller key yields a declaration in the original catalog. Foreign key parent lookup still runs against the extended catalog. Starting from a successful modeled admission, `admitted_source` derives the unique source of every used label outside the fixed list and general note without assuming a kind or a successful lookup. A concrete trial accepts an authorized restored NOT NULL fact and refuses both an unauthorized use and a reference to the wrong table. The checker rejects missing aliases, changed declarations, shadowed keys and mismatched right targets.

The checks still take decompositions and catalog data as inputs. The projection assumes canonical name-map iteration, nonempty keys, compatible string replacement and ordinary clone and lookup semantics. Production does not run the Lean checker.

### Physical reads

The [read extractor](src/admission/sqlx/reads.rs) projects the last decision in `Input::new`, `physical_reads`, and the scope and table callback branches of the mutable AST visitor. [ReadInput](../sql-foundations/behavior/ReadInput.lean) describes a path through enclosing WITH clauses. At each level Lean computes visibility from the names, recursion flag and optional CTE index. A nonrecursive CTE sees earlier bindings, a recursive one sees the entire list, and the query body sees every binding. A local match requires an unqualified name and ASCII case-insensitive equality.

[ReadProof](../sql-foundations/behavior/ReadProof.lean) equates the modeled map update loop with counting nonlocal visits, including repetitions across statements and the empty map on parse failure. It characterizes the final dynamic flag for arbitrary supplied traces and occurrence counts. The development checker computes nonoverlapping occurrences in the masked SQL using [TextSplit](../sql-foundations/behavior/TextSplit.lean). It requires a nonempty key without dots, positive multiplicity and equality with the **total** table count. Two synthetic examples show why these additional checks matter. A missing key and a failed parse can both give zero. An extra captured callback can leave the physical count unchanged. Reachability of either inconsistent trace from Rust is open.

For a checked pair, every visit to a masked key on either side is a single unshadowed table and each side has its own exact multiplicity. Starting with successful modeled admission, `admitted_read` recovers the unique source of a nonfixed premise and its authorization condition. If the source was added by alias binding, both sides read its key. A direct caller declaration may be registered even when neither query reads it.

Rust still supplies the masked text, name parts, initial dynamic flag, literal classification and complete paths through the parser and visitor. Counter overflow, string operations, map behavior, source positions and external table identity remain assumptions. The [finite replay](../sql-foundations/behavior/ReadExamples.lean) compares eight complete maps and five SQLX decisions with hand-written paths. These cases exercise the real parser without establishing general correspondence.

## Read-only validation

The [extractor](src/admission/readonly.rs) produces [RustReadonly](../sql-foundations/behavior/RustReadonly.lean) for two separate local decisions. Both start with the supplied character count, limit and blankness. Both reject a failed parse or tokenization. Their inputs and guarantees differ.

### Strict AST path

[ReadonlyAst](../sql-foundations/behavior/ReadonlyAst.lean) connects [the SQL validator](../../crates/kumosql-sql/src/validation.rs) to the front-end contract. It replaces the whole-statement Boolean with an explicit root, recursive query shape and visitor trace. The shape check holds for every modeled combination of SELECT, FROM, parentheses, set branches and CTEs. The two detectors run the same predicate over the same walk. An accepted input has one query and every reported statement event is a query.

The [field extractor](src/admission/readonly/graph.rs) starts at the payload of `Statement::Query`. It follows fields of reachable structs and every enum variant, including tuples and elements of `Vec`, `Box` and `Option`. It treats `Statement` as a terminal so a newly reachable edge appears in the projection. Lean proves that no field path of any length reaches this terminal. The argument is independent of visitor coverage. It assumes that Rust resolves the extracted names and containers as modeled. Unrecognized reachable field types stop extraction.

This does not establish how SQL text maps to the AST, whether the visitor trace is complete, which functions a query can invoke or whether every execution is free of effects.

### BigQuery token path

[ReadonlyLex](../sql-foundations/behavior/ReadonlyLex.lean) checks [the token gate](../../crates/kumosql-bq/src/sql_validation.rs) over arbitrary token streams. The statement must start with SELECT or WITH after zero or more opening parentheses. Only semicolons can follow the first delimiter. At every position an unquoted word outside a dotted path must avoid the five forbidden spellings and the two FOR locking clauses. The theorem checks the extracted list against a separate policy and expresses adjacency through arbitrary decompositions of the statement.

[WarehouseProof](../sql-foundations/behavior/WarehouseProof.lean) composes that result with a [projection](src/admission/readonly/warehouse.rs) of the lexer, both closing-delimiter scans and the default validator. For arbitrary SQL strings and scalar limits, `text_iff` characterizes success from text alone. A successful segmentation accounts for every character exactly once in nonempty spans, including skipped whitespace and comments. The grammar specifies the first unescaped closing delimiter, maximal runs, prefixed literals and number continuations. `partition_unique` gives uniqueness even for discarded spans. `suffix_only` rules out any token other than a semicolon after a separator in that segmentation. `default_iff` fixes the public bound at 20,000 characters.

The extractor checks complete function bodies against supported syntax and emits the varying ASCII delimiters and bound. It models Rust byte offsets by scalar positions. This relies on non-ASCII UTF-8 bytes never equaling an ASCII delimiter, including the remaining continuation bytes after a backslash skips one byte. The translator, UTF-8 slicing and iteration, whitespace tables for trim and byte scanning, ASCII character tests and folding, arithmetic without overflow and Rust library behavior remain trusted. The gate checks neither balanced parentheses nor server syntax or effects. The next section covers local dry-run handling and construction of the execution request.

The development replay compares exact token kinds and spellings or lexical failure plus default, exact-length and one-short decisions on 40 fixed inputs. These include escaped multibyte text, five unfinished constructs, raw and triple quotes, lock words across comments, dotted paths and repeated separators. This is finite evidence for the projection.

### Bounded query POSTs

[BoundedProof](../sql-foundations/behavior/BoundedProof.lean) composes the warehouse text theorem with the [request path](../../crates/kumosql-bq/src/dryrun.rs) through the first execution POST. The [extractor](src/admission/readonly/bounded.rs) checks every statement in that prefix, seven complete helper bodies and the page constant. It projects the request arguments, the HTTP error rule and the response fields the guards consume. Credential availability on each call and the optional dry-run reply are environmental inputs. The projection computes acceptance from raw SQL, options, project, status and decoded JSON fields.

- `starts_iff` requires the text gate, positive limits, a valid label, a nonblank project and a successful first token lookup. No request precedes the dry run.
- `permit_iff` requires status below 400 and no top-level error key, even one with a null value. A nonempty string at `statistics.query.statementType` must be exactly SELECT. An unsigned count at `statistics.totalBytesProcessed` takes precedence over the query-level count, even at zero. A missing or malformed top-level count permits fallback. The chosen estimate may equal the cap.
- `missing_fields` records a limit of the production policy. A 200 response with an empty object passes this gate. A missing type supplies no server confirmation of SELECT, and an absent estimate supplies no cost evidence.
- `posts_iff` and `execution_iff` characterize execution in both directions, including the second token lookup. The requests preserve the same project, raw SQL, trimmed nonblank location and GoogleSQL mode. The execution request carries the user's cap as decimal text, label, cache setting, timeout and a first page of at most 10,000 rows. `execution_suffix` connects every execution to the lexical rule for exposed statement separators.

The [replay](../check_lean.py) compares the ordered URLs and request bodies from 42 synthetic cases against Lean using the library's mock transport. The mock stops at the execution call. Thirteen cases made no request, twelve made only a dry run and seventeen reached the execution POST. These examples give finite evidence, including missing credentials at either call, a failed dry-run transport, malformed counts, conflicting estimates, wrong statement types, missing fields and a saturated row limit.

The trusted boundary includes the syntax translator, the warehouse lexer assumptions, unique decoded object keys, Rust and Lean character and number operations, u64 conversion, project escaping, JSON serialization, token and transport effects, and normal completion of omitted schema and diagnostics computations. The POST model ends at the first execution call. The next proof continues through the returned result. Server semantics and billing enforcement remain open.

### Bounded query results

The [continuation extractor](src/admission/readonly/bounded/pages.rs) first checks the same authorization prefix as `--bounded`. It then checks the remaining statements of [run_bounded_query](../../crates/kumosql-bq/src/dryrun.rs), the polling timeout string, `Field::from_api` and `cell_text`. The [result proof](../sql-foundations/behavior/PageProof.lean) starts with the original SQL, project, options, token availability, dry-run response and a finite sequence of execution and GET responses. Each frame contains HTTP status, decoded JSON and an elapsed time observation for the polling decision. An exhausted sequence represents a transport failure.

- `run_iff` characterizes every successful result and the entire ordered sequence of GET arguments. Success requires the earlier authorization theorem, a successful execution response, a valid polling prefix and a sequence of data pages ending at the first missing or empty string token. The initial job ID and location persist across all requests, even if later responses supply different ones. The model projects parameters before URL encoding.
- `poll_iff` requires another poll only for an explicit false completion flag. Each additional poll needs a job ID and elapsed time strictly below the limit. The original code accepts an absent or malformed completion flag. Pagination starts at the first completed response. Later pages do not recheck the completion flag or the elapsed time.
- `raw_correspondence` relates every result index to the same index across the contiguous sequence of raw pages. The total raw row count equals the returned count and fits the configured limit. `overflow_stops` rules out fetching another page after exceeding that limit. The first completed response supplies the cache flag and column names, falling back to the planned schema for an empty column list. Rows have exactly that width. Missing and null cells produce no text and extra cells are ignored. The billed count is the first usable value across the data pages, including zero.
- The [offline replay](../check_lean.py) checks all projected GET arguments and all successful result fields against 24 mock scripts. These include repeated tokens, escaped identifiers, missing job references, delayed completion, conflicting schemas, malformed rows, empty pages, zero billing and transport errors. The timing fixtures distinguish an immediate timeout from a run with time left. They do not replay clock measurements.

The proof is universal over finite modeled inputs. Success makes no claim about rows omitted by the server. The library has no pagination cycle check, so an unbounded stream of empty pages with tokens need not terminate. The translator, decoded JSON, non-string cell serialization, character and numeric primitives, elapsed time, HTTP and credential effects, URL encoding and normal completion of omitted computations remain trusted. Failure descriptions are abstracted and Rust implementation correspondence remains open.

## Reproduce

```sh
python3 -ISB experiments/proof-coverage/check_admission.py
python3 -ISB experiments/check_lean.py
```

The first command regenerates all projections in memory and compares them with the committed files. The second builds the original modules and translates temporary copies with deliberate errors.

- Nine closed typing mutations invert right-child checks, type or alias equality, accept ambiguous names, change literal types, weaken either operand guard or change a comparison or null-test result type.
- Eight closed comparison mutations change string rendering, the row separator, multiplicity accumulation, width, NULL finalization, type equality, name policy or bag equality.
- Seven admission mutations restore the old note exception, use infallibility to exclude NaN, reverse fact consumption, authorize an external premise, record a refusal as reliance, invert the output-name check or accept planner-only evidence.
- Eleven FLOAT64 mutations skip array, cast, range, struct, division, nested element, field or leaf checks, allow AVG or FLOAT64, or accept just one side of a pair.
- Eight registry mutations change the kind of the NaN or errors label, the general note, a scoped key, a non-NaN fact or a NOT NULL fact, or make the NaN label collide with a routine or fact label.
- Nine schema mutations discard leading project components, select an ambiguous suffix, map floating aliases to integers, misclassify BOOL or FLOAT64, invert the column-list test, accept floating or unknown domains, or omit BIGNUMERIC from exact decimal evidence.
- Eight containment mutations reverse mode or witness transfer, allow identity discharge, overstate the observation, invert positional authorization, skip the pipe guard, take the wrong side of EXCEPT or flatten the wrong union.
- Seven SQLX mutations weaken dynamic-source or name matching, allow blocks in static queries, overwrite caller entries in either projection, drop the schema fallback or omit quoted replacement.
- Four disclosure mutations reverse the ordering witness, suppress the shared time or routine premise or change the session function name.
- Nine volatility mutations remove fresh key generation, overlap approximation and stable calls, change approximation spelling, reverse sampling, skip array, inner LIMIT, window or unordered LIMIT checks, or reverse the tie policy.
- Seven dynamic identity mutations change arity or name rejection, invert the blocker or structural test, broaden arithmetic disclosure, reverse query equality or replace the compilation premise with a registered NaN assumption.
- Eight read mutations reverse recursive visibility, ignore qualification, compare case sensitively, count only local reads, double increments, reverse target or multiplicity tests or overwrite an existing dynamic flag.
- Eleven result mutations change null handling, row width, schema fallback, token filtering, completion defaults, row order, the limit boundary, either polling time check or parameter, billed count precedence or the cache default.
- Twelve bounded-query mutations change the status or error key test, count parsing or precedence, planning success, statement type, estimate comparison, option limits, dry-run or legacy flags, or the billed cap. Removing local validation must fail during extraction.
- Nine warehouse mutations change line and block boundaries, backtick closure, decimal continuation, either escape path or the default character limit.
- Eight validation mutations add a nested statement field, disable a detector, change the inclusive size boundary, combine the detectors incorrectly, accept another statement, remove MERGE, broaden the path exception or omit FOR SHARE.
- Seven filter mutations move DISTINCT, omit wildcard replacements or HAVING, remove COUNT, allow HAVING before a window, hide a declaration or require windows on both sides before blocking a change.
- Three alignment mutations permit unequal lengths or weaken comparisons of compact text and masked structure. Eight predicate mutations allow filter agreement for a projection, omit facts on either route, drop a premise or a note, ignore a failed pair, suppress NaN disclosure or reverse the duplicate test.

Each modified module must compile and then break its designated theorem in the unchanged proof file. Replacing the entire premise check with a vector clear must fail at extraction. The tests leave production Rust untouched.

For an intentional Rust change, inspect the extracted guards and matched statement shapes. Run `python3 -ISB experiments/proof-coverage/check_admission.py --regenerate` and review the Lean diff. Follow the [inventory change protocol](README.md#change-protocol) and rerun both commands above. Unsupported syntax needs an explicit extension and control before regeneration.

## Approach and limits

A syntax-directed translator works here because the decision has a small finite vocabulary and accumulates reasons without inspecting their payloads. It reuses the development scanner's Rust parser. It translates Boolean expressions and ordered matches, checks fixed surrounding statements and enum shapes, and maps the premise loop to a list fold. A new arm or effect outside the supported fragment stops extraction. Even some changes to diagnostic text require review. The generated source is compared with the checkout independently of the inventory lock.

The remaining assumptions are substantive.

- The translator, syntax parser, name and type resolution, standard macros, normal termination, Boolean operations, enum mapping, iteration, allocation and vector semantics are trusted. The kernel checks the generated functions. No Rust compiler correctness, typed intermediate representation correspondence or executable equivalence proof is provided.
- Rust supplies the assessment. Proof status, completeness of the premise registry, resolution of declared facts, same-query checks, floating-point exclusion beyond the checked trace, failure analysis and determinism remain open. In particular a wrongly classified `Proved` premise can still pass policy.
- The modeled SQLX flow takes source identities, static masks, parsed statements, layout, routine agreement, proof evidence, independence and planner status as inputs. Linking those values back to exact SQL and the caller's policy remains open. Authorization alone cannot prove that two queries return equal results.

The next steps for this route are to derive prepared pairs from SQLX text, verify the completeness of the supplied premise list and establish the structural judgments from the actual queries. For larger Rust fragments, type-resolved extraction would reduce the reliance on spelling and manual control-flow templates. It would still need semantics for the selected library operations and a checked relation to the Lean input types.
