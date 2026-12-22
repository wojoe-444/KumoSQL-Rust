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

## Why a pair is unknown

Every `Unknown` result carries, next to the free-text `reason` (kept for compatibility), a typed `unknown_reason` (`EquivalenceResult::unknown_reason`, `ContainmentResult::unknown_reason`, `Verification::unknown_reason` for rewrites, `unknown_reason` in the `prove`, `query-containment`, `rewrite` and `semantic-parity` reports, and in a `change-report` verification whose label is `unproven` or `planner_checked`):

```json
{
  "code": "missing_rule",
  "location": {
    "scope": "query: derived table `g` > WHERE",
    "left_fragment": "k > ?",
    "right_fragment": null
  },
  "resolution": {
    "kind": "prover_rule",
    "detail": "a rule that moves a filter on a grouping key between the outer query and the aggregating subquery (above and below the GROUP BY) does not exist yet",
    "rule_family": "filter on a grouping key above an aggregate"
  }
}
```

* `code` is one of a closed list: `missing_rule` (no algebraic rule relates the two queries), `masked_template` (a `${...}` expression can expand to any SQL: compare compiled SQL), `missing_schema` (a declared column, table or type is absent, or a float aggregate needs a declared exact type), `missing_declaration` (the pair holds under facts nothing declares: the conditions are listed), `nondeterministic` (a random or clock value, `LIMIT` without a total order, or a tie-dependent window or aggregate), `unsupported_syntax` (a construct the prover does not model, named in the reason: for example a set operation that matches columns by name over a `*` or an unnamed column), `parse_error`, `statement_mismatch` (the compared units differ outside the query: statement count, written object, config block, a changed execution setting), `timeout`, `size_limit`, `budget`, `invalid_request` (the question as posed cannot be answered, for example an exact sequence comparison without `ORDER BY`, or a model that exists in one snapshot only) and `backend_unavailable`.
* `location.scope` is a path through the compared unit (`query`, `statement 2`, `CTE `daily``, `derived table `d``, `WHERE`, `output column 3`, ...) and is never empty. The fragments are the SQL at that place on each side with every literal replaced by `?` and long text cut short. A report never carries the values of a query.
* `resolution.kind` says what would settle the pair: `declaration` (declare a key, NOT NULL, a type), `schema_column`, `compiled_graph` (supply the compiled SQLX), `prover_rule` (a rule that does not exist yet), `raise_limit` or `revise_input`. A `prover_rule` resolution always names a `rule_family`. The classifier compares the two queries and names the first difference among: `filter on a grouping key above an aggregate`, `set operation rewrite`, `window function rewrite`, `DISTINCT and GROUP BY interchange`, `semi-join and subquery decorrelation`, `outer join reordering or elimination`, `inner join reordering or elimination`, `CTE inlining or derived table flattening`, `relation substitution`, `aggregate function rewrite`, `ORDER BY and LIMIT rewrite`, `scalar function rewrite` and `expression equivalence beyond the predicate solver`. `unclassified` is reported only when nothing matches (for example a pair whose structure could not be read).

`semantic-parity` sets the code where it fails, before any proof is tried: `parse_error` (SQL that does not parse), `statement_mismatch` (an input that is not exactly one query: several statements, or another kind of statement), `invalid_request` (an empty query, a column mask that selects no output column, a star dimension without `join_keys`, a wildcard that selects nothing or whose `EXCEPT` and `REPLACE` contradict each other), `unsupported_syntax` (a set operation or pipe shape, `QUALIFY` or `LIMIT` on the legacy side, a wildcard that cannot be expanded: over several sources, over a subquery, or over a `STRUCT` value) and `missing_schema` (a wildcard over a table the schema does not declare, or an `EXCEPT` or `REPLACE` that names a column it lacks). Its scope names the input (`legacy SQL`, `replacement target`, `star dimension 'name'`, `column mask`); the note names tables and columns, never SQL. `missing_rule` stays for a derivation that no parity rule produces, and is what an `unproven` report (a suspected, undemonstrated difference) carries.

A reason explains an unknown. It is never evidence, and a family name is a statement about the prover's rules, not a claim that the queries are equivalent or different. In a script the scope starts with the statement (`statement 2: ...`). The change report's `cost` field, when it is `unavailable`, now says which input is missing (`missing_input`).

### Identical sources

Two byte-identical sources are always `Proven`, with method `identical`, never `Unknown`: equal text is the same query, equal to itself by reflexivity. This holds for text the prover cannot otherwise decide: nondeterministic values, `LIMIT` without `ORDER BY`, ties, routines, masked SQLX templates, text that does not parse. A deadline that has already expired still refuses: that is a refusal to do any work, so the result stays `Unknown` with code `timeout`. The proof records `IDENTICAL_SOURCE_PREMISE`: it says the text is one query, **not** that two executions return the same rows. Random and clock values, tie-breaking and the expansion of a masked template can differ between runs, and the proof is silent about that. For that reason, automatic use ([`admission`](#admission-in-rust)) treats the premise as discharged only when the query is deterministic on its own merits; for a volatile or tie-dependent query, a masked template or text that does not parse, the premise stays external and the result is conditional, so it never authorizes a change. The prover itself (`prove_equivalent`, `prove_statements` and `EquivalenceResult::reflexive`) treats two sources that differ in any byte, including whitespace, as two sources. The `prove` report (and `replay` of its records) also reads a pair that differs only in layout as one query: whitespace, comment spacing and keyword case, with every other token (string literals and quoted identifiers included) and the comment text kept, as checked by `kumosql_rewrite::layout_only_change`. Such a pair records `LAYOUT_ONLY_SOURCE_PREMISE` instead, on the same terms as the identical one. Any other respelling of a nondeterministic query stays `Unknown` with code `nondeterministic`.

## Reading the existing Rust results

This mapping was written against `61069cd` and rechecked against `e9cc5cc`.
The result types, status mapping and backend sources it cites did not change
between them. Containment changed in #139, covered below. Keep the original status and options alongside the analyst
interpretation. No new serialized variants are required. A legacy status is
evidence to classify, never a verdict by itself.

| Current evidence | Interpretation and limits |
| --- | --- |
| `EquivalenceResult.status = Proven` or `SmtStatus::Proven` | Candidate proof under the selected options and `assumptions`. The `proven()` helpers check status only. Classify it with the next subsection. The status never reaches unconditional on its own, even if no user facts were used |
| `SmtStatus::ProvenConditionally` | `conditionally_proven()` identifies the implication. Read all `conditions` together and retain `assumptions`. The public adapter maps it to `EquivalenceStatus::Unknown`, copies conditions and moves the assumptions to `conditional_assumptions` (see [Admission in Rust](#admission-in-rust)) |
| Either `NotEquivalent` | Inspect the checked `counterexample` or a statically established schema discrepancy (arity or known names can differ without a database). Check witness validity, types, premises and observable difference. Conditions can coexist with a witness |
| Either `Unknown` | Read `unknown_reason` first (typed code, location, resolution; see [Why a pair is unknown](#why-a-pair-is-unknown)). Then check `timed_out` (false can be omitted in JSON), then conditional evidence, unsupported cases and remaining causes. `unsupported` marks unsupported or unreadable input. Preserve `reason` and `diagnostics`. Do not infer a proof from free text |
| `ContainmentResult.status` | `Contained`, `NotContained` with witness, or `Unknown`, for the specified direction and `semantics` (`Bag` by default or `Set`). Comparison ignores names and row order. Retain `method` and `assumptions`. There is no `timed_out` flag or conditions field here |

The public `proof_method` corresponds to SMT `method`.
`normalized_left/right` and public fingerprints help explain matching.
Neither is a certificate. The default `compare_names = true` checks known
names using lowercased identifiers. It cannot certify exact exposed labels.
Closed evaluation checks inferred types even on empty and all-NULL outputs.
There is no general pair of resolved output schemas in these results.
`ProverSchema` can mix names and types with declared facts. Build a clean
input per mode and record upstream provenance outside these fields.

`prove_statements` checks more for statements than the query proof gives.
A `CREATE TABLE ... AS`, `CREATE VIEW ... AS` or `INSERT ... SELECT` pair is
proven only when the written columns are shown to agree: types, and exact
names except for `INSERT`, which writes by position. They can agree because
the queries are identical, the items are the same over the same sources, they
reference the same base column, or type inference over the declared types
gives the same type. Type inference needs the `kumosql-prover` feature `types`
(the `kumosql` features `types`, `pipeline` and `local` turn it on; `proof`
does not). Otherwise the pair is `Unknown`. A view's queries are
proven without the declared facts, because later reads can see data where
those facts fail. Identical statements that the prover does not read must
pass the nondeterminism gate. A `CALL` relies on the routine assumption.
A view runs its body each time a statement reads it. The gate judges a view
body the schema records (`TableSchema::with_view_query`, JSON
`"kind": {"view": "SELECT ..."}`) as a query the statement runs, and a
relation recorded as a table (`with_base_table`, `"kind": "table"`) needs
nothing. Any other relation the statement reads records `VIEWS_PREMISE`. The
table a DML statement writes is a table. `CREATE TABLE ... AS` and
`INSERT ... SELECT` pairs judge the views both queries read the same way.
When the SQLX source holds a masked expression that is not a resolved table
reference, an identical statement also records the masked-expression
compilation premise, as an identical dynamic query does.
In a script, a statement's proof ignores declared facts about relations that
earlier statements might write. Facts are matched by base name. After a
`CALL`, `EXECUTE IMMEDIATE` or unmodeled statement, no facts are used. Facts
declared for a view over a written table are still used.

The default `ignore_row_order = true` requests bags. Setting it false
requests order comparison but does not certify a total order. A top-level
LIMIT proof can carry a tie warning in diagnostics. Check tie sites and
dependencies separately. Treat `same_tie_breaking`, `exact_arithmetic`,
routine behavior and masked template stability as hypotheses whenever
relied upon. A skipped check or unsupported translation is a gap, never
a premise the caller implicitly accepted.

### Classifying a legacy `Proven`

Evidence mode and scope are two separate labels. Record both.

1. **Mode** comes from the inputs the run actually received (the four modes
   above), never from the assumption list. A schema that supplies only names
   and types is *Names and types* even when the result is scoped. Any
   `(declared ...)` text means declared facts were consumed. The mode is then
   *Authorized assumptions* only if each fact was authorized for this
   operation. Otherwise the declaration is an unauthorized premise.
2. **Scope** comes from the `assumptions` list of the backend that produced
   the result, read as a set of exact recognized texts:
   * Only `ERRORS_ASSUMPTION` (`runtime errors (division by zero, overflow,
     failed casts) are not modeled`), plus on the closed path its method
     note `queries that read no data are evaluated exactly by the bounded
     evaluator`, gives the **successful-results scope**: *Scoped*, never
     unconditional. The note names the scope. Listing it never discharges it.
   * Every other recognized text below is an external hypothesis. Its
     presence makes the result **Conditional** until it is discharged.
   * A text that is not recognized **fails closed**: treat it as an
     undischarged premise, so the result is Conditional at best, and refuse
     production use. Do not match on prefixes alone. This can cost coverage
     (some tie-analysis key bases are structural), never soundness.
3. **Discharge** means the premise is proved from admitted evidence for every
   input in scope. Alternatively the claim is restricted to the inputs where
   it holds and that restriction is stated, which makes it Scoped on that
   domain. A passing sample, a solver run, a `same_tie_breaking` flag or an
   analyst's assurance does not discharge anything.

| Recorded text (constant) | Hypothesis | Typical discharge |
| --- | --- | --- |
| `FLOAT64 values are never NaN` (`NAN_ASSUMPTION`) | No compared or ordered value is NaN, although BigQuery allows it. The predicate-alignment path still records it whenever a filter pair differs. Since #301 the canonicalizer no longer records it: it reads `NOT (a < b)` as `a >= b` only when each operand is a literal, a column of a declared type without NaN (not FLOAT64, not unknown), or a column declared `not_nan` (listed as `t.x is not NaN (declared)`). Otherwise it keeps the `NOT`, and the pair can come back unknown with a `not_nan` condition. | Prove the values cannot be FLOAT64, or restrict the domain to non-NaN. |
| `FLOAT_AGGREGATION_ASSUMPTION` | Matching FLOAT64 `SUM` or `AVG` calls over the same multiset per group use the same reduction order and rounding. BigQuery can choose different orders across executions. | Require a common reduction order and rounding, or use exact inputs. This premise never licenses regrouping partial sums. |
| `rows that tie on an ordering are broken the same way in both queries ...` (`SAME_TIE_BREAKING_ASSUMPTION`, then the site), and key bases in tie analysis | Tie order is shared, or a key decides the order. | A proved unique key under the ordering's own equality, or a total order. The option is not a discharge. Commands that prove an edit admit it (`--same-tie-breaking`, or `--admit execution`) only when every such site is unchanged and chooses between rows tied on an ordering (`grant_same_tie_breaking`), and keep it listed. |
| `CURRENT_DATE/CURRENT_TIMESTAMP-style calls return the same value in both queries ...` (`STABLE_QUERY_ASSUMPTION`) | One shared clock and session: `CURRENT_DATE`, `CURRENT_DATETIME`, `CURRENT_TIME`, `CURRENT_TIMESTAMP`, `SESSION_USER` and `CURRENT_USER` give one value for both sides. Typed as the `execution` assumption `stable_query`; per-row values (`RAND`, `GENERATE_UUID`, ...) never prove. | A context that guarantees a single evaluation time, or a bound value. Admitted only by an explicit execution admission (`--admit execution`); the default refuses it. |
| `user-defined functions are deterministic` (`ROUTINE_ASSUMPTION`) | Routines are pure. | Inline or pin the routine definition and prove it. |
| `the relations a statement reads are tables, or views whose bodies are deterministic ...` (`VIEWS_PREMISE`) | A statement reads no view whose body is nondeterministic. Recorded by statement proofs when the schema does not say whether a relation is a table or a view. | Record each relation's kind and view body in the schema. |
| `+, - and * are exact ...`, operand, order and fixed-point texts (`exact.rs`) | No rounding, no overflow, undeclared operands exact. Opt-in through `SmtOptions` only. | Declared exact types plus a proof of no overflow in every intermediate. Never by the option. |
| `... has exactly its declared columns (declared)`, `... holds ... values (declared type)` | Column lists and operand types come from the supplied schema. A join proof records the key and probe types separately after checking comparison compatibility. | Match each premise against the bound schema. |
| `<table> has the same column list on both sides (SELECT * reads it from the warehouse at run time; no columns are declared)` (`kumosql_prover::star_columns`) | A `*` over a table with no declared columns is compared as one opaque, ordered column list, never expanded. The two queries read the table through the same star forms (`*` or `t.*`, with the same `EXCEPT`/`REPLACE`), and the table keeps one column list between the two runs. Recorded by `prove` as the `data` assumption `star_columns` with the table as subject; a policy that admits `data` accepts it. A pair whose stars differ (`*` against `* EXCEPT (x)`, a star on one side only), or whose star depends on the column list (`USING` or `NATURAL` join, `UNION ... BY NAME`, `GROUP BY ALL`, `SELECT AS STRUCT`, `PIVOT`), is not proven this way: the result is `unknown` with the code `missing_schema`. Columns inferred from usage are never declared columns. | Declare the table's columns (a schema or an `INFORMATION_SCHEMA.COLUMNS` snapshot), or list the columns. |
| `(declared ...)` fact texts, `declared keys and NOT NULL columns hold in the data ...` | Declared facts hold in the data. | Admission by an authorizing policy (see the modes). |
| `<column> compares by exact value: binary collation, no FLOAT64 (assumed; its type does not say)` (`EXACT_VALUE_PREMISE`), `<column> holds STRING values compared by binary collation (declared type; no other collation declared)` (`BINARY_COLLATION_PREMISE`) | A unique key or grouping column whose type does not exclude a coarser grouping groups by value identity: `DISTINCT` and `GROUP BY` do not merge `'A'` and `'a'` or `0.0` and `-0.0` (F-01). Recorded when `DISTINCT` is dropped over a key, or a functional-dependency rewrite groups by the column. Not recognized by admission, so it fails closed even under an authorizing policy. | Declare the column's exact type. `FLOAT64`, `INTERVAL` or a non-binary `COLLATE` in the declared type refuses the rule instead. |
| `columns joined with USING have the same type on both sides: k (t.k, u.k)` (`USING_ASSUMPTION`, then the column and what each side reads) | A `USING` join reads as `ON t.k = u.k` only when both sides hold one type. Recorded as the `data` assumption `using_column_types` when the schema does not declare both types. Declared equal types discharge it; differing declared types leave the pair `unknown`. | Declare both column types (`--schema`), or admit `data` after the check query of the two `INFORMATION_SCHEMA.COLUMNS` rows returns nothing. |
| `a qualified name x.c reads the table aliased x ...` (`QUALIFIED_ASSUMPTION`) | Name resolution the schema did not settle. | Supply the missing column lists. |
| `a masked Dataform expression compiles to the same SQL on both sides` | Template stability. | Compiled SQL for both sides. |
| `the two sources are byte-identical, so they are the same query ...` (`IDENTICAL_SOURCE_PREMISE`) | The proof is reflexivity of one text, not agreement of two executions. | Discharged for a rewrite only when the query is deterministic on its own merits; otherwise external. |
| `the two sources differ only in layout ...` (`LAYOUT_ONLY_SOURCE_PREMISE`) | As above, for one query written with another layout. Recorded by the `prove` report. | As above. |
| Backend texts such as `SQLSOLVER_ASSUMPTIONS` and `Z3_ASSUMPTION_*` | Encoding choices, see below. | Per backend. |

**No error note does not mean total evaluation.** Every native proof appends
`ERRORS_ASSUMPTION`, so on the native paths its absence marks a result that is
not a plain native proof. The public adapter leaves `assumptions` empty on a
conditional proof and lists the note under `conditional_assumptions`. A Z3 result
lists its own overflow text (only when it encoded `INT64` arithmetic) and
never `ERRORS_ASSUMPTION`. A hand-built or translated result may list
nothing. Read each of these as an unrecorded error surface. Nothing in the evaluation order or error behavior was proved
total unless the producing backend says what it checked.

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

### Boundaries that differ by backend

The three engines check different parts of the observation. A proof from one
says nothing about a boundary only another checks. Read at `e9cc5cc`.

| Boundary | Native prover | Z3 (`z3.rs`) | SQLSolver (`sqlsolver.rs`) |
| --- | --- | --- | --- |
| Output names and arity | Both compared only when neither side has a star or pipe. Names (lower-cased) only when every output on both sides is named, so one unnamed output skips the check. Differing implicit column labels need resolvable columns. Explicit aliases still count. Exact case is not certified. | Always compares arity and output names, with two unnamed outputs matching and a named against an unnamed one refused. A difference is a refusal (`Unknown`), not a refutation. | The adapter compares neither and has no `compare_names` or `ignore_row_order` input. Treat an `EQ` as silent on names and order. |
| Types | Not compared outside closed queries. Declared types guard join keys, exact arithmetic and some reductions. | Only schema types `INT64`, `BOOL` and `STRING` are encoded. Other or undeclared columns are opaque (selected and tested for NULL only). Mixed operand types and differing output types are refused. | Schema types map to Calcite types, with `FLOAT64` to `DOUBLE`, `NUMERIC` and `BIGNUMERIC` both to `DECIMAL(38, 9)`, `DATETIME` and `TIMESTAMP` both to `TIMESTAMP`, and `STRING` to `VARCHAR(1024)`. Untyped columns become `INT`. Output types are not compared by the adapter. |
| Errors | `ERRORS_ASSUMPTION`. Evaluation order and failures are not modeled. | `INT64` `+ - *` and unary `-` overflow is modeled (same overflow rows, same values elsewhere). Division, casts and other functions are refused. Its own text, not `ERRORS_ASSUMPTION`. Where evaluation order is uncertain the arithmetic must be proved unable to overflow. | The same `ERRORS_ASSUMPTION` text, plus `column types come from the schema; columns without a type are treated as INT`. `/` and `SAFE_CAST` are refused. A failing `CAST` is not modeled. |
| FLOAT64 and float reductions | The structural prover can match FLOAT64 `SUM` and `AVG` under `FLOAT_AGGREGATION_ASSUMPTION`. It preserves input ordering and set-operation trees for potentially inexact reductions. Splitting a float sum across branches or changing an ordered input remains `Unknown`. Type resolution covers direct columns and simple projections. General expression types, variance and arbitrary CTE lineage remain unchecked. | FLOAT literals are refused and FLOAT64 columns are opaque. No float arithmetic or reduction is encoded. | The shared input check blocks guarded reductions. Other `DOUBLE` expressions use the external solver's model. |
| Witness | A bounded search replays a database on `kumosql-eval`, and both queries must run. The evaluator has no collation and returns a selected conditional branch without an implicit cast (#136). A witness is therefore about the constructs it models, not a warehouse run. | A `sat` model appears in diagnostics only. It is not replayed, so the result stays `Unknown`. | `NEQ` carries no counterexample and is `Unknown`. |

Containment (`check_containment`) is a separate API with these boundaries.

* It has no timeout option and no `timed_out` or `conditions` field. A
  limit set with `deadline::each_attempt` (the `--timeout-seconds` of
  `kumosql query-containment`) applies, and the reason of a check that it cut
  short starts with `timed out: `. It
  ignores output names and, like the native prover, does not compare output
  types. Its `assumptions` list only what the path recorded.
* Since #139 the `stronger filter over the same rows` method declines a root
  `LIMIT`, `OFFSET` or pipe `LIMIT` on either side, a query with a blocking
  nondeterministic call (per-row volatile, approximate aggregate,
  `TABLESAMPLE`, `LIMIT` without `ORDER BY`) and a stronger `WHERE` or
  `HAVING` under a window, including one only in `QUALIFY`. It lists the tie,
  routine, stable-call and judged-limit assumptions that equality would list.
  It always lists the NaN note, even when the proof does not use it. At
  `f847b81` and earlier the limit and volatile guards and the NaN note were
  absent, as #139 reproduced offline. Treat a `Contained` from that method on
  an older build as unresolved when a `LIMIT`, `OFFSET` or volatile call
  appears.
* NaN is disclosed, not modeled: the predicate solver still orders FLOAT64
  totally. A volatile call only in the narrow query is refused, which costs
  proofs. Broader filter containment, overlap and coverage stay open (#109).
* `Contained` is for the specified direction and semantics only. Two
  containments in opposite directions give bag equality only as stated under
  Containment above.

## Admission in Rust

`kumosql_prover::admission` encodes the decision table above once (#302).
`assess(left, right, &result, &options)` returns a `ProofAssessment`. It holds
one `ProofOutcome` (`unconditional`, `scoped`, `conditional`,
`witnessed_difference`, `unresolved`), the `Observation` compared (bag or
sequence, names or positions), every consumed `Premise` with its
`PremiseKind` and `Discharge`, the `missing` conditions of a conditional
proof and, when unresolved, an `UnresolvedCause` (`unsupported`,
`timed_out`, `inconclusive`). `decide(&assessment, &policy)` and
`EquivalenceResult::admission` return one `Admission`: `permitted` plus
machine-readable `AdmissionReason`s.

* A checked witness takes precedence. Conditions found next to it are not
  reported as missing obligations of the original question.
* Premises are recognized by identity with the public constants and with the
  fact texts the supplied schema can produce. A text that is not recognized
  is an external premise. Nothing is parsed out of prose.
* Discharges are structural and hold for every database:
  * Two queries that parse to the same tree once grouping parentheses are
    removed preserve the computation, including its possible tie choices.
    Unrecognized premises still block admission.
  * `ERRORS_ASSUMPTION` and the closed-evaluation note are discharged only
    when no operation of either query can raise an SQL error (column reads,
    literals, comparisons, logical connectives, `IS`, `IN`, `EXISTS`, `CASE`,
    `COUNT`, `COUNTIF`, `MIN`, `MAX`, `COALESCE`, `IFNULL`, `IF`,
    `LOGICAL_AND`, `LOGICAL_OR`, literal `LIMIT`). Otherwise the proof is
    scoped to successful runs.
  * `NAN_ASSUMPTION` is discharged only when every table both queries read
    is declared with a complete column list of known types other than
    FLOAT64 and no expression can produce a FLOAT64.
  * A recognized `DECLARED_FACTS_NOTE` is discharged when no declared key,
    foreign key, NOT NULL or no-NaN fact is consumed (declared types alone
    add the note). Without a schema the note stays unrecognized and external.
* Declared types and column lists are bound inputs. Declared keys, foreign
  keys, NOT NULL and no-NaN columns stay external premises.
* A result that depends on how ties are broken is refused, judged from the
  declared types (or also from declared keys when they are authorized).
* `EquivalenceResult::conditional_assumptions` keeps what a conditional proof
  rests on besides its conditions. `EquivalenceResult::unsupported` marks an
  unknown caused by unsupported or unreadable input.

`AdmissionPolicy::default()` requires a proof that compares output names.
The observation records bag or sequence semantics from the proof options.
A bag proof cannot authorize a change to the final `ORDER BY` clause.
It does not certify an independently inferred output schema. Callers needing
exact output types must check them separately and request sequence comparison
when order matters. `authorized_facts` admits the declared facts of
the supplied schema for this operation. `accept_error_scope` admits the
successful-results scope. Neither admits an unrecognized premise, a missing
condition, a positional (`compare_names = false`) proof or a witness. A
planner check, a passing sample or a solver suggestion never discharges a
premise.

### Assumption categories and the admission policy

`kumosql_prover::assumptions` reads an assessment without changing `assess` or
`decide`. `assess_assumptions(left, right, &result, &options)` returns an
`AssumptionReport`: the unchanged `ProofAssessment`, the error-preservation
verdict (below) and the typed assumptions. Every premise belongs to one
`AssumptionCategory`, and `Assumption` (`AssumptionReport::assumptions()`,
JSON `assumption_details`) gives it a `category`, a stable `code`, a
`subject` (table, column or function, or null), the verbatim `text`, and a
`status` (`input`, `proved`, `scope` or `external`; a proved assumption also
has `by`). The free-text `assumptions` lists stay as they were.

| Category | What it covers | Codes |
| --- | --- | --- |
| `universal` | Only inputs on which both queries succeed are compared; runtime errors are not modeled | `runtime_errors`, `closed_evaluation` |
| `execution` | How BigQuery runs the queries | `deterministic_routines`, `same_tie_breaking`, `float_aggregation_order`, `exact_arithmetic`, `stable_query`, `sqlx_literal_refs` |
| `data` | What the data and declarations say | `declared_columns`, `star_columns`, `declared_type`, `exact_numeric_type`, `not_null`, `not_nan`, `unique_key`, `foreign_key`, `declared_fact`, `declared_facts`, `no_nan`, `using_column_types`, `qualified_name_resolution`, `contract_declaration`, `join_one_unique`, `one_hot_exclusive`, `pivot_non_null` |
| `user` | A text the prover does not recognize (`unclassified`), or a replacement synthesized but not proved (`unverified_derivation`) | `unclassified`, `unverified_derivation` |

`AssumptionPolicy` admits by category and is a plain typed value, so a
configuration file can supply it later:

```rust
// admit: [universal, execution]; data: require_check_sql
let policy = AssumptionPolicy::parse("universal,execution", Some("require_check_sql"))?;
let report = assess_assumptions(left, right, &result, &options);
let decision = report.decide(&policy); // decision.admission, decision.rules
```

* `admit` (`CategorySet`) lists categories accepted wholesale. The default is
  none, which is the strict behavior of `AdmissionPolicy::default()`. `user`
  admits premises the prover cannot classify and is rarely right.
* `data` (`DataRule`) decides data assumptions when `admit.data` is off:
  `refuse` (default), `authorize`, or `require_check_sql`. KumoSQL never runs a
  check, so `require_check_sql` refuses (code `refused`, rule
  `data.require_check_sql`) and the caller runs the generated check SQL (the
  `conditions` of a conditional proof carry it) and decides again with
  `authorize` once it passes. `admit data` equals `data: authorize`.
* `AssumptionReport::decide` marks the premises the policy admits as discharged in
  a copy of the assessment and runs the unchanged `decide` on it, so nothing
  that `decide` refuses for another reason (a witness, a missing condition,
  positions without names) is ever admitted.
* `PolicyDecision::rules` names what admitted or refused: `proof.unconditional`,
  `policy.premises_admitted`, `admit.universal`, `admit.execution`,
  `admit.user`, `data.authorize`, `data.refuse`, `data.require_check_sql`,
  `proof.witness`, `proof.conditional`, `proof.unsupported`,
  `proof.timed_out`, `proof.inconclusive`, `scope.limited`,
  `premise.external`, `check.refused`. JSON output carries them as
  `admission_rules`.

### Check SQL for data assumptions

`prove` writes `assumption_sql` next to `assumption_details`: one entry per `data`
assumption (and per `execution` assumption), linked to it by `code`, `subject`
and `text`. An entry carries either `sql` (one read-only query, with `expect`
saying what it returns when the assumption holds) or an `explanation` that says
why no query can state it. Every statement passes `validate_readonly_query`.
KumoSQL never runs it: run it yourself, and rerun with `--admit data` or
`--data authorize` once it passes. The field is absent when the proof rests on
neither category.

| code | statement | holds when |
| --- | --- | --- |
| `declared_columns` | `INFORMATION_SCHEMA.COLUMNS` of the table's dataset against the declared list: rows `missing` and `undeclared` | no rows |
| `declared_type`, `exact_numeric_type` | `INFORMATION_SCHEMA.COLUMNS`: the column exists with another type | no rows |
| `unique_key` | key groups with more than one row | `violations` is 0 |
| `not_null` | rows where the column is `NULL` | `violations` is 0 |
| `not_nan` | rows where the column is `NaN` | `violations` is 0 |
| `foreign_key` | rows with a non-`NULL` key and no parent row (anti-join) | `violations` is 0 |
| `contract_declaration` | as `unique_key`, `not_null` or `foreign_key`, built from the parts of the contract fact | `violations` is 0 |
| `star_columns` | explained | not checkable |

* `star_columns` states that both queries see one column list for a table whose
  columns nobody declared. That is a property of how two reads relate, not of
  the table, so no query over one table can check it. Declare the columns (a
  schema entry) to turn it into a `declared_columns` check. Run the
  reconciliation at one snapshot (`--as-of`) so both sides read the same list.
* Every other `data` code (`declared_fact` for shapes such as a scoped key,
  `declared_facts`, `no_nan`, name resolution, parity assumptions) gets an
  explanation with its reason, never a silent skip, and a test lists every
  data code. A `contract_declaration` whose fact is not a key, NOT NULL or
  inclusion is explained the same way; those that are get a subject.
* A table with no dataset (`orders` alone) has no `INFORMATION_SCHEMA` view to
  read, so its column checks are explained.
* `--as-of <TIMESTAMP|auto|@as_of>` (the same option and the same `SnapshotPin`
  as `reconcile-sql`) adds `FOR SYSTEM_TIME AS OF` to every base-table read of
  the statements, so a check and the reconciliation it supports see one
  snapshot; `pinned` says whether the statement carries it. `INFORMATION_SCHEMA`
  views are not covered by time travel: those statements stay `pinned: false`
  with a `pin_note`. A snapshot that cannot be applied turns the entry into an
  explanation.
* Statements hold identifiers from the assumption and the declared schema, never
  data values. A name with a backtick, quote, backslash or control character
  (including a line break) is refused with an explanation rather than escaped.
* `query-containment` and `semantic-parity` list `assumption_details` but do not
  carry `assumption_sql` in this version: the column lists and contract facts
  the checks need are only at hand where `prove` assembles them.

### Error preservation

The runtime-error caveat is dropped, with no policy needed, when both queries
fail on exactly the same inputs: they evaluate the same potentially failing
expressions over the same rows (`AssumptionReport::error_preservation`, JSON
`error_preservation`). The analysis (`kumosql_prover::error_preservation`) is
structural and conservative:

* CTEs are inlined, plain pass-through derived tables are merged, and table
  qualifiers become positions, so renaming a CTE or an alias changes nothing,
  and moving an expression into a CTE keeps it in the same scope.
* A *failing site* is any expression node outside the list that cannot raise
  an error (arithmetic, `CAST`, `LIKE`, a scalar subquery, any function but
  `COUNT`/`MIN`/`MAX`/`COALESCE`/`IFNULL`/`IF`/...). Its identity is its
  normalized operands plus its scope: the `FROM` (join conditions and derived
  tables included), `WHERE`, `GROUP BY`, `HAVING`, `QUALIFY`, windows,
  `DISTINCT`, `ORDER BY` and `LIMIT` of the `SELECT` that evaluates it.
* The caveat is dropped only when both queries have the same multiset of
  sites. A filter moved past a division or a cast moved from `WHERE` into a
  join condition changes a scope; an expression computed on one side only
  changes the count. In those cases the caveat stays and `error_preservation.reason`
  says why (for example "a division is evaluated over different rows on the two
  sides").
* Anything not understood (recursive CTEs, pipe syntax, pivots, table functions,
  a scalar subquery that can itself fail, `ORDER BY` or `LIMIT` expressions that
  can fail) keeps the caveat. Operands compare as normalized syntax, so `a + b`
  and `b + a` are different sites. When the caveat is dropped it no longer
  appears in the JSON `assumptions` and `assumption_details`.

The native filter alignment no longer lists `NAN_ASSUMPTION` for filters the
three-valued predicate solver decides: it models NaN as unordered. Only pairs
proved through row conditions still record it.

### Compatibility

`VerificationStatus::Proven` is now reported only when the rewrite gate also
admits the change, so `Verification::trusted`, `RewriteResult::success` and
`PipelineResult::success` keep meaning "may be applied automatically". A
proof the gate refuses is labelled `unproven`. Its `equivalence_proof` check
lists each statement's outcome, premises and decision under `proofs`, and
`Verification::admission` (JSON `admission`) gives the reasons. Unchanged
text stays `unchanged` and is admitted without a proof. A `Verification`
built by hand with `Verification::new` is admitted only when it is
`unchanged`; a caller with its own verifier attaches its decision with
`Verification::with_admission`. `verify_rewrite_admitting`,
`query_optimizer::prove_admitted`, `search_deletions_admitting` and
`OptimizeOptions::admission` take an explicit policy. The defaults are
strict, so a rewrite or optimization that relied on declared keys or NOT NULL
columns, on operations that can fail, or on the NaN disclosure now returns
unproven or no rewrite until the caller authorizes it.
`EquivalenceResult::proven()` and the status are unchanged: they describe
the proof, never permission. The public adapter now moves the assumptions of
a conditional SMT proof into `conditional_assumptions` instead of dropping
them, and `assumptions` stays empty for it as before.

### Consumer audit

`no_new_consumer_reads_a_proof_status_without_the_decision`
in `crates/kumosql-rewrite/tests/proof_admission.rs` fails when production
code in these crates reads a proof status more often than audited here.

| Site | What it does | Status after #302 |
| --- | --- | --- |
| `kumosql-rewrite` `rewrite.rs` `verify_sql`, `verify_inner` | Rewrite gate for rules, pipelines, CLI `rewrite`, MCP `clean` | Every changed statement is assessed and decided. `proven` requires a permitted admission. Choosing the congruence fallback, or reporting that assuming alike tie-breaking would prove a step, reads the status and accepts nothing |
| `rewrite.rs` `combine_steps` | Trusts a chain of trusted steps, else proves end to end | Chain admission is the conjunction of step admissions. The end-to-end fallback uses the same strict gate, so it cannot authorize what a step lost |
| `rewrite.rs` planner and `synthetic_check.rs` evidence | Relabel a verification | Can only demote. Neither creates an admission |
| `evidence_summary.rs` | Counts labels for a report | Reporting only |
| `query_optimizer.rs` `prove_reason`, `prove_chain`, deletions | Returns a rewritten query | Uses `EquivalenceResult::admission` under `OptimizeOptions::admission` |
| `kumosql-api` `sql.rs` rewrite, `kumosql-mcp` `clean.rs` | Return changed SQL only on `success()` | Inherit the gate |
| `kumosql-api` `proofs.rs`, `kumosql-mcp` `compare.rs` | Report comparison results | Expose `proof_outcome` and the default policy decision with reason codes. The Python CLI adapters share the same response fields |
| `kumosql-analysis` `malloy_serving.rs` | Report a prover status or level | Reporting only |
| `kumosql-rewrite` `rewrite/lean.rs` | Replay proof evidence | Uses the same default gate for changed SQL |
| `kumosql-analysis` `model_reuse.rs`, `shared_logic.rs` | Suggest reuse or replace a query | Require a permitted decision before offering rewritten SQL or marking a replacement ready |
| `kumosql-refactor` `refactor.rs`, `pipeline_equivalence.rs`, `shared_models.rs`, `consolidate.rs` | Check project edits, shared models and folds | Require admission for each affected observable model, including the lemmas and declared equivalences it uses |
| `table_minimizer.rs`, `project_reduction.rs` | Select and reverify a reduction | Require `ProtectedProof::holds()` and preserve the same policy on re-verification |
| `materialization.rs`, `advisor.rs` | Select materializations and count savings | Require `Evidence::admitted()`. Neither matching schedules nor past build times establish freshness |
| `kumosql-prover` `containment.rs` | Directional containment | `ContainmentResult::decision` checks the observation and premises under a [containment policy](containment-admission.md). The CLI reports the decision. `contained()` alone grants no permission |

See [project proof admission](project-proof-admission.md) for the decision fields,
consumer-specific checks and compatibility notes.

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

## Reconciliation SQL

`kumosql_prover::build_reconcile_sql` writes read-only BigQuery SQL that compares the results of two
queries on real data. It is a library function: it returns text, runs nothing, and the caller
decides whether to run it. It is evidence about one snapshot of the data, never a proof.
`ReconcileOptions::default()` returns exactly what `build_bag_verifier_sql` returns, byte for byte.
Every generated query passes `validate_readonly_query` (one `SELECT`, no DML, at most 20,000
characters); one that would be longer is refused with a typed error.

| Option | Effect |
| --- | --- |
| `snapshot` (`SnapshotPin`) | Adds `FOR SYSTEM_TIME AS OF <expr>` to every base-table read of both queries. `<expr>` is a validated `TIMESTAMP '...'` literal, `CURRENT_TIMESTAMP()` (`auto`: BigQuery returns one value for every call in a statement) or the query parameter `@as_of` that the caller binds. Scripts (`DECLARE`) are not allowed by `validate_readonly_query`, so a declared variable is not used. A read that already has its own `FOR SYSTEM_TIME` keeps it; CTE references, `INFORMATION_SCHEMA` views and wildcard tables are not pinned (counted in the header); table functions are not pinned. An implicit array path such as `FROM t, t.items` is refused (write `UNNEST`). BigQuery limits time travel to the retention window (7 days by default). The pin is a separate type so other generators can reuse it. |
| `key` | One row per key on each side joined `FULL OUTER JOIN`; one summary row counts keys per class: `match` (counted as `matched`), `value_differs`, `missing_right` (left only), `missing_left` (right only), `duplicate_key`, `null_key_left`, `null_key_right`. Also `column_differences` (keys that differ in each column) and `sample_keys` (up to `sample_limit` differing keys with their differing columns; `0` selects no key value). |
| `tolerance` | Absolute `ABS(a - b) <= t` or relative `ABS(a - b) <= t * GREATEST(ABS(a), ABS(b))`, for columns known to be `FLOAT64` or `NUMERIC`/`BIGNUMERIC` through `column_types` (for instance `with_schema_types(&schema, "shop.orders")`). Other columns, including `INT64`, are exact. A column of unknown type is compared exactly and named in the header. The header states the tolerance and the columns it applies to. |

Keyed comparison rules:

* A **NULL key never matches** (the join is on `=`): such rows are their own classes and are not
  compared.
* A key that **repeats on a side** is `duplicate_key`; its presence and values are not compared,
  because a key comparison is only meaningful for unique keys. The summary also counts
  `duplicate_keys_left` and `duplicate_keys_right`.
* Columns compare with `IS DISTINCT FROM` (two NULLs agree, a NULL and a value differ). Known
  `ARRAY`/`STRUCT`/`JSON`/`GEOGRAPHY` columns compare as `TO_JSON_STRING`.
* `FLOAT64`: equal values agree (so equal infinities), `NaN` agrees only with `NaN`, and an
  infinity or `NaN` never agrees through a tolerance.
* Key columns must be output columns of both queries (a typed error names the side and column).
  Columns present on one side only are listed in the header and not compared. A `SELECT *` side
  needs `columns`.
* A tolerance without a key is refused.

### Where the options are exposed

* `semantic-parity` (`--as-of`, `--key`, `--float-tolerance`): when `--key` or `--float-tolerance`
  is given, `reconciliation_sql` comes from `build_reconcile_sql` over the projected legacy query
  and the inlined candidate, with column types taken from `--schema` (a column name whose
  declared type differs between tables is treated as unknown). With only `--as-of`, the existing
  reconciliation SQL, with its row counts, is kept and its reads are pinned. Options that cannot
  be applied (a key that is not an output column, a bad timestamp) add an `unknown` entry and
  leave `reconciliation_sql` empty rather than falling back silently.
* `reconcile-sql` already has a key, per-column tolerances and its own NaN handling, built from
  the schema and with known-difference rules, so it was not rebuilt on this module. It takes
  `--as-of`, which uses the same `SnapshotPin`. `--float-tolerance` there keeps its existing
  numeric meaning.
