# Independent join audit (#164, lane B)

These expectations come from SQL row counts and the #158 `join_premise_lab.rs`
fixtures, without consulting the Lean files. They are checks for the proofs,
not a report that the proofs passed or authority for a Rust verdict.

## Count the projected rows

Take arbitrary finite bags `C(k)` and `P(k, active)` with nullable keys and a
two-valued flag. Compare `SELECT C.k` from `C` alone, from a LEFT JOIN, and
from an INNER JOIN. Use `ON C.k = P.k` (All) or `ON C.k = P.k AND P.active`
(Active). Only TRUE matches: even NULL against NULL fails. Filtering the right
input first is equivalent here; moving the filter to `WHERE` can discard the
null-extended row. There is no `DISTINCT`, ordering or other use of parent
columns outside the join.

For each key present in `C`, including the NULL bucket, let `c > 0` be its
multiplicity and `m` the number of eligible matching parent **rows** (zero for
NULL). Each occurrence contributes one pair per match. Only LEFT adds a row
when there are no pairs. Projecting away the parent therefore gives:

| Child alone | LEFT | INNER |
| --- | --- | --- |
| `c` | `c * max(1, m)` | `c * m` |

Cancel `c` separately in each bucket. LEFT equals INNER iff `m >= 1` everywhere;
removing LEFT is sound iff `m <= 1` everywhere; removing INNER is sound iff
`m = 1` everywhere. The last rewrite follows by composing the first two.
Coverage does not require uniqueness. Empty children satisfy all three rules
but cannot establish that a test exercises one.

## Translate #158 facts into bounds

- `U` (`ParentUnique`): every non-NULL parent key occurs at most once across
  **all** parents. Restricting to active rows cannot increase that count.
  This is stronger than needed: duplicates on unreferenced keys do not matter.
- `N` (`ChildNotNull`): no NULL child key.
- `I` (`Inclusion`) and `F` (`FilteredCoverage`): every **non-NULL** child key
  occurs among all parents or among active parents, respectively. Neither
  checks `N`. With `N`, `I` supplies the All lower bound and `F` supplies both.

Expected inclusion-minimal sets (letters in one group are conjuncts):

| Rewrite | All | Active |
| --- | --- | --- |
| LEFT to INNER | `NI` or `NF` | `NF` |
| Remove LEFT | `U` | `U` |
| Remove INNER | `UNI` or `UNF` | `UNF` |

`F` implies `I`, but replacing a fact is not deleting it. Thus both alternatives
survive set minimality for All. These are not claims of weakest possible SQL
constraints. For Active, apply the count argument to the restricted bag; check
that the filtered corollary reuses the general rules rather than assuming the
desired output equality or defining a different join.

## Smallest discriminating inputs

`+` and `-` mark active and inactive parents. Brackets denote bags. The first
three rows work in either scope; the last two compare the same database.

| Test | C | P | Facts true | LEFT | INNER |
| --- | --- | --- | --- | --- | --- |
| Drop `N` | `[NULL]` | `[]` | `UIF` | `[NULL]` | `[]` |
| Drop the coverage fact | `[0]` | `[]` | `UN` | `[0]` | `[]` |
| Drop `U` | `[0]` | `[0+, 0+]` | `NIF` | `[0, 0]` | `[0, 0]` |
| Inactive, All | `[0]` | `[0-]` | `UNI` | `[0]` | `[0]` |
| Inactive, Active | `[0]` | `[0-]` | `UNI` | `[0]` | `[]` |

By total input rows, loss needs at least one child; multiplication needs a
child and two parents. Distinguishing `I` from `F` with `N` needs a child and
at least one parent. For a direct NULL comparison, add `[NULL+]` to the first
case: results and facts must not change. Doubling both NULL inputs still gives
two LEFT rows and no INNER rows. Also try `[0, 1]` with `[0+, 0+]`: INNER
returns `[0, 0]`, not `[0, 1]`, despite equal totals. LEFT returns `[0, 0, 1]`.

**Mutation:** keep the Active operator and `N`, replace `F` with `I` in the
coverage argument. The inactive case refutes LEFT to INNER and, even retaining
`U`, INNER removal. LEFT removal still holds. Demand a checked refutation with
the weakened premises satisfied and unequal outputs; a tactic failure alone
is not evidence. Restore `F` and recheck without changing the operator.

**Independent bounded check:** in-memory SQLite 3.49.1 reproduced the table of
minimal sets. Enumerate unordered bags with repetition of sizes 0 through 2
over `{NULL, 0, 1}` and its product with the flag (10 x 28 databases). Compare
SQL result histograms against the counts above in both scopes. For each rule
and each of 16 fact subsets, require a nonempty-child supporting case, no
disagreement on any supporting case, and a counterexample after each single
deletion for minimality. Among the 280 databases, 23 satisfy `UNI` yet break
each of the two mutated Active rewrites; none do so for All. This checks the
small model, not arbitrary bags or BigQuery.

## Checkpoint 1: stop or extend, never adopt

Have a second reviewer replay the pinned checker from a clean copy, record
commands, elapsed time and axiom dependencies, and compare the statements
and operators against this audit. Require arbitrary finite sizes, duplicate
preservation, the NULL and scope distinctions above, no unchecked shortcuts,
and the mutation and repair. Record human minutes, changed lemmas and which
lemmas survived unchanged; compare with changing the Rust-only fixtures.

**Stop** if replay is not reproducible, an assumption hides the result, a
witness disagrees, or maintaining the filtered case requires rebuilding the
argument. **Extend only as research** if all checks pass, repair stays local
to coverage, and reviewers can identify a reusable argument worth testing on
a second operator family. Otherwise keep the Rust checks alone.

## What a later #106 trial must demonstrate

The count argument cannot show that Rust resolved the intended keys, used
the same equality (including types, casts and collation), placed the predicate
correctly, proved parent columns unused, or obtained trustworthy facts for
these inputs. A sampled observation is not a universal guarantee. List order
in a fixture is not a SQL ordering guarantee either.

1. Independently replay an actual serialized #106 certificate from Rust on
   local synthetic inputs, without rule search. Round-trip a supported filter
   and join; recompute input, resolved-schema and comparison-option bindings,
   check rule versions, typed steps, dependencies and exact side conditions.
   Distinguish derived facts, assumptions, observations and candidate conditions;
   preserve conditionality and exclude unrelated schema assumptions.
2. Change one thing at a time: remove `N`, substitute `I` for `F`, promote an
   observation, swap a key binding, alter an input, schema or option, or replay
   a stale fingerprint or corrected rule's old version. Require rejection even
   for well-formed graphs. Reject circular or forged premise-free support;
   unknown rules and unsupported fragments must never yield success. Check
   invalidation after a rule correction and keep sensitive SQL out of diagnostics.
3. Require a second operator family and a maintainer-led semantic change.
   Compare review and repair time, reuse and missed defects against Rust-only
   checks before a separate reliance decision. No integration follows from #164.

## Independent replay decision

A second operator ran Lean 4.24.0 with warnings as errors before and after
the in-memory mutation in the README. Both clean checks passed with all seven
axiom lists as documented. Ordinary inclusion failed at coverageOfInclusion;
the inactive-parent theorem, not that type error, refutes the weaker claim.

For comparison, in #158's minimal_sets_and_smallest_witnesses test, allowing
the unfiltered inclusion expectation for both scopes instead of just All
failed on Active: the miner retained only ChildNotNull + FilteredCoverage.
Both repairs revert one condition without changing the underlying lemmas
or enumerator. This compares edit scope, not human labor or proof strength.
Extend to a second family as research only; do not grant verdict authority.
