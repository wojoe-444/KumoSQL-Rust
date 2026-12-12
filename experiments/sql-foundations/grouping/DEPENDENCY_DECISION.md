# Universal grouping under nullable dependencies (#213)

Unlike the fixed-input search in #212, `DependencyDecision.lean` asks whether
every finite bag satisfying a contract gives the same visible bag for
`SELECT k FROM t GROUP BY k,h` and `SELECT DISTINCT k FROM t`.
Here k and h stand for lists of slots, and both result bags may then undergo
the same total row-wise projection. The ordinary SQL example requires a
nonempty visible list. Empty lists in the model are empty tuples, not the
special SQL global aggregation operator.

Each fact requires every pair agreeing on its determinant tuple to agree on
its dependent tuple. Equality groups NULL with NULL. The empty determinant
expresses constancy, not a specific constant. Identical duplicates are legal.

`search facts visible hidden` enumerates subsets of the finite column indices.
A returned `some mask` encodes two rows: one all NULL, the other NULL exactly
on the mask and 1 elsewhere. `countermodel` proves this pair respects every
fact and separates the projected bags. For example, the fact `[0,1] → [2]`
does not justify dropping slot 2 when only slot 0 is visible. Mask `[0]`
gives `(NULL,NULL,NULL)` and `(NULL,1,1)`. Adding `[] → [1]` repairs it.

`decision` proves that `none` means universal agreement, in both directions.
For any failing bag, `result_iff` exposes a pair sharing the visible tuple
but not the hidden tuple. `transport` proves replacing the pair with its
canonical mask preserves every tuple equality, hence every fact. This makes
the exponential search complete independently of any finite test corpus.

Only unrestricted nullable integer slots and unconditional dependencies are
modeled. Additional constraints may rule out canonical witnesses. No metadata
validation, SQL lowering, guarded facts, nullable UNIQUE translation, or
production rewrite is implied.

Replay from this directory with Lean 4.24.0 in a fresh POSIX shell:

```sh
set -eu
export LEAN_PATH="$(mktemp -d)"
for module in HiddenKeys RetainedKeys; do
  lean -j1 -DwarningAsError=true -o "$LEAN_PATH/$module.olean" "$module.lean"
done
lean -j1 -DwarningAsError=true -o "$LEAN_PATH/DependencyDecision.olean" DependencyDecision.lean
lean -j1 -DwarningAsError=true DependencyRepairs.lean
```

Check seven guards and four audits in the decision module, then nine guards
and four audits in the repair module. Only
`propext`, `Classical.choice` and `Quot.sound` should occur.

## Searching for missing premises

`repairs known candidates visible hidden` searches a finite vocabulary of
additional dependencies. For visible 0 and hidden 2, it may return both
`{0 → 2}` and `{0 → 1, 1 → 2}`. Both are inclusion-minimal, even though the
second implies the first and costs more facts. This is not a claim of logical
weakness or optimal price. `[]` means no available repair; `[[]]` means the
known facts suffice. The output proposes obligations, not facts about data.

`repairs_iff` proves exact membership for sublists of the candidate list.
Minimality compares sets of syntactic facts. Supply distinct candidates to
avoid repeated answers. `strengthen` proves adding facts preserves sufficiency,
so deleting each selected fact individually suffices to rule out every strict
subset. `necessary` proves each deletion yields a two-row countermodel that
still satisfies the background and all remaining premises. `isolates` proves
that any failing bag satisfying those remaining obligations violates exactly
the removed fact among the full obligations. This implication needs only
sufficiency, not minimality. Minimality guarantees such a bag exists.

Within a fixed repair a witness identifies a fact value, not its list position
or a unique failing bag. Across repairs, the same mask `[0]` witnesses deletion
from either singleton repair `[0] → [1]` or `[] → [1]` when slot 0 is visible
and slot 1 hidden. The facts differ semantically: mask `[]` satisfies the first
but not the second. Both the candidate
search and the equality-pattern search are exponential.

## Independent finite replay

Run `python -B replay_dependencies.py` here with Python 3.10+ and Lean 4.24.0
on PATH. It rebuilds all four modules in a temporary directory, checks 19
axiom reports and feeds synthetic requests to Lean. Python independently
computes determinant closure. For three columns it checks every decision and
returned equality mask for all 4,096 subsets of the 12 nontrivial single-target
dependencies and 49 ordered pairs of nonempty visible and hidden subsets.
For the six unary dependencies it checks each repair set by comparing all
strict subsets, over all 64 backgrounds and the same 49 requests. For each
premise in each of the 3,832 minimal repairs, Lean reruns search without that
premise. Python checks all 1,584 returned masks directly: each pair agrees on
the visible slots, differs on a hidden slot and violates exactly the deleted
premise among the background and proposed facts. No input
files, warehouse or Rust build are needed beyond the local proof sources.
These comparisons test the implementation, not the general proof.
