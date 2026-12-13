/-!
Filter–aggregate transpose (#315).

A self-contained list model, written for this experiment. It imports nothing.

`groupBy key agg rows` emits one row per distinct key, in first-occurrence order, with `agg`
applied to the rows of that group. Grouping compares keys with ordinary equality, so a
NULL key (`none` when `κ` is an `Option`) forms one group, as in BigQuery's GROUP BY.

`transpose`: a filter on the grouped output that reads only the group key gives the same
list as filtering the input rows by the same test of their key and then grouping. Lists are
equal, so bags are equal. The predicate is a total `Bool` function. That is the WHERE or
HAVING reading of a SQL predicate: UNKNOWN and FALSE both drop the row.

The model has no errors, no volatile functions and no grouping sets. Three counterexamples
show premises that cannot be dropped:

* `globalCounterexample`: with no group key, the aggregate emits a row over no input.
* `rollupCounterexample`: a ROLLUP grand-total row has a NULL key that the pushed filter
  never tests.
* `aggregatePredicateCounterexample`: a test of an aggregate (`MAX(v) > 1`) is not a test
  of each input row (`v > 1`).
-/

namespace RuleResearch.FilterAggregate

variable {α κ β : Type} [DecidableEq κ]

/-- Distinct keys in first-occurrence order. -/
def keys (key : α → κ) : List α → List κ
  | [] => []
  | r :: rest => key r :: (keys key rest).filter fun k => k != key r

/-- `GROUP BY key` with one aggregate over each group's rows. -/
def groupBy (key : α → κ) (agg : List α → β) (rows : List α) : List (κ × β) :=
  (keys key rows).map fun k => (k, agg (rows.filter fun r => key r == k))

theorem keys_filter (key : α → κ) (q : κ → Bool) (rows : List α) :
    keys key (rows.filter fun r => q (key r)) = (keys key rows).filter q := by
  induction rows with
  | nil => rfl
  | cons r rest ih =>
    by_cases hq : q (key r) = true
    · rw [List.filter_cons_of_pos (p := fun r => q (key r)) hq, keys, keys, ih,
        List.filter_cons_of_pos hq,
        List.filter_filter, List.filter_filter]
      congr 1
      apply List.filter_congr
      intro k _
      exact Bool.and_comm _ _
    · rw [List.filter_cons_of_neg (p := fun r => q (key r)) hq, keys, ih,
        List.filter_cons_of_neg hq, List.filter_filter]
      apply List.filter_congr
      intro k _
      cases hk : q k
      · rfl
      · have : k ≠ key r := fun same => hq (same ▸ hk)
        simp [this]

/-- A filter of the grouped rows that reads only the group key moves below the grouping. -/
theorem transpose (key : α → κ) (agg : List α → β) (q : κ → Bool) (rows : List α) :
    (groupBy key agg rows).filter (fun g => q g.1) =
      groupBy key agg (rows.filter fun r => q (key r)) := by
  unfold groupBy
  rw [keys_filter, List.filter_map]
  apply List.map_congr_left
  intro k mem
  have hk : q k = true := (List.mem_filter.mp mem).2
  simp only [Prod.mk.injEq, true_and]
  rw [List.filter_filter]
  congr 1
  apply List.filter_congr
  intro r _
  by_cases same : key r = k
  · simp [same, hk]
  · simp [same]

/-! ## Premises that cannot be dropped -/

/-- A global aggregate (no GROUP BY) emits exactly one row, even over no rows. -/
def globalAgg (agg : List α → β) (rows : List α) : List β := [agg rows]

/-- `SELECT COUNT(*) FROM t HAVING FALSE` returns no row. Pushing the filter below the
aggregate returns one row with count 0. The input is empty. -/
theorem globalCounterexample :
    (globalAgg List.length ([] : List Nat)).filter (fun _ => false) ≠
      globalAgg List.length (([] : List Nat).filter fun _ => false) := by
  decide

/-- `GROUP BY ROLLUP(k)`: the per-key rows, then one grand-total row whose key is NULL. -/
def rollup (key : α → κ) (agg : List α → β) (rows : List α) : List (Option κ × β) :=
  groupBy (fun r => some (key r)) agg rows ++ [(none, agg rows)]

/-- `HAVING k = 1` over `ROLLUP(k)` keeps only the group of key 1: the grand-total key is NULL.
`WHERE k = 1` below the ROLLUP still emits the grand total. Rows `[1, 2]`, keyed by
themselves, counted. -/
theorem rollupCounterexample :
    (rollup id List.length [1, 2]).filter (fun g => g.1 == some 1) = [(some 1, 1)] ∧
      rollup id List.length ([1, 2].filter fun r => some r == some 1) =
        [(some 1, 1), (none, 1)] := by
  decide

/-- Rows `(k, v)` grouped by `k`, reporting `(COUNT(*), MAX(v))`. -/
def countMax (rows : List (Nat × Nat)) : Nat × Nat :=
  (rows.length, rows.foldr (fun r m => max r.2 m) 0)

/-- `HAVING MAX(v) > 1` is not `WHERE v > 1`: the second also changes COUNT(*). -/
theorem aggregatePredicateCounterexample :
    (groupBy Prod.fst countMax [(0, 1), (0, 2)]).filter (fun g => decide (g.2.2 > 1)) =
        [(0, (2, 2))] ∧
      groupBy Prod.fst countMax ([(0, 1), (0, 2)].filter fun r => decide (r.2 > 1)) =
        [(0, (1, 2))] := by
  decide

#print axioms keys_filter
#print axioms transpose
#print axioms globalCounterexample
#print axioms rollupCounterexample
#print axioms aggregatePredicateCounterexample

end RuleResearch.FilterAggregate
