# SQL and SQLX proofs and Rust replay

See the [repository inventory](../../proof-coverage/README.md) for production
entry points, evidence categories and [remaining obligations](../../proof-coverage/PROGRESS.md).

Run from a Git checkout with Lean 4.24.0 on PATH, Python 3.10 or later,
and the workspace Rust toolchain.

```sh
python3 -ISB experiments/check_lean.py
```

The [runner](../../check_lean.py) compiles every Lean file under
`experiments/` with warnings as errors. It regenerates the Darwin module
through the existing pinned experiment and isolates the two different
modules named Replay. It checks printed axiom reports against
`propext`, `Classical.choice` and `Quot.sound`, and rejects source occurrences
of `sorry`, `admit`, `axiom` and `native_decide`. These checks complement Lean's
kernel. They do not audit every dependency of every declaration or run
every experiment's separate discovery and mutation suite.

The runner writes generated Lean and compiled modules to a temporary
directory. Cargo uses its normal build directory and dependency cache,
and may fetch locked packages. The Rust integration test reads tracked
SQL and SQLX files from the checkout. The replay uses synthetic tables
in memory and emits counts, flags, offsets, synthetic names and results,
and Boolean proof data. The local predicate prover runs in its own test. Evaluation
uses no warehouse, network transport, JavaScript runtime or external solver.
Lean is a development dependency only.

## What the theorems establish

| Module | Result for arbitrary inputs | Rust boundary |
| --- | --- | --- |
| [Front](Front.lean) | Accepted section sequences cover the declared length exactly. A successful stabilized SQLX formatting call is idempotent. Read-only acceptance requires one classified query within budget. Changing a placeholder's multiplicity requires rewrite mode and a literal table outside a synthetic clause. | [SQLX](../../../crates/kumosql-sql/src/sqlx.rs), [formatting](../../../crates/kumosql-sql/src/formatting.rs), [validation](../../../crates/kumosql-sql/src/validation.rs). The scanner, statement classification, regex counts and formatting pass are inputs. |
| [Offsets](Offsets.lean) | For ordered edits with a positive sentinel end within each replacement, original coordinates are monotone and bounded. Unchanged gaps and the tail map exactly. Synthetic prefixes and suffixes have zero source width. | [Parser](../../../crates/kumosql-sql/src/parser/sqlx_input.rs) uses the sentinel end. The diagnostic map uses the replacement end. The model uses relative byte lengths and natural numbers. UTF-8 boundaries and construction of the edit list remain Rust obligations. |
| [Binding](Binding.lean) | Exactly one nontrivial SQL body and at most one config survive collection. Pairing requires ordered token agreement and resolved paths for every call. With unique keys, all keys are consumed exactly when every key has an eligible occurrence. Equal CTE read counts exclude capture if existing CTE reads stay local. | [SQLX evaluator](../../../crates/kumosql-eval/src/sqlx.rs) provides triviality, literal resolution, table positions and CTE classification. The model starts after the plain SQL fast path. |
| [Bags](Bags.lean) | Exact per-key multiplicities of UNION ALL, UNION DISTINCT, INTERSECT DISTINCT and EXCEPT DISTINCT. Intersection and difference partition left support. LIMIT and OFFSET respect projection after ordering. UNNEST recovers values and zero-based offsets. | [Engine](../../../crates/kumosql-eval/src/engine.rs) supplies aligned, coerced grouping keys and sorted input. Equality on keys represents grouping, including the NULL class. |
| [Aggregates](Aggregates.lean) | COUNT and COUNTIF partition rows. INT64 SUM uses all nonempty prefixes of the non-NULL values. A final overflow is a runtime error. An intermediate overflow with a representable total is unsupported. Empty and all-NULL inputs yield NULL. | [Aggregates](../../../crates/kumosql-eval/src/aggregates.rs) supplies evaluated values after any DISTINCT step. The model uses mathematical integers for accumulation. |
| [InvoiceTotals](InvoiceTotals.lean) | Over exact integer amounts, a zero-row reconciliation result with tolerance zero holds exactly when grain, coverage, NULL and per-invoice equality premises hold, and it preserves the grand total. A positive tolerance passes unequal totals and lets `n` invoices drift `n` tolerances apart. Rounding lines to cents before the check loses a cent that a one-cent tolerance hides. The reading returned by Rust is exact exactly for tolerance zero and exact types. | [Reconciliation](../../../crates/kumosql-checks/src/reconciliation.rs). The generated SQL, BigQuery numeric types and key equality are inputs. Rust tests compare the SQL with the premises on small instances only. |
| [PeriodOverlap](PeriodOverlap.lean) | Under Kleene logic and integer bounds, the self-join counts each well-formed version once plus each overlapping unordered pair twice, so an entity is reported exactly with its positive number of overlapping half-open pairs. Malformed rows are grouped by status. The report is empty exactly when all rows are well formed and no two versions of an entity share an instant. | [Periods](../../../crates/kumosql-checks/src/periods.rs). The emitted SQL text, BigQuery evaluation and incomparable values are outside the model. |
| [RelationalChecks](RelationalChecks.lean) | Over projected key tuples, each child joins at most one parent group. Join-match counts and reasons equal the reference evaluation, per row and grouped. Disjoint keys report each shared in-scope tuple once with both multiplicities. NULL keys never match under SQL `=`. | [Relational checks](../../../crates/kumosql-checks/src/relational.rs). Scope predicates, column projection, emitted SQL and type coercion are inputs. |
| [ContractWithdrawal](ContractWithdrawal.lean) | Comparison refuses exactly when validation does, and validation sees only names and sizes. A changed pair finished in both runs with no other fact moving and a rising verdict, and a gained proof cites the contract unless untraceable. Report lines depend only on redacted fields. | [Withdrawal](../../../crates/kumosql-contracts/src/withdrawal.rs). The prover, bridge, premise attribution and verdict monotonicity are inputs. |
| [FacadeQuery](FacadeQuery.lean) | Every analysis sees the query's source and creation context, and caching never changes a result. Formatting keeps SQLX blocks, restores the single SQL body and refuses computed interpolations. Optimization publishes a change only when the pipeline's verification admits it. | [Query facade](../../../crates/kumosql/src/query.rs). Splitting, masking, parsing, formatting, restoration and rewriting are abstract engines. |
| [SqlxConvert](SqlxConvert.lean) | Conversion is atomic and emits one file per action in order. Inserted refs name an available or earlier target and erase to the original query. Generated names avoid declared models and each other, so output identities are unique. | [To SQLX](../../../crates/kumosql-pipeline/src/to_sqlx/mod.rs). Decoding, statement classification, table positions and rendering are inputs. |
| [SqlxMetadata](SqlxMetadata.lean) | Piecewise restoration of a masked or requoted body yields the original when sentinels are unambiguous. Every diagnostic field is restored alike. Token restoration drops zero-width tokens with their roles and respells the rest from source. A sentinel collision conflates text. | [SQLX input](../../../crates/kumosql-prover/src/sqlx.rs), [parser tokens](../../../crates/kumosql-sql/src/parser/sqlx_input.rs). Piecewise action of string replacement is a premise. |
| [SqlfluffFix](SqlfluffFix.lean) | Splicing refuses overlap and applies sorted edits back to front. The rule loop keeps the query parseable and reports codes only for parts whose restored text changed. An unused LEFT JOIN on a unique key keeps left multiplicity. Flipping a comparison preserves three-valued results. | [Fixes](../../../crates/kumosql-rewrite/src/fix/mod.rs). Parsing, scopes, candidate texts and SQLX restoration are inputs. Schemas and unique keys are premises. |

### Nullable comparisons and NaN evidence

[OrderedComparison](OrderedComparison.lean) represents a value after
coercion as NULL, NaN or an integer order key. The binary64 mapping
uses magnitude bits, reversing the order for negative values and giving
both signed zeros the same key. Lean proves that the NaN classification
corresponds to an all-ones exponent and nonzero fraction. It proves the
grouping rule, operand reversal, and the exact exception to replacing
NOT of a comparison with its opposite. An ordered comparison loses a
row precisely when neither operand is NULL and at least one is NaN.
The row-count theorem counts each occurrence. Equality, inequality and
IS [NOT] DISTINCT FROM have no such exception.

[OrderedFormula](OrderedFormula.lean) checks the TRUE and FALSE formulas
from the [predicate solver](../../../crates/kumosql-prover/src/logic.rs).
Eleven classes exhaust pairs of values. A successful certificate proves
the two formulas encode the SQL result for every pair under the indicated
interpretation of NULL, NaN and directed comparison atoms.

[OrderedEvidence](OrderedEvidence.lean) proves when the comparison rule
works for independently varying operands. A known NaN-free domain or
a declared premise suffices for that operand. A declaration on the input
of a computation does not constrain its result. Lean proves which
declarations must be disclosed, which additional column facts suffice
and when a zero violation count establishes the needed premise on every
row. The filter theorem preserves order and duplicates.

[ProofAdmission](ProofAdmission.lean) checks the
[automatic decision](../../../crates/kumosql-prover/src/admission.rs)
given a classified assessment. It proves the exact requirements on
outcome, names, order, determinism, missing conditions and every premise.
The default policy accepts only inputs and discharged premises. Authorizing
declared facts cannot fill a missing condition. For the isolated comparison
rule an authorized flip is valid using just the authorized declarations.

These proofs start with comparable values, stable evaluations and
resolved operand classes. They leave parsing, coercion, floating-point
arithmetic, schema resolution, general solver search and propagation
through arbitrary query contexts outside the theorem.

### Character and byte conversions

[HexSQL](HexSQL.lean) proves byte round trips, odd-length zero padding,
decoded length and the exact rejection condition for hexadecimal input.
[Base64SQL](Base64SQL.lean) proves that successful decoding is equivalent
to the input being the canonical padded encoding of the returned octets.
It derives the encoding length and the two spare-bit tests for padded
final groups. Invalid hex raises a runtime error. Noncanonical Base64
is unsupported and remains unsupported under SAFE.

[Utf8SQL](Utf8SQL.lean) proves that encoding a scalar list gives the
byte count in [TextSize](TextSize.lean), that decoding recovers the
scalars and that a strict cast accepts precisely their exact encodings.
The model of `SAFE_CONVERT_BYTES_TO_STRING` replaces a single bad byte
with U+FFFD. It refuses an unfinished sequence after consuming two or
more bytes of a scalar. [CodePoints](CodePoints.lean) proves that a
NULL array element takes priority over conversion errors anywhere in
the array. Otherwise the first invalid code determines the failure.
[CodecReplay](CodecReplay.lean) connects these models. Octets round trip
through code point arrays, while Unicode scalar lists round trip through
those arrays precisely when they contain no zero.

These are proofs of list models over typed values. The Rust UTF-8
validator, hex and Base64 crates, argument coercion, error routing
and SQLX binding remain implementation dependencies. The replay checks
finite observations of those dependencies.

### STRING and BYTES operations

The [text evaluator](../../../crates/kumosql-eval/src/functions/string.rs)
indexes STRING by Unicode scalar and BYTES by octet. [TextSlice](TextSlice.lean)
proves the offset rules for positive, zero and negative positions and
the index and length of each substring. Saturating the end position
before clipping to a representable length preserves the cut. Lean relates
`LEFT` to a substring starting at one and `RIGHT` to a reversed prefix.

[TextSearch](TextSearch.lean) characterizes matching starts, their order
and the first hit. Forward `INSTR` can count overlapping occurrences.
For negative positions the evaluator considers two bounds on the last
start and two distances between matches. Lean proves the distance
constraint, that a one-unit step keeps all eligible starts, and that
the four answers must agree for a value to be returned. For single-unit
patterns this gives exactly the reversed list of eligible matches.

[TextSplit](TextSplit.lean) proves that joining the fields with the
original delimiter recovers the input, including for empty text or an
empty delimiter. With a nonempty delimiter, joining with another value
implements non-overlapping `REPLACE`. The proof also gives the change
in length from the field count and relates suffix checks to prefixes
of the reversed inputs.

[TextSize](TextSize.lean) proves the unit and encoded lengths of repeated
text, byte counts under reversal and concatenation, cyclic padding and
truncation. Successful padding has the requested length and at most
1,000,000 bytes. Requests above 1,048,576 units fail at runtime. Saturating
counts and products at a machine maximum above those thresholds preserves
the decision. These models begin with typed and evaluated inputs. They
assume valid Unicode scalars or octets and leave UTF-8 decoding, regex
matching, allocation and SQLX expansion outside the proofs.

### Array operations

[ArrayAccess](ArrayAccess.lean) proves that checked subtraction and
conversion to a machine index agree with mathematical indexing for
representable arrays. It characterizes out-of-bounds failures, SAFE
reads, the correspondence between ordinals and offsets, and the indices
of reversed, concatenated and sliced arrays. Slice endpoints are inclusive
and negative positions count from the end. A NULL element can be read
inside an expression but causes a runtime failure when the evaluator
writes the whole array to the result.

[ArrayRange](ArrayRange.lean) proves the exact stopping test in both
directions for INT64 and scaled NUMERIC inputs to `GENERATE_ARRAY`.
Even when the signed difference overflows, the unsigned distance fits
in 128 bits. Each addition stays within the endpoint bounds, and the
loop produces the same list as indexing by the mathematical progression.
Lean also characterizes the 16,000-element limit and proves that rounding
a rational endpoint down for positive steps or up for negative steps
preserves the stopping test for integral starts and steps.

[ArrayPredicates](ArrayPredicates.lean) proves that counting distinct
grouping keys detects duplicates. It relates value membership to the
TRUE rows of `IN`, characterizes ANY and ALL, and proves that a lambda
scan stops at the first TRUE or failure. [ArrayText](ArrayText.lean)
proves which fields remain when the NULL replacement is supplied or
omitted, how joins compose and how many bytes the separators contribute.

These theorems assume evaluated and coerced inputs or lambda results.
They take grouping keys, comparison ranks, byte encodings and exact
rational representations of supported floats as inputs. Rust hashing,
floating-point conversion, SQLX expansion and compiler dispatch are
outside these proofs.

### SAFE calls and casts

[SafeBoundary](SafeBoundary.lean) models strict functions that evaluate
arguments in order, stopping at the first failure. Even if an earlier
argument is NULL, a later failure still propagates. Given the arguments
and the result the operation would produce, Lean proves exactly when
the SAFE prefix changes the result. A runtime failure in the operation
becomes NULL. Argument failures, unsupported results and analysis errors
retain their kind. SAFE_CAST applies the same rule to a conversion after
successful argument evaluation.

The [error encoding](../../../crates/kumosql-eval/src/error.rs) doubles
a leading NUL in a new runtime message. A [guard](../../../crates/kumosql-eval/src/functions/mod.rs)
adds a distinct prefix for each SAFE call whose argument raised the error.
Lean proves that encoding any byte list at any depth is reversible, that
each encoded message identifies one depth and payload, and that nested
wrappers consume exactly their own prefixes. A deferred aggregate keeps
the original encoding until the error is read. Decoding occurs once when
returning the error or converting it to another kind.

These results concern the strict evaluation path and error boundaries.
They assume the argument outcomes, their order, the operation result and
the placement of the guards. Individual function arithmetic, signature
selection and the compiler's choice of casts are separate questions.

### Conditional expressions

[ConditionalEval](ConditionalEval.lean) models the branch selection in
[expr.rs](../../../crates/kumosql-eval/src/expr.rs) and the conditional
functions in [misc.rs](../../../crates/kumosql-eval/src/functions/misc.rs).
It proves which prefixes a searched CASE skips, what happens at the first
TRUE or failing condition, and how COALESCE and IFNULL choose a result.
A NULL condition skips a branch. A selected NULL result ends the search.

The model separates SQL NULL, runtime errors, unsupported evaluation and
analysis errors. It characterizes exactly when IFERROR changes a result,
how it composes with ISERROR, and how it differs from a NULL fallback.
For stable operands, replacing NULLIF(x, y) by a simple CASE comparing x
with y changes the modeled outcome exactly when x is NULL and evaluating
y fails. The zero conversion laws use an equality test that recognizes
the zero class, allowing NaN and grouping both signs of zero.

[ConditionalFormula](ConditionalFormula.lean) proves that the TRUE and
FALSE formulas of [bool_cases](../../../crates/kumosql-prover/src/logic.rs)
select the same outcome as the evaluator for arbitrary lists of successful
nullable Boolean branches and COALESCE arguments. It also checks concrete
formula pairs exported by Rust. The proofs assume typed and coerced
subexpressions, with their outcomes supplied. They do not model evaluation
cost, nondeterministic effects, error messages or the compiler's choice of
a common type. Static analysis still checks unreachable branches.

### Membership, struct equality and ranges

[SearchPredicates](SearchPredicates.lean) checks the three-valued
search loops in [expr.rs](../../../crates/kumosql-eval/src/expr.rs)
and [value.rs](../../../crates/kumosql-eval/src/value.rs).
For any list of comparison results, a match wins over UNKNOWN. A row
passes NOT IN exactly when every comparison is FALSE. The empty
subquery or array gives FALSE for IN even with a NULL left operand.
Struct equality folds field comparisons with AND, so a mismatched
field wins over UNKNOWN. The model assumes aligned, comparable fields.

For successful evaluation after coercion, BETWEEN is TRUE precisely
for three ordered values in inclusive range. Lean also characterizes
when negating the range differs from testing the two strict opposites.
The error model distinguishes an item failing at runtime from SQL NULL.
Given a successful left operand, a nonempty literal list can skip
later items after a match, or all items when the left operand is NULL.
An array or subquery must materialize all items first. These claims
concern the local evaluator. They assume type checking, item outcomes
and the iteration order supplied by Rust.

### Query containment

The [containment prover](../../../crates/kumosql-prover/src/containment.rs)
asks whether every row of the narrow query appears in the broad one.
Bag containment also requires at least as many copies in the broad result.

* [ContainmentCounts](ContainmentCounts.lean) proves that inspecting the
  keys of the narrow result suffices to find an excess. It covers the
  column-count guard, bag equality, sub-bag and subset comparisons, and
  set comparison by applying DISTINCT to the finished results. The key
  type represents the grouping classes, including NULL. The model takes
  key equality as input.
* [ContainmentFilter](ContainmentFilter.lean) proves that narrowing a
  filter by implication of its TRUE rows preserves a subsequence. The
  proof admits arbitrary deterministic grouping and window operations
  when both sides supply the same input to each such operation. It
  covers projection collisions and optional DISTINCT.
  [ContainmentStages](ContainmentStages.lean) applies the proof to
  nullable integer thresholds at WHERE, HAVING and QUALIFY. Counterexamples
  show why LIMIT can break narrowing and why moving DISTINCT before LIMIT
  can change the observed set.
* [ContainmentRules](ContainmentRules.lean) proves the directional
  INTERSECT and EXCEPT rules on the narrow side and the UNION rules
  on the broad side. It checks recursive certificates at any search depth
  over aligned, unwrapped set operations and threshold selections.
  DISTINCT on the narrow side of INTERSECT or EXCEPT lets a membership
  proof establish bag containment. A branch of UNION DISTINCT on the
  broad side suffices only for membership.
* [ContainmentReplay](ContainmentReplay.lean) checks single-source
  refutations on nullable integer rows. It proves the reported result
  counts agree with evaluation for **every** key, including keys absent
  from the input and output, and that the claimed containment fails.

These results assume successful evaluation, compatible column domains,
stable expressions, aligned sources and grouping keys. Rust parsing,
SQLX binding, query alignment, general predicate inference, numeric
coercion, row-key encoding and search completeness remain separate
obligations. A failed certificate alone gives no semantic verdict.

### Exact arithmetic in query equivalence

[ExactPolynomial](ExactPolynomial.lean) models the exact arithmetic option
of the [prover](../../../crates/kumosql-prover/src/exact.rs). It proves
expansion into sums of products, factor sorting, coefficient collection
and the zero-difference test over any commutative ring. The operations
are integer literals, opaque atoms, negation, addition, subtraction and
multiplication. Unary plus is the identity.

[ExactSupport](ExactSupport.lean) proves expansion retains every referenced
atom, including terms with coefficient zero. After zero coefficients are
dropped, one product with coefficient zero suffices to recover every
missing dependency. Its factors may be sorted or deduplicated in any
order preserving membership. [ExactArithmetic](ExactArithmetic.lean)
proves this transformation preserves strict NULL propagation, value and
maximum type rank (INT64, NUMERIC, BIGNUMERIC) for each row. It also
proves equal support is necessary for equivalence under arbitrary nullable
assignments. For example, replacing `a + b - b` with `a` loses the NULL
from `b` when only `b` is NULL. The certificate checker proves equivalence
of two expressions by testing both support and polynomial difference.
The projection theorem preserves row order and repetitions.

The model assumes stable atoms and exact arithmetic without rounding,
overflow or evaluation errors. It starts after parsing, classification
and atom identification. It uses unbounded integer coefficients and a
list representation. Rust's limits, classification, printed AST choices,
SQLX masking and prover dispatch remain outside the universal proof.

### SQL and SQLX rewrite verification

[ScriptSkeleton](ScriptSkeleton.lean) models the token pass in
[scripts.rs](../../../crates/kumosql-sql/src/scripts.rs). A token belongs
to the first rewriteable half-open span containing its start. Each run
of tokens belonging to the same span contributes one statement marker.
Replacing a nonempty run with any other nonempty run of that span
preserves the result. Equality of the resulting sequences implies equality
of all retained tokens in order. The public `script_skeleton` uppercases
words, which can hide a change from `CALL p()` to `CALL P()`. The
verifier uses `same_script_structure` to keep the spelling of words
outside rewriteable statements. This conservative comparison can also
refuse keyword case changes when the separate layout check did not pass.

[RewriteGate](RewriteGate.lean) models the checks in
[rewrite.rs](../../../crates/kumosql-rewrite/src/rewrite.rs). After the
layout shortcut, successful SQL verification requires successful parsing,
matching local routine calls and identical statement shells in order.
If either side is a block script, the retained token sequences must
match. Changed query pairs require known types under the Rust check,
equal final ORDER BY and an accepted equivalence proof. SQLX verification
preserves section kinds and exact block texts. A changed SQL section,
unless both sides are blank, requires successful static masks on both
sides and an accepted SQL comparison. A mask ID identifies both the
masked and original section. For a single interpolated query with the
same set of references, the Rust verifier checks the masked structure
and passes the original sections
to the prover so that literal references retain their schema bindings.
Scripts, statements wrapping a query and changes to the reference set
(such as removing an unused CTE) still use extracted masked queries.

[RewriteEvidence](RewriteEvidence.lean) characterizes the five status
labels eligible for trust. [ProofAdmission](ProofAdmission.lean) proves
that trust also requires permission. Only an unchanged label carries
that permission on its own. A planner pass alone cannot establish
equivalence. A planner failure prevents trust even if the texts are equal.
No sequence of planner record replacements can promote an untrusted result
to a trusted one.

[RewriteChain](RewriteChain.lean) models `combine_steps` for arbitrary
lists. Comparing each input to the original or preceding output is
equivalent to requiring continuity at every possible cut. A single gap
prevents trust even if the final text matches the original. Acceptance
requires successful rules, no independent refusal or planner rejection,
and trusted results for safeguarded steps. With these requirements met,
an identical endpoint, a chain of trusted steps or a successful direct
proof suffices. For any reflexive, transitive relation the endpoints of
an accepted chain are related **provided** the step and direct proofs are
sound for their respective inputs.

The model takes tokenization, ranges, parser and layout outcomes, AST
equalities, local routine checks, mask classification and the prover's
decisions as inputs. It cannot establish the truth of evidence supplied
by a caller or the semantic soundness of each underlying rewrite rule.

### SQL script boundaries and statements

[ScriptCut](ScriptCut.lean) models header and statement scanning in
[scripts.rs](../../../crates/kumosql-sql/src/scripts.rs) after the script
lexer classifies tokens. The scan ends exactly at the first eligible
delimiter or EOF. Balanced parentheses and nested CASE expressions
protect internal header keywords. A semicolon stops a simple statement
even at positive parenthesis depth. An unconsumed block END can close a
nonempty final statement. Recovery on nonempty input advances the cursor
without crossing EOF. Consuming a header separator stays in bounds, so
after a block introducer the previous token exists even for a truncated
header such as `IF x`.

[ScriptString](ScriptString.lean) starts after a recognized opening quote.
A successful value requires the matching unprotected closing delimiter
at the end of the token. A protected quote remains in the body. Bytes
have no string value. The module gives a spelling for every scalar list
using the script reader's escapes and proves that decoding recovers the
list. This scanner uses LF for short strings and has a smaller escape
vocabulary than the SQL expression lexer. Rust also tests incomplete
multibyte strings, for which removing a presumed closing byte could
previously split a UTF-8 character.

[ScriptLines](ScriptLines.lean) proves that LF offsets are strictly
ordered and that the partition point used for a one-based line number
counts exactly the preceding LF bytes. [ScriptWalk](ScriptWalk.lean)
models `split_script` on a given tree with each control node expanded
to its sequence of indexed branches. The output preserves every leaf
span in order and with multiplicity. Its line numbers are monotone for
ordered input. The procedure is the first nonempty procedure name on
the ancestor path. A statement is conditional exactly when the path
includes a loop, IF, CASE or a noninitial BEGIN or procedure branch.
These flags describe syntactic control flow. They do not predict which
statements execute. Parsing all control constructs into the input tree,
script data flow and arbitrary Rust correspondence remain open.

### Expression precedence and printing

[SqlOps](SqlOps.lean) models the four prefix and eighteen binary operators
in [ast.rs](../../../crates/kumosql-sql/src/ast.rs), plus LIKE, IS DISTINCT
FROM, IS NULL, Boolean tests, IN, quantified LIKE, BETWEEN and explicit
grouping. The model begins with classified tokens. A primary is one leaf.
Delimited lists, subqueries and similar predicate payloads have opaque
identities. Type checking, lexical ambiguities, whitespace, spans and the
Rust parser's recursion limit are outside these theorems.

[Climb](Climb.lean) expresses the precedence loop in
[parse_subexpr](../../../crates/kumosql-sql/src/parser.rs) using a stack.
Each step consumes a token or unwinds a frame. Twice the remaining input
length plus the stack depth strictly decreases, including on malformed
input. The initial budget therefore suffices for every token stream.

[OperatorRoundTrip](OperatorRoundTrip.lean) defines local binding rules
(`fits`) on a tree, given the incoming minimum precedence and the binding
power of the next token. An infix operator must exceed the minimum. A
prefix can begin any operand. The right operand returns before another
infix of equal power, so ties associate left. The lower bound of BETWEEN
must return at the separating AND. [OperatorTokens](OperatorTokens.lean)
proves both directions of this grammar. Parsing succeeds with a given
tree exactly when the tree satisfies the rules and emits the complete
input including all explicit parentheses. Parsing fails exactly when no
such tree exists.

The [printer](../../../crates/kumosql-sql/src/printer.rs) has a stricter
grouping rule. For example, `a = NOT b` parses, then prints as
`a = (NOT b)`. In Lean, parsing a printed tree recovers precisely its
`layout`, which retains explicit groups and inserts the required ones.
Printing again is stable. Every interpretation in which grouping is
transparent gives the original and reparsed trees equal values. For a
successful parse, the printer reproduces the input token sequence exactly
if and only if the tree already satisfies the printer's grouping rules.

### SQL literals and SQLX quote state

* [LiteralCodec](LiteralCodec.lean) models the escapes emitted by the
  [printer](../../../crates/kumosql-sql/src/printer.rs). The scanner
  recovers the original sequence and leaves the following input untouched
  once the opening delimiter has been consumed. A fixed-width hex field
  requires a digit at every position, so a sign fails the digit check.
  See the [GoogleSQL escape syntax](https://docs.cloud.google.com/bigquery/docs/reference/standard-sql/lexical#escape_sequences_for_string_and_bytes_literals).
* [Quoted](Quoted.lean) proves the raw string guard permits verbatim
  printing without an early close. Falling back to escaped single quotes
  preserves the value. [LiteralReader](LiteralReader.lean) recognizes the
  prefix and opening delimiter of a standalone spelling and proves the
  entire read returns the original value with no leftover input. Even
  across different quoting choices, identical output implies equal values.
* [QuotedSqlx](QuotedSqlx.lean) models the quote state of the SQLX
  scanner. Printing preserves the number of adjacent dollar and opening
  brace pairs. When this count is zero, scanning from inside the opening
  delimiter reaches the closing delimiter and leaves a unique remainder.
  Counting pairs alone cannot determine how nested JavaScript is parsed.
* [LiteralSpans](LiteralSpans.lean) proves that extracting a substring at
  its UTF-8 byte offsets returns it exactly. In particular, the invalid
  escape span used by the [lexer](../../../crates/kumosql-sql/src/token.rs)
  recovers the backslash and the next character for any surrounding text.

The codec represents text by Unicode scalar numbers and bytes by numbers
below 256. Raw requests apply only to the four string quoting styles.
Bytes always print with a lowercase `b` and single quotes. The models
assume scalar decoding and use the canonical printer forms. They do
not classify all accepted input spellings, malformed tokens, or adjacent
tokens that can change the choice of opening delimiter.

### SQLX comments and interpolation boundaries

The [SQLX masker](../../../crates/kumosql-sql/src/sqlx.rs) and
[pipeline renderer](../../../crates/kumosql-pipeline/src/templates.rs)
share the [JavaScript scanner](../../../crates/kumosql-sql/src/js.rs)
for group ends, quoted text and arguments. The pipeline also calls the
SQL crate's comment protection function.

* [JsGroup](JsGroup.lean) characterizes successful stack recognition by
  an independent grammar for balanced braces, brackets and parentheses.
  The first complete group and the remaining tokens are unique. Token
  widths include preceding trivia, so the computed end skips comments
  and stops immediately after the matching closer.
* [JsArguments](JsArguments.lean) proves that nested commas remain in
  their argument. Splitting a comma-separated sequence of nonempty
  arguments built from ordinary tokens and balanced groups recovers the
  original arguments. A trailing comma adds no final empty argument.
* [SqlxScan](SqlxScan.lean) walks bytes in code, hash and quote states.
  A valid interpolation takes priority in every state. Only code can
  start a `--` or `/*` comment. The first CR or LF ends a line comment,
  and the first `*/` after the opener ends a block comment. In the
  absence of a terminator, the comment runs to the end of input. An
  invalid interpolation stops comment discovery and leaves the remaining
  bytes untouched. The scan partitions the input into nonempty pieces.
* [CommentTemplates](CommentTemplates.lean) proves that reported spans
  are ordered, bounded and recover their precise byte slices. Replacing
  each `${` with `$ {` inside a comment adds one byte per opener and
  removes all such openers from the comment.
* [Rescan](Rescan.lean) proves that scanning the modified bytes yields
  exactly the original pieces with that edit applied to each comment.
  Active interpolation text and order are preserved. Applying comment
  protection twice gives the same output as applying it once.

The model takes JavaScript token kinds and byte widths in encounter
order and uses the same descriptions when rescanning. It assumes that
the lexer has already distinguished division from regexes and reduced
each string, template or regex to one token. The proofs do not establish
the JavaScript lexer, computation of those widths, the nesting limit,
UTF-8 decoding or JavaScript evaluation. The SQLX byte model uses natural
numbers and assumes offsets fit the Rust index type.

### SQLX placeholders in concatenated text

The [masker](../../../crates/kumosql-sql/src/sqlx.rs) reserves the interior
of each positional placeholder throughout the original input. For example,
in `__sqlx_token_000${x}` the first two underscores of a replacement could
complete a match starting before the interpolation. A leftmost search
would then restore the wrong bytes. Reserving `sqlx_token_000` rules out
that choice even if the source contains no complete placeholder.

* [Sentinel](Sentinel.lean) relates the generated bytes to the original
  [SQLX spelling](../../lean-sqlx/Sqlx.lean). The letter `s` occurs only
  at the start of the interior. The digits cannot be underscores. These
  facts locate an interior followed by an underscore relative to any
  inserted placeholder, including when the ordinal exceeds three digits.
* [SentinelSearch](SentinelSearch.lean) proves first-match search detects
  exactly the present byte sequences and allocation skips exactly the
  occupied interiors before the first available ordinal.
* [SentinelRestore](SentinelRestore.lean) proves each allocated placeholder
  occurs at exactly its intended location in the concatenated mask.
  Restoring one at a time recovers every original byte, even when
  interpolations are adjacent or repeat the same expression. The count
  check uses the initial mask and the replacement search uses the current
  text. Strict restoration rejects a missing key or any two distinct
  match positions, including overlapping copies. The proof also permits
  edits to the literal gaps and suffix
  when the ordered table stays the same and every reserved interior
  remains absent from the resulting unmasked source.

These proofs start with recognized interpolation spans. They cover exact
token matches without synthetic clauses or changes to backtick quoting.
They assume representable ordinals and byte lengths. They do not verify
the regex engine, hash-based names, the scanner or the separate rewrite
policy that permits changing the number of literal relation references.

### SQLX targets and table lookup

[Resolution](Resolution.lean) models the steps between a parsed standalone
call and the ordered token check in Binding. It proves the accepted
positional forms for `ref` and `resolve`, how object fields and config
aliases select a target, and when a target becomes a path. For example,
a literal `schema` in a `self()` config skips a computed `dataset` alias.
The same two fields in a ref object cause rejection. A target with a
database requires a schema. Splitting the joined path must yield one to
three nonempty components with no backticks or surrounding whitespace.
The pairing theorem gives those guarantees for every accepted token.

[SubstitutionProof](SubstitutionProof.lean) connects the projected Rust
path builder to Resolution. A discovery result alone cannot select a
table. The evaluator requires a strict whole call. For an external
reference, the prover derives the same path from decoded arguments.
The theorem `decoded_read` connects a successful edit to its physical
read count, the caller's schema binding and the registered table selected
by exact lookup. Parsing the original interpolation remains open.

[Qualified](Qualified.lean) proves that splitting and joining recover the
input and that path normalization on an accepted name only changes case.
For normalized keys, exact matches win. Otherwise the registered key or
the query must be a dotted suffix of the other. The theorems characterize
success, absence and ambiguity, and show that registration order cannot
change the selected key. The model starts after any replacement of
duplicate normalized keys in the database.

The resolution proofs assume the standalone call, parsed field values,
strict literal syntax and simple argument text classifications. They
model the target-related config fields only. JavaScript scanning, parsing,
Unicode decoding and the correctness of the whitespace and case tables
remain outside these proofs. The general normalization theorem takes a
lowercasing function as a parameter. The synthetic query model uses ASCII
case conversion and a single complete table factor without CTEs. Its
tables have distinct normalized keys and one integer marker row each.

### Exact decimals

The models use scaled integers. NUMERIC has scale 9 and magnitude below
`10^38`. BIGNUMERIC has scale 38 and the signed 256-bit range.

* [DecimalRounding](DecimalRounding.lean) proves the nearest-integer
  interval and the half-away and half-even tie rules. It also proves
  bounds for floor and ceiling, the direction of truncation, and the
  equivalence of comparing a remainder to its complement and comparing
  twice the remainder to the unit. The complement fits even at `10^38`.
  For text conversion the first discarded digit decides whether to
  increment the retained magnitude. Widening the signed exponent before
  combining it with byte lengths and scale keeps the shift in range.
* [DecimalWide](DecimalWide.lean) models the unsigned intermediate
  arithmetic in [value.rs](../../../crates/kumosql-eval/src/value.rs).
  It reconstructs the product from four half-word products, proves the
  quotient and remainder invariant across the 128 division steps, and
  proves that the two range checks accept exactly the rounded magnitudes
  below the NUMERIC limit.
* [DecimalSQL](DecimalSQL.lean) connects those calculations to signed
  NUMERIC multiplication and division. It relates the signed quotient
  and remainder algorithm in [numeric.rs](../../../crates/kumosql-eval/src/numeric.rs)
  to magnitude rounding, proves that NUMERIC widens and converts back
  exactly, and justifies the extreme-exponent shortcuts. For
  [SUM and AVG](../../../crates/kumosql-eval/src/aggregates.rs), the
  model checks every nonempty prefix after NULL removal. The NUMERIC
  accumulator can exceed i128, which produces an unsupported result.
  Otherwise SUM reports a runtime error on final overflow. A prefix
  outside the decimal range with a representable total makes SUM
  unsupported. AVG requires all prefixes to fit the decimal range.

Text proofs start after sign, digit and exponent recognition. They
assume the supplied magnitude and significant digit count are correct.
The wide calculation represents bit extraction and shifts with division,
remainder and multiplication on natural numbers. The proofs do not cover
the Rust compiler, the BigInt library, decimal formatting, floating-point
conversions or general argument coercion. Aggregate inputs follow any
DISTINCT step and the given iteration order.

### Analytic windows

These proofs start with one ordered partition in
[`windows.rs`](../../../crates/kumosql-eval/src/windows.rs). They assume
validated arguments, representable row counts and correctly sorted keys.

* [Numbering](Numbering.lean) proves the bucket boundaries, sizes and
  allocation formula for NTILE. For any positive bucket count, every row
  belongs to a bucket, and only the first remainder buckets get an extra
  row. Capping a bucket count above the maximum machine word preserves
  all results when the partition size is smaller than that maximum.
  The peer group lemmas characterize RANK, DENSE_RANK and the exclusive
  peer end by counting earlier rows or groups.
* [WindowFrames](WindowFrames.lean) proves position bounds for LEAD and
  LAG, including offset zero, and relates the navigation scan to indexing
  after optional NULL removal. It proves that clamped ROWS intervals
  select exactly the in-partition indices satisfying the signed bounds.
  For INT64 and scaled NUMERIC keys, saturating an out-of-range endpoint
  preserves both strict and inclusive comparisons. Since all keys are
  strictly inside the signed 128-bit limits, the search cuts are unchanged.
* [WindowReplay](WindowReplay.lean) proves the counts for two ROWS
  frames and composes the cut results for RANGE counts. The numeric
  model quantifies over the ordered numeric slice. Classification of
  NULL, NaN and infinite keys, floating-point arithmetic, collation,
  partition construction and tie sensitivity remain outside these proofs.

### Predicates and ternary partitions

* [BoolCertificate](BoolCertificate.lean) proves that a decided partial
  evaluation agrees with every compatible assignment. A tree that splits
  on both values of each selected atom and closes every leaf by falsity
  establishes unsatisfiability for all Boolean assignments.
* [PredicateReplay](PredicateReplay.lean) proves that two flags for TRUE
  and FALSE encode SQL three-valued evaluation for arbitrary expressions
  built from three nullable Boolean columns, constants, AND, OR, NOT, IS
  tests, conditional branches and COALESCE. It proves negation pushing,
  characterizes scoped row constraints and connects the flag encoding
  to filter equivalence, three-valued equivalence, implication, disjointness
  and predicates that can never be TRUE.
* [Ternary](Ternary.lean) proves that the TRUE, FALSE and UNKNOWN branches
  preserve every occurrence of every projected row up to permutation.
  It covers DISTINCT and the sum of branch counts when the total fits
  INT64. It characterizes when dropping UNKNOWN, duplicating TRUE or
  eliminating duplicates changes the bag. It also proves when a covering
  predicate suffices for filter equality and counts exactly the unordered
  comparisons lost by replacing `NOT (x < y)` with `x >= y`. These results
  assume total deterministic predicates, fixed input and grouping keys,
  and a supplied classification of each comparison.

### Canonical proof pipeline

These modules model the prover's canonical route. Their sites, flags and
AST readings are inputs, not checked against Rust.

* [TieProof](TieProof.lean) proves that functional-dependency closure is
  sound on rows that satisfy the dependencies. When a site's covered
  columns reach a unique key, or every column it reads lies in their
  closure, all admissible sorted arrangements give the same observation.
  Otherwise the site is a listed same-tie-breaking premise. It also covers
  SQLX output keys and the transfer from FD-rewritten covers.
* [InputProof](InputProof.lean) composes the volatility trace, the tie
  model and deadline settlement over a model of `checked_forms`. A settled
  success needs a live deadline and accepted inputs on both forms.
* [FactsProof](FactsProof.lean) proves that a fact surviving row removal
  holds on an alias's rows when it is admitted, bound to the alias's
  catalog key and scoped by the alias's filters. Facts of a NULL-supplied
  alias can fail in WHERE. [ForeignKeyProof](ForeignKeyProof.lean) writes
  NOT NULL, types, dependencies and row conditions as such facts. It proves
  that a declared foreign key turns LEFT JOIN into INNER JOIN under the
  conditions `foreign_key_match` checks, and that dropping any one of them
  breaks this.
* [ResolveProof](ResolveProof.lean) proves bottom-up CTE inlining, column
  lookup against SQL binding and fresh alias renaming.
  [LiftProof](LiftProof.lean) proves when lifting a FROM subquery into a
  CTE returns the original result. A read must be resolved scope by scope.
  Its negative control is a correlated read that the earlier check missed and
  the re-canonicalization check cannot see.
* [CanonicalProof](CanonicalProof.lean) proves that equal canonical forms
  agree under the recorded premises when every step preserves
  observations. It also proves constant propagation, several relational
  rewrites, and why floating-point reductions stay structural-only.
  [FdRewriteProof](FdRewriteProof.lean) covers the functional-dependency
  rewrites. [DistinctKeyProof](DistinctKeyProof.lean) proves how dropping
  `DISTINCT` over a declared key, and the functional-dependency grouping
  rewrites, classify a key column by how it compares (F-01): a declared type
  whose grouping is value identity is sound unconditionally, a column whose
  type does not say is sound under the disclosed exact-value premise and
  needs it, and `FLOAT64` or a non-binary collation has a counterexample.
* [RelRewriteProof](RelRewriteProof.lean) covers the remaining relational
  rewrites under the conditions Rust checks: merging derived tables,
  projections over an ordered LIMIT, identity projections, EXISTS and
  provably empty subqueries, and UNION ALL column pruning. A negative control
  accompanies each dropped condition.
* Rule-level models cover the remaining semantic rules of the
  [prover rule audit](../../../docs/prover-rule-audit.md). Each states the
  rule under the conditions Rust checks, with a negative control per dropped
  condition. [GateRuleProof](GateRuleProof.lean) covers one query per side,
  positional parameters and reserved aliases, and ordered mode with ties
  (R-GATE-02, R-GATE-03, R-GATE-11).
  [ResolveRuleProof](ResolveRuleProof.lean) covers `USING`, star expansion,
  ordinals and select aliases (R-RES-04 to R-RES-06).
  [ExprRuleProof](ExprRuleProof.lean) covers the expression normalizations
  (R-EXPR-01 to R-EXPR-07, R-EXPR-09, R-EXPR-10, R-EXPR-12).
  [JoinRuleProof](JoinRuleProof.lean) covers NULL-rejecting `LEFT` to `INNER`,
  join removal and the semi and anti joins (R-REL-01, R-REL-03, R-REL-14,
  R-REL-15). [SetRuleProof](SetRuleProof.lean) covers `GROUP BY` and
  `DISTINCT`, set operation algebra and the `UNION ALL` aggregate pull-up
  (R-REL-11, R-REL-13, R-REL-16) and the collation control for R-REL-12.
  [ArrayRuleProof](ArrayRuleProof.lean) covers `UNNEST` membership and
  expansion (R-ARRAY-01). [SolverRuleProof](SolverRuleProof.lean) covers the
  predicate solver's entry points, literal comparison and the search
  conditions' check queries (R-LOGIC-02, R-LOGIC-04, R-SEARCH-02).
  [rules.json](../../proof-coverage/rules.json) lists the theorems for every
  rule.

Related general results cover [SQLX masking and recovery](../../lean-sqlx/),
[NULL logic, joins and certificates](../../lean-joins/),
[row-level join identities](../../lean-foundation/),
[bag observations](../bags/), [grouping and dependencies](../grouping/)
and [guarded errors](../errors/).

## What the finite replay checks

The [Rust producer](../../../crates/kumosql-eval/tests/lean_behavior.rs)
enumerates tracked `.sql` and `.sqlx` files with Git. The corpus with the
regression benchmark has 11 SQL and 169 SQLX files. The deliberately malformed
[broken.sqlx](../../../crates/kumosql-cli/tests/fixtures/dataform/definitions/broken.sqlx)
must fail splitting, parsing and formatting. Six [MovieLens load operations](../../../crates/kumosql-regression-bench/fixtures/dataform/wintermi-movielens/definitions/LOAD/)
must split and parse. Their formatter must refuse the change because the
proposed layout would alter the parse. All six contribute observations to
Lean. The other 173 files must split, parse and format successfully.
New fixtures enter the run automatically. A new intentionally negative
fixture needs an explicit expectation and corresponding replay count.

* For each file Lean recomputes the read-only decision from the strict
  parse classification at three character limits. It also checks byte
  partitions for every successful split. Given the formatter result,
  Lean checks the text identity and change flag returned by
  `format_with_diagnostics` on all 180 files. The model proves that a
  refusal on nonblank input preserves the source and that a reported
  change requires a successful format with different text. Rust also
  checks the diagnostic code and kept count for all six load refusals.
* Rust checks exact source slices, lexer coverage on successful lexing,
  token and role counts, printer reparsing, default formatting stability,
  block preservation, sentinel freshness, unchanged mask recovery and
  diagnostic offsets at every byte. These assertions run alongside the
  Lean checks.
* Lean checks 64 set-operation results on pairs of four synthetic bags
  and 32 integer sums across plain table names, ref, resolve and self.
  The test uses zero as a NULL marker and uses nonzero integers for
  present values. The empty, duplicated and overflow cases are deliberate.
* The [decimal replay](../../../crates/kumosql-eval/tests/lean_behavior/decimals.rs)
  compares 240 exact results with Lean. Each case runs against plain SQL
  and SQLX with a literal ref. The cases cover the four binary operations,
  five rounding modes, SUM, AVG and text casts. Rust also checks the
  NUMERIC SAFE arithmetic wrappers, including NULL on arithmetic errors.
  Separate Rust tests compare the 256-bit intermediates with BigUint
  and exercise very long fractional tails and the two i64 exponent limits.
* The [window replay](../../../crates/kumosql-eval/tests/lean_behavior/windows.rs)
  runs the same nine offsets on plain SQL and SQLX with a literal ref.
  Each checks LEAD, LAG, two ROWS counts and NTILE. Two more observations
  compare ascending and descending NUMERIC RANGE counts with exact
  arithmetic, including duplicates and endpoints outside signed 128 bits.
* Four cases from the pinned [GoogleSQL rank sample](../../../crates/kumosql-googlesql-fixtures/fixtures/sample/analytic_rank.test)
  use the printed preparation tables and expected bags. Rust checks entire
  rows for `rank_bool`, `rank_int64`, `rank_str_int64` and `rank_bytes`.
  It encodes ordered peer groups as consecutive integers per partition.
  Lean independently computes ranks for all six resulting partitions.
  This covers these four queries only. No external checkout is required.
* The [predicate test](../../../crates/kumosql-prover/src/logic/lean.rs)
  captures the counterexample formula passed to search for 23 decisions.
  For each one, Lean checks the formula against the claim and the paired
  evaluator outputs against the expressions on all 27 rows. Rust checks
  plain SQL and SQLX with a literal ref agree. For 14 positive decisions,
  the test reconstructs trees without theory pruning and Lean verifies
  them. For the other nine, Lean establishes the existence of an admissible
  SQL row that violates the claim. The test does not replay the original
  search path, prove theory pruning or verify a solver-supplied witness.
* The [partition test](../../../crates/kumosql-rewrite/tests/ternary_partition.rs)
  compares three partition variants and eleven individual rewrites on
  empty and populated tables, both directly and after a left join.
  Rust gives each distinct typed row a group ID and classifies its
  comparison with 2.0. Lean checks the resulting bags and counts, including
  the expected losses and extra rows from deliberately faulty rewrites.
* The [target test](../../../crates/kumosql-eval/src/sqlx/lean.rs) generates
  154 cases from synthetic field descriptions. Lean compares the strict
  and general reference decisions, raw target, accepted path and evaluator
  outcome with the model. Rust also checks the bound table factor,
  database lookup and equivalent plain SQL using the quoted path. This
  distinguishes a binding failure from an ambiguous lookup even though
  both produce the same error category. The cases include computed fields,
  alias precedence, empty path components, exact matches, shorter and
  longer names, and ambiguous suffixes. A missing table produces an
  analysis error. Invalid calls and ambiguous matches are unsupported.
* The [scanner replay](../../../crates/kumosql-pipeline/tests/lean_scanner.rs)
  checks 108 JavaScript group endings, 18 argument lists and 58 SQLX
  scans. Synthetic inputs specify token shapes independently of the Rust
  group finder. Lean compares comment and interpolation ranges, edited
  bytes and malformed input status. Rust checks repeated protection,
  active expressions after rescanning, and pipeline rendering of `self()`
  among quoted, commented and unresolved expressions.
* The [placeholder replay](../../../crates/kumosql-sql/tests/lean_sentinels.rs)
  compares 87 generated inputs on allocated ordinals, flattened mask bytes
  and restoration bytes. Rust checks the recorded spans and source map,
  removes and duplicates each key in turn, and checks the unchanged
  mask under the relation rewrite policy. Lean checks 12 additional strict
  restoration outcomes for rewritten input, including overlapping copies.
  A separate regression reserves the first thousand names and changes
  the surrounding SQL.
* The [comparison replay](../../../crates/kumosql-prover/src/logic/lean/ordered.rs)
  checks 16 predicate encodings and compares SQL and SQLX evaluation
  with Lean for all 256 pairs of 16 nullable FLOAT64 inputs. The cases
  include three NaN bit patterns, signed zeros, subnormals, adjacent
  values and infinities. The [evidence replay](../../../crates/kumosql-rewrite/tests/lean_ordered.rs)
  checks six operators on 16 combinations of operand evidence for each
  of SQL and SQLX. Lean checks 192 proof records and 768 decisions across
  all four policy settings. For the 432 direct-column decisions it also
  checks authorization from the operand classes alone. Another 15 cases
  check bare labels and both possible admission decisions per label.
  Rust compares disclosed premises and conditions, and a regression
  executes the generated SQLX violation query locally.
* The [conversion replay](../../../crates/kumosql-eval/tests/lean_codecs.rs)
  checks 2,288 SQL and SQLX cases. These include 778 encodings, 284
  decoding inputs, 505 UTF-8 reads, 16 UTF-8 writes, 284 code point
  extractions, 19 CHR inputs and 402 nullable arrays. It exercises every
  single byte and every final Base64 symbol in both padding positions.
* The [text replay](../../../crates/kumosql-eval/tests/lean_text.rs)
  checks 1,970 cases through SQL and SQLX. It covers 630 slices, 1,080
  searches, 24 length and concatenation cases, 48 split and replacement
  cases, 168 padding and repetition cases and 20 output limits. Inputs
  include combining marks, NUL, non-BMP scalars and raw non-UTF-8 bytes.
  [Boundary regressions](../../../crates/kumosql-eval/tests/text_boundaries.rs)
  exercise truncated multibyte outputs and counts beyond 32 bits.
* The [array replay](../../../crates/kumosql-eval/tests/lean_arrays.rs)
  compares SQL with SQLX using a table reference and checks 1,050 cases
  in Lean. It covers 6 arrays for length and ends, 36 concatenation and
  reversal cases, 60 positions, 600 slices, 256 predicate cases with
  NULLs, signed zeros and NaNs, 56 sequences, 12 generation limits and
  24 STRING and BYTES joins. The [boundary tests](../../../crates/kumosql-eval/tests/array_boundaries.rs)
  also cover omitted steps, unsupported floats, early lambda returns,
  extreme indices and the largest NUMERIC distances.
* The [SAFE message replay](../../../crates/kumosql-eval/src/functions/lean.rs)
  compares the raw encoding, public message and one wrapping step
  for ten synthetic texts at seven depths. The [evaluator replay](../../../crates/kumosql-eval/tests/safe_boundaries.rs)
  checks 225 SQL and SQLX outcomes from five unary inputs and 25 input
  pairs. Cases include division by zero, a negative substring length,
  a date overflow, failed casts and nested operations. Separate regression
  tests exercise interval counts in ten functions, deferred aggregates,
  WITH bindings and messages containing the internal prefix.
* The [conditional replay](../../../crates/kumosql-eval/tests/lean_conditionals.rs)
  checks 13 results for each of 125 triples of TRUE, FALSE, NULL, runtime
  error and unsupported evaluation. It checks 14 zero-conversion cases
  on INT64, NUMERIC and FLOAT64. Rust asserts five static analysis failures.
  The [formula replay](../../../crates/kumosql-prover/src/logic/lean.rs)
  covers IF, searched CASE with and without ELSE, multiple branches,
  COALESCE, IFNULL and a nested expression. For each it checks both
  formulas and the SQL and SQLX outputs on all 27 nullable Boolean rows.
* The [membership replay](../../../crates/kumosql-eval/tests/lean_search.rs)
  checks 16 outputs for each of 125 triples drawn from NULL, NaN and
  three ordered values. It exercises IN lists, UNNEST, one-column
  subqueries, empty inputs, ranges and struct comparisons in SQL and
  SQLX. Another 96 cases vary the left operand and the order of matches,
  misses, NULLs and division errors in the three forms of membership.
* The [containment replay](../../../crates/kumosql-prover/src/search/lean.rs)
  checks 294 comparisons from seven concrete row lists, two arity cases
  and three comparison modes. For SQL and static SQLX it independently
  certifies 116 positive decisions and recomputes 64 counterexamples from
  the public API. The adapter builds SQL and structural terms together.
  Another 16 stage cases cover eight stronger-filter proofs and eight
  rejected applications of the rule. Rust also checks refusals for
  mismatched references, dynamic SQLX and changed configuration.
* The [arithmetic replay](../../../crates/kumosql-prover/src/exact/lean.rs)
  sends 255 input/output AST pairs from the Rust normalizer and 12
  projection pairs proved through each of SQL and static SQLX to Lean.
  Atoms are shared by structural equality. Each certificate quantifies
  over all nullable assignments and type ranks for its particular pair.
  Rust assertions also cover refusals for changed values, lost NULL
  dependencies, dynamic SQLX, visible floating point and size limits.
* The [verification replay](../../../crates/kumosql-rewrite/src/rewrite/lean.rs)
  checks 597 examples. It compares 12 folded script skeletons and 144
  exact structure comparisons, 28 SQL and 24 SQLX decisions, 80 status
  and trust outcomes, 20 planner record updates and 289 pipelines.
  Cases include changed procedure and table names, failed parses,
  altered query ordering, dynamic interpolations, rejected independent
  checks, failures hidden by an undo and disconnected steps. The bridge
  uses local IDs for texts and ASTs and runs without a planner service.
* The [script replay](../../../crates/kumosql-sql/src/scripts/lean.rs)
  compares 404 token sequences against the private header and statement
  scans, including all sequences of up to three tokens from seven classes. It also
  checks 480 script string values across four quote styles, four prefixes,
  fifteen bodies and both complete and truncated inputs. Given the Rust
  script tree, Lean checks statement spans, line numbers, conditional
  flags and procedure IDs for 52 synthetic scripts, 180 tracked files
  and 251 masked non-block SQLX sections in this checkout. The raw file
  run exercises the tolerant script splitter even on malformed input.
  Rust checks exact source slices and the expected statements in nested
  examples. File contents and procedure names stay out of generated Lean.
* The [operator replay](../../../crates/kumosql-sql/tests/lean_operators.rs)
  checks 1,192 examples. Lean compares the 18 Rust binding powers, 516
  parsed expressions, 648 constructed trees and 10 rejections. Each
  ordered pair of binary operators appears ungrouped in source and in
  both associations as constructed trees. The remaining cases exercise
  prefix operators, predicates, range boundaries and explicit grouping.
  The bridge classifies tokens independently of the observed Rust tree.
  It compares printed tokens and reparsed trees with Lean and checks
  stable printing in Rust. Rust also runs the source and rejection cases
  with SQLX interpolations, checking successful parses and output against
  the corresponding content sentinels.
* The [literal replay](../../../crates/kumosql-sql/tests/lean_literals.rs)
  compares 255 printer outputs, decoded values and SQLX opener counts
  with Lean. Cases include all ASCII and byte values in batches, raw
  requests, protected delimiters, trailing backslashes and simple
  interpolations. Rust checks
  token boundaries, recovered values, mask restoration and recognition of
  an active interpolation after a comment. It also tests unchanged output
  and round trips for all 1,111,936 non-ASCII Unicode scalar values in
  batches across ordinary strings, raw strings and quoted identifiers.

A green run establishes the stated model results and concrete observations.
It does not establish that arbitrary Rust executions refine those models.
In particular, SQL embedded in Rust strings, JSON or other assets is outside
the file inventory. General lexer and grammar correctness, full AST and
printer equivalence, script analysis, JavaScript data extraction, types, all scalar
functions, remaining window behavior, lineage, other rewrites and prover verdicts
still need separate proofs and implementation correspondence.
