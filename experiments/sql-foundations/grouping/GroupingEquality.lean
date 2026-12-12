import NullTruth
import GroupUnique

/-! Grouping equality, TRUE matches and occurrence counts for JoinTrial's nullable keys. -/

namespace JoinTrial.GroupingEquality

open NullTruth GroupUnique

/-- Grouping equality adds just the NULL/NULL case, not every UNKNOWN comparison. -/
theorem same_group_iff (a b : Key) :
    a = b ↔ eq3 a b = .isTrue ∨ (a = none ∧ b = none) := by
  rw [eq3_true_iff]
  cases a <;> cases b <;> simp [sqlEq]

/-- Count occurrences, ignoring payloads but not repeated copies of the same row. -/
def bucketCount (key : Key) (parents : List Parent) : Nat :=
  (parents.map Parent.key).count key

theorem hits_length (key : Key) (parents : List Parent) :
    (hits key parents).length = if key = none then 0 else bucketCount key parents := by
  rw [hits_eq_filter]
  cases key with
  | none => simp [eq3_null_left, holds]
  | some value =>
    rw [if_neg (Option.some_ne_none _), bucketCount, List.count_eq_countP,
      List.countP_map, List.countP_eq_length_filter]
    apply congrArg List.length
    apply List.filter_congr
    intro parent _
    rw [Bool.eq_iff_iff, holds_eq3, ← eq3_true_iff]
    rw [Function.comp_apply, beq_iff_eq, @eq_comm Key parent.key, same_group_iff]
    simp

/-- The input has at most one occurrence per grouping key, including NULL. -/
def GroupingUnique (parents : List Parent) : Prop := (parents.map Parent.key).Nodup

theorem groupingUnique_iff (parents : List Parent) :
    GroupingUnique parents ↔ ParentUnique parents ∧ bucketCount none parents ≤ 1 := by
  simp only [GroupingUnique, List.nodup_iff_count, ParentUnique, hits_length,
    Option.some_ne_none, ↓reduceIte, bucketCount]
  constructor
  · exact fun bound => ⟨fun key => bound (some key), bound none⟩
  · rintro ⟨nonNull, null⟩ (_ | key)
    · exact null
    · exact nonNull key

theorem groupingUnique_group (parents : List Parent) : GroupingUnique (group parents) :=
  List.pairwise_map.mpr (group_pairwise parents)

/-- Grouping retains one occurrence of every present key, even if it cannot match. -/
theorem bucketCount_group (key : Key) (parents : List Parent) :
    bucketCount key (group parents) = if key ∈ parents.map Parent.key then 1 else 0 := by
  unfold bucketCount
  rw [List.Nodup.count (groupingUnique_group parents)]
  simp only [List.mem_map, group_keys]

theorem group_eq_self_iff (parents : List Parent) :
    group parents = parents ↔ GroupingUnique parents := by
  constructor
  · intro fixed
    exact fixed ▸ groupingUnique_group parents
  · intro unique
    have perm : ((group parents).map Parent.key).Perm (parents.map Parent.key) := by
      apply List.perm_iff_count.mpr
      intro key
      rw [List.Nodup.count unique]
      exact bucketCount_group key parents
    apply (group_sublist parents).eq_of_length_le
    simpa using Nat.le_of_eq perm.length_eq.symm

/-- The exact additional premise for grouping to preserve the entire parent bag. -/
theorem group_perm_iff (parents : List Parent) :
    (group parents).Perm parents ↔ ParentUnique parents ∧ bucketCount none parents ≤ 1 := by
  rw [← groupingUnique_iff, ← group_eq_self_iff]
  exact ⟨fun perm => (group_sublist parents).eq_of_length_le (Nat.le_of_eq perm.length_eq.symm),
    fun same => by rw [same]⟩

/-- A weaker fixed point: every TRUE-match list is unchanged, payloads and order included. -/
theorem parentUnique_iff_hits_unchanged (parents : List Parent) :
    ParentUnique parents ↔ ∀ key, hits key (group parents) = hits key parents := by
  constructor
  · intro unique key
    apply ((group_sublist parents).filter (fun parent => sqlEq key parent.key)).eq_of_length_le
    change (hits key parents).length ≤ (hits key (group parents)).length
    have bound := atMostOneOfUnique unique [key] key List.mem_cons_self
    rw [hits_length] at bound
    rw [hits_length, hits_length, bucketCount_group]
    by_cases present : key ∈ parents.map Parent.key
    · simp only [present, ↓reduceIte]
      split
      · exact Nat.zero_le _
      · simpa [*] using bound
    · simp [bucketCount, List.count_eq_zero_of_not_mem present]
  · intro unchanged key
    rw [← unchanged]
    exact group_unique parents key

/-! Distinguishing witnesses for changes to either equality or either uniqueness bound. -/

theorem mixed_unknown :
    eq3 none (some 0) = .unknown ∧ none ≠ (some 0 : Key) := ⟨rfl, by decide⟩

theorem repeated_null :
    let rows : List Parent := [⟨none, true⟩, ⟨none, false⟩]
    eq3 none none = .unknown ∧ bucketCount none rows = 2 ∧ hits none rows = [] ∧
    ParentUnique rows ∧ ¬ GroupingUnique rows ∧ group rows = [⟨none, true⟩] := by
  refine ⟨rfl, rfl, rfl, ?_, by simp [GroupingUnique], nullGroup.1⟩
  intro key
  simp [hits, sqlEq]

theorem single_null :
    let rows : List Parent := [⟨none, true⟩]
    GroupingUnique rows ∧ bucketCount none rows = 1 := by
  simp [GroupingUnique, bucketCount]

theorem repeated_value :
    let rows : List Parent := [⟨some 0, true⟩, ⟨some 0, false⟩]
    bucketCount none rows = 0 ∧ (hits (some 0) rows).length = 2 ∧
    ¬ ParentUnique rows ∧ ¬ GroupingUnique rows := by
  refine ⟨rfl, rfl, ?_, ?_⟩
  · intro unique
    have := unique 0
    simp [hits, sqlEq] at this
  · simp [GroupingUnique]

#print axioms same_group_iff
#print axioms hits_length
#print axioms groupingUnique_iff
#print axioms groupingUnique_group
#print axioms bucketCount_group
#print axioms group_eq_self_iff
#print axioms group_perm_iff
#print axioms parentUnique_iff_hits_unchanged
#print axioms mixed_unknown
#print axioms repeated_null
#print axioms single_null
#print axioms repeated_value

end JoinTrial.GroupingEquality
