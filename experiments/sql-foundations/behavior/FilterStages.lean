import RustFilter
import ContainmentFilter

namespace FilterRule
open Containment

/-- When a SELECT has a LIMIT or a pipe, the suffix can be an
    arbitrary row transform. It must see the original multiplicities. -/
def observe {K : Type} [DecidableEq K] (selectRoot limited piped : Bool)
    (xs : List K) (suffix : List K → List K) :=
  let finish := if limited || piped then suffix else id
  match placement selectRoot limited piped with
  | .unchanged => finish xs
  | .early => finish (Bags.distinct [] xs)
  | .trailing => Bags.distinct [] (finish xs)

theorem placement_iff (selectRoot limited piped : Bool) :
    placement selectRoot limited piped =
      if selectRoot then (if limited || piped then .trailing else .early) else .unchanged := by
  cases selectRoot <;> cases limited <;> cases piped <;> decide

theorem preserves_membership {K : Type} [DecidableEq K] (selectRoot limited piped : Bool)
    (xs : List K) (suffix : List K → List K) (k : K) :
    seen .set ((observe selectRoot limited piped xs suffix).count k) =
      seen .set (((if limited || piped then suffix else id) xs).count k) := by
  cases selectRoot <;> cases limited <;> cases piped <;>
    simp [observe,placement_iff,distinct_count,seen]

/-- Equality of transformed result bags suffices for inclusion of
    original sets even when the two roots have different wrappers. -/
theorem distinct_equality {K : Type} [DecidableEq K] (a b c d e f : Bool)
    (xs ys : List K) (left right : List K → List K)
    (eq : ∀ k, (observe a b c xs left).count k = (observe d e f ys right).count k) :
    Within .set ((if b || c then left else id) xs) ((if e || f then right else id) ys) := by
  intro k
  rw [← preserves_membership a, ← preserves_membership d e f, eq]
  exact Nat.le_refl _

def Item.calls : Item → Calls
  | .expr xs => xs
  | .star rs => rs.flatten
  | .qualified base rs => base ++ rs.flatten

def calls (r : Root) :=
  r.projection.flatMap Item.calls ++ r.having.getD [] ++ r.qualify.getD []

theorem item_calls (i : Item) (p : Call → Bool) :
    checksItem p i = i.calls.any p := by
  cases i <;> simp [checksItem, Item.calls, List.any_flatten]

theorem all_clauses (r : Root) (p : Call → Bool) :
    checksRoot r p = (calls r).any p := by
  cases r with
  | mk g items h q =>
    cases h <;> cases q <;> simp [calls, checksRoot, List.any_flatMap, ← item_calls, Bool.or_assoc]

theorem count_groups (r : Root) (hit : ⟨"COUNT",false⟩ ∈ calls r) : groups r = true := by
  rw [groups,all_clauses]
  exact Bool.or_eq_true_iff.mpr (.inr (List.any_eq_true.mpr ⟨_,hit,by decide⟩))

theorem window_guard (r : Root) (c : Call) (hit : c ∈ calls r) (over : c.over = true) :
    windows r = true := by
  rw [windows,all_clauses]
  exact List.any_eq_true.mpr ⟨c,hit,over⟩

theorem monotone_iff (g w : Bool) (k : Kind) :
    monotone g w k = true ↔
      (k = .whereSlot ∧ g = false ∧ w = false) ∨
      (k = .having ∧ w = false) ∨ k = .qualify := by
  cases k <;> cases g <;> cases w <;> decide

#print axioms placement_iff
#print axioms preserves_membership
#print axioms distinct_equality
#print axioms item_calls
#print axioms all_clauses
#print axioms count_groups
#print axioms window_guard
#print axioms monotone_iff
end FilterRule
