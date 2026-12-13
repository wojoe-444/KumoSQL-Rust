import ContainmentRules

namespace Containment

-- Concrete replay uses a single nullable integer column and the identity
-- projection. Compare every reported output multiplicity with evaluation
-- on the submitted database, then check the direction of the discrepancy.
abbrev Rows := List (Option Int)

-- Use the same equality instance as the polymorphic count and Within.
attribute [local instance high] instBEqOfDecidableEq

def agrees (q : Query) (rows result : Rows) : Bool :=
  (rows ++ result).all fun k => count (fun _ => rows) id id k q == result.count k

def witness (s : Mode) (x y : Query) (rows a b : Rows) : Bool :=
  agrees x rows a && agrees y rows b && excess s a b

theorem outside (op : Op) : merge op 0 0 = 0 := by cases op <;> rfl

theorem absent (q : Query) {rows : Rows} {k : Option Int} (h : k ∉ rows) :
    count (fun _ => rows) id id k q = 0 := by
  induction q with
  | combine op x y hx hy => rw [count, hx, hy, outside]
  | select i d p =>
    have zero : (rows.filter (passes (threshold id p))).count k = 0 :=
      List.count_eq_zero_of_not_mem (fun hk => h (List.mem_filter.mp hk).1)
    cases d <;> simp [count, project, distinct_count, seen, zero]

theorem agrees_iff (q : Query) (rows result : Rows) :
    agrees q rows result = true ↔
      ∀ k, count (fun _ => rows) id id k q = result.count k := by
  simp only [agrees, List.all_eq_true, beq_iff_eq]
  constructor
  · intro h k
    by_cases hk : k ∈ rows ++ result
    · exact h k hk
    · simp at hk
      rw [absent q hk.1, List.count_eq_zero_of_not_mem hk.2]
  · exact fun h k _ => h k

def Separated (s : Mode) (x y : Query) (rows a b : Rows) : Prop :=
  (∀ k, count (fun _ => rows) id id k x = a.count k) ∧
  (∀ k, count (fun _ => rows) id id k y = b.count k) ∧
  ¬ Within s a b ∧ ¬ Included s x y

theorem separate {s : Mode} {x y : Query} {rows a b : Rows}
    (h : witness s x y rows a b = true) : Separated s x y rows a b := by
  simp only [witness, Bool.and_eq_true, agrees_iff] at h
  obtain ⟨⟨ha, hb⟩, diff⟩ := h
  have bad : ¬ Within s a b := by rw [← no_excess, diff]; decide
  refine ⟨ha, hb, bad, fun inc => bad (fun k => ?_)⟩
  rw [← ha k, ← hb k]
  exact inc _ _ (fun _ => rows) id id k

#print axioms agrees_iff
#print axioms separate
end Containment
