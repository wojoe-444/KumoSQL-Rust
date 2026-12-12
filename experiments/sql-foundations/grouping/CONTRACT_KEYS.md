# Minimal grouping keys for a contract (#219)

`ContractKeys.discover` keeps the visible key fixed and searches subsets of
the hidden grouping slots. Unlike discovery on one table, a retained set
must work for every bag legal under the given profile policy and guarded
dependencies. The projection reads only the original visible key. Each
group contributes one output occurrence even when projected values collide.

`normalized` preserves slot membership while enumerating candidates in
ordinal order. This matters for repeated keys: `[0,0]` with no rules and
all profiles allowed needs just `[0]` when nothing is visible. Deleting all
copies without normalizing would incorrectly report `[0,0]` as minimal too.

`fixed_key` proves that augmenting the full grouping key with retained
slots does not change the projected group list. `exact_keys` characterizes
membership for canonical sublists by sufficiency and inclusion minimality.
`unique_family` proves that discovery never returns the same key twice,
even when the input repeats slots. Monotonicity makes testing each single
deletion enough. `certified` gives
duplicate-free retained keys, equality against the original grouping, and
a legal two-row separating input for each deletion. The witness can depend
on which slot was deleted. With unconditional dependencies A → BC and
BC → A, both A and BC are minimal, despite different sizes.

When only one solution is needed, `greedy` tries deleting each distinct
hidden slot in ordinal order, keeping a deletion exactly when safe. This
uses one safety check per candidate, not a search over all subsets. Each
check can still examine exponentially many profiles. `greedy_mem` proves
the result belongs to `discover`, so the family is never empty. In the
example above, trying A first leaves BC, not the shortest key A.

`absence_first` proves the ordering used by the Python replay. Compare the
selected key with any preserving subset of the hidden slots, reading membership
bits in deletion order. At the first difference the selected key omits the slot:
if it kept that slot, the alternative would have fit inside the remaining
candidates without it, so monotonicity would have allowed deletion. This
comparison applies even to a partial order of attempts, but does not decide
membership of untried slots by comparing those bits.

`ordered_mem` requires a permutation of the distinct candidates. Under that
condition `orderedGreedy` always returns a minimal key. Conversely, `reachable`
proves every minimal key can be obtained: try all slots outside that key first.
Those deletions preserve the target, then minimality forbids further deletions.
Different orders can yield the same result. Trying every permutation is not
a claim of efficient enumeration. An incomplete order need not be minimal.

`mandatory` tests each distinct slot by dropping it from the full candidate
set, independently of earlier tests. `mandatory_iff` proves that the result
is the intersection of all minimal keys without enumerating them. This
intersection need not suffice: when A and BC are alternatives it is empty.
The two-column replay compares this result with direct family intersection.

`uniqueKey_iff` proves that testing the intersection for safety decides
whether there is exactly one inclusion-minimal key. If safe, the intersection
must equal each minimal key; if there is only one key, it is its own
intersection. This takes one additional safety check after `mandatory`.
It does not decide uniqueness of the shortest key. The bounded replay finds
34,981 unique families and 91 with alternatives.

Run `python -B replay_keys.py` here with Lean 4.24.0 on PATH. It compiles in
temporary storage, audits theorem reports and compares 35,072 two-column
families with direct pair enumeration, repeating the hidden slots in reverse
and forward order. Python checks both deletion orders against absence-first
bit order and requires them together to cover the two-column family.
For every retained slot, Lean emits a two-row witness.
Python validates all 8,716 witnesses against the profile policy and guarded
dependencies, then counts groups on the original, retained and reduced keys.
The counts must be 2, 2 and 1 respectively. Eight negative controls exercise
missing, duplicated, mislabeled or invalid evidence. The replay checks
witness validity rather than the exact search order. This finite test is
separate from the Lean proofs. Three three-column controls check every deletion
order, mandatory slots and uniqueness against nullable row pairs. In the A and
BC example, deleting A first selects the larger key BC. A is the only shortest
key but not the only minimal key. With A → B → C → A, each singleton is minimal.
Forward and reverse select C and A respectively, missing B. Trying all six
orders recovers all three keys. With A ↔ B and independent C, the minimal keys
are AC and BC. Their intersection C is mandatory but insufficient on its own.
Search is exponential; this is not SQL lowering or a production optimizer.
Grouping means deduplication of present keys, not a global aggregate that
emits a row on empty input.
