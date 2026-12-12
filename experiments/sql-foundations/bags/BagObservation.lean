import BagUnion
import Count
import NullTruth

namespace JoinTrial.BagObservation

open NullTruth

variable {α β : Type} {xs ys : List α}

/-! ### Observing finite bags -/

/-- Predicate counts characterize `Perm` even for rows without a supplied equality test. -/
theorem perm_iff_countP :
    xs.Perm ys ↔ ∀ test : α → Bool, xs.countP test = ys.countP test := by
  refine ⟨fun perm test => perm.countP_eq test, fun same => ?_⟩
  classical
  exact List.perm_iff_count.mpr (fun payload => same (· == payload))

section Payload

variable [BEq α] [LawfulBEq α]

theorem perm_iff_multiplicity :
    xs.Perm ys ↔ ∀ payload, xs.count payload = ys.count payload :=
  List.perm_iff_count

/-- It suffices to check payloads in the combined support, including NULL if present. -/
theorem perm_iff_support_counts :
    xs.Perm ys ↔ ∀ payload ∈ xs ++ ys, xs.count payload = ys.count payload := by
  refine ⟨fun perm payload _ => perm.count_eq payload, fun same => ?_⟩
  apply perm_iff_multiplicity.mpr
  intro payload
  by_cases present : payload ∈ xs ++ ys
  · exact same payload present
  · rw [List.count_eq_zero_of_not_mem (mt (List.mem_append_left ys) present),
        List.count_eq_zero_of_not_mem (mt (List.mem_append_right xs) present)]

/-- Search both lists: an extra payload might occur only on the right. -/
def separatingPayload? (xs ys : List α) : Option α :=
  (xs ++ ys).find? fun payload => xs.count payload != ys.count payload

theorem separatingPayload_none_iff : separatingPayload? xs ys = none ↔ xs.Perm ys := by
  rw [separatingPayload?, List.find?_eq_none, perm_iff_support_counts]
  simp

omit [LawfulBEq α] in
theorem separatingPayload_some {payload : α} (found : separatingPayload? xs ys = some payload) :
    payload ∈ xs ++ ys ∧ xs.count payload ≠ ys.count payload := by
  unfold separatingPayload? at found
  exact ⟨List.mem_of_find?_eq_some found, by simpa using List.find?_some found⟩

theorem not_perm_iff_separating_payload :
    ¬ xs.Perm ys ↔ ∃ payload ∈ xs ++ ys, xs.count payload ≠ ys.count payload := by
  constructor
  · intro different
    cases found : separatingPayload? xs ys with
    | none => exact (different (separatingPayload_none_iff.mp found)).elim
    | some payload => exact ⟨payload, separatingPayload_some found⟩
  · rintro ⟨payload, _, different⟩ perm
    exact different (perm.count_eq payload)

end Payload

/-! ### Bag operators -/

/-- WHERE retains only TRUE, followed by an arbitrary (possibly lossy) projection. -/
theorem where_project_perm (pred : α → Truth) (project : α → β) (perm : xs.Perm ys) :
    ((xs.filter fun row => holds (pred row)).map project).Perm
      ((ys.filter fun row => holds (pred row)).map project) :=
  (perm.filter fun row => holds (pred row)).map project

/-- Reorder the outer rows and independently reorder each row's expansion. -/
theorem flatMap_perm {expand expand' : α → List β} (outer : xs.Perm ys)
    (inner : ∀ row, (expand row).Perm (expand' row)) :
    (xs.flatMap expand).Perm (ys.flatMap expand') := by
  refine (outer.flatMap_right expand).trans ?_
  clear outer
  induction ys with
  | nil => exact .nil
  | cons row rest ih => exact (inner row).append ih

variable {children children' other other' : List Key} {parents parents' : List Parent}

theorem unionAll_perm (first : children.Perm children') (second : other.Perm other') :
    (BagUnion.unionAll children other).Perm (BagUnion.unionAll children' other') :=
  first.append second

theorem distinctKeys_perm (perm : children.Perm children') :
    (distinctKeys children).Perm (distinctKeys children') := by
  obtain ⟨nodup, support⟩ := distinctKeysSpec children
  obtain ⟨nodup', support'⟩ := distinctKeysSpec children'
  apply List.perm_iff_count.mpr
  intro key
  simp only [nodup.count, nodup'.count, support, support', perm.mem_iff]

theorem counts_eq (perm : children.Perm children') :
    countStar children = countStar children' ∧ countKey children = countKey children' ∧
      countDistinct children = countDistinct children' :=
  ⟨perm.length_eq, (perm.filterMap id).length_eq, (distinctKeys_perm perm).length_eq⟩

/-! ### Independent permutations of JoinTrial inputs -/

theorem innerRows_perm (child : Key) (right : parents.Perm parents') :
    (innerRows child parents).Perm (innerRows child parents') := by
  simpa only [innerRows, hits, holds_eq3] using
    where_project_perm (fun parent : Parent => eq3 child parent.key)
      (fun parent => (child, some parent)) right

/-- A permutation cannot change whether the LEFT join must synthesize a padding row. -/
theorem leftRows_perm (child : Key) (right : parents.Perm parents') :
    (leftRows child parents).Perm (leftRows child parents') := by
  have rows := innerRows_perm child right
  unfold leftRows
  generalize innerRows child parents = before at rows ⊢
  generalize innerRows child parents' = after at rows ⊢
  cases before <;> cases after
  · exact .refl _
  · cases rows.nil_eq
  · cases rows.eq_nil
  · exact rows

theorem innerJoin_perm (left : children.Perm children') (right : parents.Perm parents') :
    (innerJoin children parents).Perm (innerJoin children' parents') :=
  flatMap_perm left (fun child => innerRows_perm child right)

theorem leftJoin_perm (left : children.Perm children') (right : parents.Perm parents') :
    (leftJoin children parents).Perm (leftJoin children' parents') :=
  flatMap_perm left (fun child => leftRows_perm child right)

theorem project_innerJoin_perm (project : Joined → β)
    (left : children.Perm children') (right : parents.Perm parents') :
    ((innerJoin children parents).map project).Perm ((innerJoin children' parents').map project) :=
  (innerJoin_perm left right).map project

theorem project_leftJoin_perm (project : Joined → β)
    (left : children.Perm children') (right : parents.Perm parents') :
    ((leftJoin children parents).map project).Perm ((leftJoin children' parents').map project) :=
  (leftJoin_perm left right).map project

theorem childOnly_joins_perm (left : children.Perm children') (right : parents.Perm parents') :
    (childOnly (innerJoin children parents)).Perm (childOnly (innerJoin children' parents')) ∧
    (childOnly (leftJoin children parents)).Perm (childOnly (leftJoin children' parents')) :=
  ⟨project_innerJoin_perm Prod.fst left right, project_leftJoin_perm Prod.fst left right⟩

theorem equal_counts_different_bags :
    ∃ first second : List Key,
      countStar first = countStar second ∧ countKey first = countKey second ∧
      countDistinct first = countDistinct second ∧ distinctKeys first = distinctKeys second ∧
      ¬ first.Perm second := by
  refine ⟨[none, some 1, some 1, some 2], [none, some 2, some 1, some 2],
    rfl, rfl, rfl, rfl, ?_⟩
  exact not_perm_iff_separating_payload.mpr ⟨some 1, by decide, by decide⟩

theorem childOnly_hides_padding :
    ∃ (keys : List Key) (right : List Parent),
      childOnly (leftJoin keys []) = childOnly (leftJoin keys right) ∧
      ¬ (leftJoin keys []).Perm (leftJoin keys right) := by
  refine ⟨[some 1], [⟨some 1, false⟩], rfl, fun perm => ?_⟩
  have same := perm.countP_eq (fun row => row.2.isNone)
  exact Nat.one_ne_zero same

theorem right_only_null : separatingPayload? ([] : List Key) [none] = some none := by decide

#print axioms perm_iff_countP
#print axioms perm_iff_multiplicity
#print axioms perm_iff_support_counts
#print axioms separatingPayload?
#print axioms separatingPayload_none_iff
#print axioms separatingPayload_some
#print axioms not_perm_iff_separating_payload
#print axioms where_project_perm
#print axioms flatMap_perm
#print axioms unionAll_perm
#print axioms distinctKeys_perm
#print axioms counts_eq
#print axioms innerRows_perm
#print axioms leftRows_perm
#print axioms innerJoin_perm
#print axioms leftJoin_perm
#print axioms project_innerJoin_perm
#print axioms project_leftJoin_perm
#print axioms childOnly_joins_perm
#print axioms equal_counts_different_bags
#print axioms childOnly_hides_padding
#print axioms right_only_null

end JoinTrial.BagObservation
