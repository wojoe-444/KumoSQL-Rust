# What a BigQuery equivalence verdict guarantees

This is the target contract for #90, including scoring (#92) and rule review
(#94). The existing Rust statuses are evidence to interpret. They do not
certify that every obligation below was checked.

## Decision table

First fix the question. For the same finite database, bindings, parameter
values and evaluation context, compare two valid read-only queries. Quantify
over **every** admissible input, including empty tables, duplicates and NULLs.
The default observation is the ordered output schema and an unordered bag of
typed rows. For each row r require count(left, r) = count(right, r).
Compare independent permitted executions, even for identical query text.

| Analyst outcome | Required evidence | Automatic production substitution |
| --- | --- | --- |
| Unconditional | For every input both queries finish without SQL errors and all executions agree on the full requested observation, without extra hypotheses | Eligible only after the production checks below |
| Scoped | Universal proof for an explicitly narrower observation or domain, e.g. positions only, unordered when order matters, or inputs where both succeed | Refuse outside that scope |
| Conditional | A proved implication under listed additional premises, e.g. uniqueness or coupled tie breaking. Retain any scope restrictions | Refuse while any premise remains external |
| Witnessed difference | One admissible input with a checked discrepancy in the requested observation, e.g. one copy versus two | Refuse and show the discrepancy |
| Unresolved | Missing obligation, unsupported construct, inconclusive search or exhausted budget | Refuse and identify the cause |

Score the original question. A checked witness against it takes precedence
over a narrower theorem. Keep the theorem separately with its restrictions.
A witness violating a premise cannot refute the restricted claim. A proposed
fix without a proof of sufficiency is a hint only. Record unsupported and
timed out separately from ordinary unknown. A wrong answer is a scoring
failure, never additional coverage.

For example, a SQL-only bag proof that excludes runtime errors can count
as proved for a successful-results benchmark. Label its scope in the score
and leave production interchangeability unresolved. If a theorem needs a
declared key as well, report it as conditional even within that benchmark.

## Inputs and dependencies

Record the run mode separately from the facts actually used. Retain their
sources, scope and dependencies through every step, including containment.

| Mode | Admissible evidence |
| --- | --- |
| SQL only | Query text, including CTEs, literals, casts and language guarantees. Quantify over all compatible resolutions of unknowns |
| Names and types | Also bind supplied column names and types, including known comparison metadata. No key, range or non-NULL promises |
| Upstream derived | Also use facts proved from the supplied upstream SQL at the bound model version. Preserve schema dependencies and prove the input really is that output |
| Authorized assumptions | Also use explicitly admitted premises for this operation and scope. List each consumed premise and label dependent results conditional |

A theorem can be unconditional for a resolved schema or composed project
without being SQL-only. An upstream proof that consumes a contract inherits
it. A declaration, passing sample, inferred business key or solver suggestion
does not authorize a fact. Never silently retry a weaker mode with stronger
inputs.

## Observation and refusal boundaries

**Schema.** Require equal arity, column positions, exact exposed names
(including case), resolved GoogleSQL types, nested field layout and applicable
collation. Apply this even to zero rows and to columns containing only NULL.
For example, `1 + NULL` and `1 = NULL` both emit NULL but have different
types. Ignoring names waives only the name check. Resolve stars and generated
names or prove they coincide symbolically. An unknown type shared by the
same bound column can pass through unchanged. Two missing type labels do
not establish equal types. Refuse any step requiring an unknown coercion,
comparison, function overload or type property unless valid for every
compatible resolution.

**Rows.** Compare fields positionally and arrays in element order. Match
two NULLs of the same type for result counting. Zero rows, one NULL row and
two NULL rows are three different bags. Use exact returned values, without
implicit casts, approximate tolerances or case folding. For this observation
group FLOAT64 NaNs together and both zeros together. This does not license
substitution inside an expression that can observe a sign or other hidden
distinction. Refuse unmodeled value domains. See GoogleSQL
[data types and grouping](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/data-types).

**Predicates and keys.** Only TRUE passes a filter or matches an ON clause.
FALSE and UNKNOWN remain distinguishable under projection and negation.
`NULL = NULL` is UNKNOWN and NaN fails self-equality, even though grouping
can coalesce repeated values. Thus `x = x` cannot in general replace
`x IS NOT NULL`. Respect each operator's NULL policy, coercions and
[collation](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/collation-concepts).
To infer at most one match from grouping, prove that any two keys matching
the same probe would belong to one group. Binary groups `A` and `a` can
both match `a` under `und:ci`. Likewise distinct INT64 keys 2^53 and
2^53 + 1 can collapse under FLOAT64 comparison. Refuse elimination if this
implication is missing (#91, #100). A possible fanout alone does not refute
a final DISTINCT result. Check what reaches the output.

**Containment.** For narrow N and broad B require count(N, r) <= count(B, r)
for every r. Set containment compares only positive membership. Mutual bag
containment yields bag equality only under the same domain, comparison and
premises. Check schema separately. Mutual set containment cannot recover
multiplicity.

**Errors.** The scoped successful-results theorem quantifies only over
executions where both queries succeed. It requires no global error-freedom,
can be vacuous, and says nothing about a change from success to failure.
For unconditional equivalence and automatic replacement require both sides
to be SQL-error-free on every admissible input, including intermediate
operations. A checked success versus error refutes interchangeability only.
Two failures supply no row evidence. Exclude infrastructure failures, cost
and resource limits from SQL semantics.

Preserve the selected branches of [conditional expressions](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/conditional_expressions).
At zero, `IF(x = 0, 0, 1 / x)` succeeds and `1 / x` fails. Refuse to
hoist a potentially failing division, cast or overflowing intermediate
without a proof of safety. Do not assume left-to-right short circuiting for
[AND or OR](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/operators).
An exact-arithmetic hypothesis alone cannot discharge overflow or rounding.

**Order and choice.** Bag comparison ignores final presentation order only.
Sequence comparison requires the same row at every position. Prove a
deciding order or that every permitted permutation is indistinguishable.
Even for bags, account for ORDER BY inside aggregates and windows and for
LIMIT/OFFSET at every level. With rows (score, id) = (7, 1), (7, 2),
`SELECT id FROM t ORDER BY score LIMIT 1` can emit either id. Matching
syntax cannot settle this. Ordering also by id settles this example.
Ties among identical projected rows are harmless if no other consumer can
observe the choice. Refuse observable volatility, unstable floating reductions,
arbitrary representatives or unresolved peers. A shared clock or common tie
choice needs an explicit premise unless guaranteed by the context.
One differing sample under uncontrolled choices cannot diagnose a rewrite.

## Reading the existing Rust results

This mapping describes the current API at `61069cd`. Keep the original
status and options alongside the analyst interpretation. No new serialized
variants are required.

| Current evidence | Interpretation and limits |
| --- | --- |
| `EquivalenceResult.status = Proven` or `SmtStatus::Proven` | Candidate proof under the selected options and `assumptions`. The `proven()` helpers check status only. Ordinary native static and closed paths list `ERRORS_ASSUMPTION`. At most successful-results scope until safety is established, even if no user facts were used |
| `SmtStatus::ProvenConditionally` | `conditionally_proven()` identifies the implication. Read all `conditions` together and retain `assumptions`. The public adapter maps it to `EquivalenceStatus::Unknown`, copies conditions and clears assumptions. Preserve the SMT result if those dependencies matter |
| Either `NotEquivalent` | Inspect the checked `counterexample` or a statically established schema discrepancy (arity or known names can differ without a database). Check witness validity, types, premises and observable difference. Conditions can coexist with a witness |
| Either `Unknown` | Check `timed_out` first (false can be omitted in JSON), then conditional evidence, unsupported cases and remaining causes. No dedicated unsupported variant. Preserve `reason` and `diagnostics`. Do not infer a proof from free text |
| `ContainmentResult.status` | `Contained`, `NotContained` with witness, or `Unknown`, for the specified direction and `semantics` (`Bag` by default or `Set`). Comparison ignores names and row order. Retain `method` and `assumptions`. There is no timeout flag or conditions field here |

The public `proof_method` corresponds to SMT `method`.
`normalized_left/right` and public fingerprints help explain matching.
Neither is a certificate. The default `compare_names = true` checks known
names using lowercased identifiers. It cannot certify exact exposed labels.
Closed evaluation checks inferred types even on empty and all-NULL outputs.
There is no general pair of resolved output schemas in these results.
`ProverSchema` can mix names and types with declared facts. Build a clean
input per mode and record upstream provenance outside these fields.

The default `ignore_row_order = true` requests bags. Setting it false
requests order comparison but does not certify a total order. A top-level
LIMIT proof can carry a tie warning in diagnostics. Check tie sites and
dependencies separately. Treat `same_tie_breaking`, `exact_arithmetic`,
routine behavior and masked template stability as hypotheses whenever
relied upon. A skipped check or unsupported translation is a gap, never
a premise the caller implicitly accepted.

## Evidence and production use

* Record the backend actually used, fragment, translation, options, bounds
  and assumptions. Native `smt` does not imply an external solver ran.
  Optional Z3 requires UNSAT on all differences, SAT on the domain and
  UNSAT on the contradiction control. SQLSolver needs EQ on the pair and
  successful distinguishing controls against empty queries. Require a
  faithful encoding of the observation and a trusted or independently
  checked result. A proof about a restricted encoding stays restricted.
* A Z3 SAT model, SQLSolver NEQ, failed control, missing backend, timeout
  or malformed response alone leaves the question unresolved. Reconstruct
  and replay a candidate on both original queries under the same bindings
  before reporting a witness. Retain the input, columns, outputs and
  differing counts or positions. Use synthetic examples in reports.
* Agreement on samples, bounded search without a witness and generated
  `verifier_sql` do not prove equivalence. The verifier compares emitted
  rows and cannot establish empty or all-NULL schemas. A condition's
  `check_sql` describes a check on a snapshot. Neither SQL string grants
  permission to execute it. A configured oracle can change Unknown to
  NotEquivalent on disagreement. Validate its semantics and replay evidence.

**Automatic rewrite gate.** Require an unconditional proof covering the
actual consumer, valid bindings and dependencies at the point of use, exact
schema, preserved observable ordering and choices, and total SQL evaluation.
Recheck the edited query in context. Block if any check is missing, evidence
conflicts, a rule has a known soundness defect, or the operation involves
unverified effects such as script writes. A bag proof alone cannot authorize
a production edit. Keep separate file, access and billing safeguards.

For example, report “Removing the filter admits one more row when b is
NULL. The results agree if b is always non-NULL, assuming both queries
succeed.” Show the input mode, evidence, remaining premises and what would
settle them. Avoid claiming that a difference occurs in the user's data.

## Offline examples

Run `cargo test --offline -p kumosql-prover --test verdict_contract`.
The [integration tests](../crates/kumosql-prover/tests/verdict_contract.rs)
exercise public results, local evaluation and tie analysis. The two
comparison collisions are hand-built witnesses, independent of rule
eligibility. They do not test an implementation of Unicode collation.
No warehouse, external solver or credentials are needed.

### Equality across comparison domains

For `SELECT x FROM t WHERE f=x AND f=y`, adding `AND x=y` can remove a row.
The [GoogleSQL analyzer fixture](https://github.com/google/googlesql/blob/2222014a4f44d99f2e2029f7fc315329ba451efd/googlesql/analyzer/testdata/comparisons_exhaustive.test#L519-L534)
resolves INT64 column equality with DOUBLE as DOUBLE equality after casting
the integer. With FLOAT64 `f` and INT64 `x,y`, take `f=x=2^53` and `y=x+1`.
Under binary64 round-to-nearest ties-to-even both comparisons pass, while
the integer comparison fails. At 2^54 the same example avoids a rounding tie.
For uncollated STRING columns, use `COLLATE(f,'und:ci')` in both comparisons
and `(f,x,y)=('a','A','a')`. Each comparison inherits the probe's
[case-insensitive collation](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/collation-concepts).
The final comparison remains binary. Each original bag contains one row
and each strengthened bag is empty.

The predicate solver uses transitive equality between distinct symbolic
terms when both have declared exact numeric facts. Otherwise each pair
has its own symmetric equality atom, still subject to NULL guards.
Dropping a conjunct remains valid. Missing facts can cost proofs even for
uniform STRING or FLOAT64 columns. This guard does not model comparisons
with literals, ordering, lossy arithmetic, NaN or general collation semantics.

Run `cargo test --offline -j 1 -p kumosql-prover --test equality_domains --test prover_canary`.
The [regressions](../crates/kumosql-prover/tests/equality_domains.rs) isolate
static reasoning with conditional proofs and counterexample search disabled.
The existing canary requires the pinned 37 of 49 pairs in standard mode
and 43 of 49 with extended syntax.
