# When no weakest NULL policy exists

Suppose we group by no visible columns and consider adding hidden column A.
Require A to be constant among rows where both A and B are non-NULL.
Write masks in A,B order, with 1 meaning non-NULL. Two policies admit as
many masks as possible **under inclusion**:

* `{00,01}` makes A always NULL.
* `{11}` activates the dependency on every pair.

Combining them allows `(NULL,NULL)` and `(0,0)`, splitting one group into
two. Mask `10` is unsafe even alone: `(0,NULL)` and `(1,NULL)` satisfy the
rule but disagree on A. Choosing only the largest policy loses `{11}`.

`MaximalPolicies.lean` imports the [conflict graph](WEAKEST_POLICY.md).
`alternatives_iff` proves membership is equivalent to semantic maximality
at any finite width. A safe strict superset would admit at least one new
mask, and safety is preserved by restriction. Thus it suffices to test
each single addition. `excluded` proves `explain` returns a legal two-row
counterexample for every such addition, even under constant bag projection.
Both rows can use the new mask. This is not a DISTINCT observation.

`transfer` applies even to non-maximal safe policies. Given a failing table
legal after adding one mask, any superset of the original policy admits
that same table exactly when it includes the new mask. The table must use
the new mask or it would already refute safety. Thus different single-mask
extensions of one safe policy cannot share a failing table. This does not
claim uniqueness of the table, or disjointness across different policies.
The replay checks every superset for each witness.

The exhaustive reference search considers `2^(2^width)` policies, including
the empty policy. It assumes arbitrary sets of masks are expressible and
inherits the corresponding-slot comparison restrictions of the graph.
It is an optional experiment, not a production optimizer or SQL validator.

Run `python -B replay_maximal.py` here with Python 3.10+ and Lean 4.24.0
on PATH. It builds in temporary storage and audits the named theorems.
Python directly groups pairs from `{NULL,0,1}` (wire NULL = -1), tests all
strict supersets, and checks each emitted witness. Across 137 systems of
zero to two guarded rules and 16 visible/hidden choices it expects 26,901
safe policies, 2,822 maximal alternatives and 2,930 witnesses. In 66 cases
keeping only maximum cardinality would lose 72 alternatives in total.
This finite cross-check does not establish the general theorem.
