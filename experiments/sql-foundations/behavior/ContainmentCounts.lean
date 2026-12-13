import Bags

/- Count observations in kumosql-prover/src/search.rs and containment.rs.
   Keys already reflect SQL grouping equality, including NULL. -/
namespace Containment

inductive Mode where
  | bag | set
  deriving DecidableEq

def seen : Mode → Nat → Nat
  | .bag, m => m
  | .set, m => min 1 m

theorem mono (s : Mode) {a b : Nat} (h : a ≤ b) : seen s a ≤ seen s b := by
  cases s <;> simp only [seen] <;> omega

theorem set_le (a b : Nat) : seen .set a ≤ seen .set b ↔ (0 < a → 0 < b) := by
  simp only [seen]; omega

variable {K : Type} [DecidableEq K]

def Within (s : Mode) (a b : List K) : Prop :=
  ∀ k, seen s (a.count k) ≤ seen s (b.count k)

theorem membership (a b : List K) :
    Within .set a b ↔ ∀ k ∈ a, k ∈ b := by
  simp only [Within, set_le, List.count_pos_iff]

theorem distinct_count (a : List K) (k : K) :
    (Bags.distinct [] a).count k = seen .set (a.count k) := by
  rw [Bags.first_only, seen]
  simp only [← List.count_pos_iff, List.count_nil]
  split <;> omega

theorem set_after_result (a b : List K) :
    Within .set a b ↔ Within .bag (Bags.distinct [] a) (Bags.distinct [] b) := by
  simp only [Within, distinct_count, seen]

theorem both_bags (a b : List K) :
    Within .bag a b ∧ Within .bag b a ↔ ∀ k, a.count k = b.count k := by
  exact ⟨fun h k => Nat.le_antisymm (h.1 k) (h.2 k),
    fun h => ⟨fun k => Nat.le_of_eq (h k), fun k => Nat.le_of_eq (h k).symm⟩⟩

-- Only left-hand keys need to be searched. Multiplicity is irrelevant
-- to a set comparison once the key occurs on both sides.
def excess (s : Mode) (a b : List K) : Bool :=
  match s with
  | .bag => a.any fun k => b.count k < a.count k
  | .set => a.any fun k => !b.contains k

theorem no_excess (s : Mode) (a b : List K) : excess s a b = false ↔ Within s a b := by
  cases s with
  | set => simp [excess, List.any_eq_false, membership]
  | bag =>
    simp only [excess, List.any_eq_false, decide_eq_true_eq, Nat.not_lt, Within, seen]
    constructor
    · intro h k
      by_cases hk : k ∈ a
      · exact h k hk
      · rw [List.count_eq_zero_of_not_mem hk]; exact Nat.zero_le _
    · exact fun h k _ => h k

inductive Comparison where
  | equal | sub (s : Mode)

def differs (cmp : Comparison) (m n : Nat) (a b : List K) : Bool :=
  m != n || match cmp with
    | .equal => excess .bag a b || excess .bag b a
    | .sub s => excess s a b

def Matches (cmp : Comparison) (m n : Nat) (a b : List K) : Prop :=
  m = n ∧ match cmp with
    | .equal => ∀ k, a.count k = b.count k
    | .sub s => Within s a b

theorem comparison (cmp : Comparison) (m n : Nat) (a b : List K) :
    differs cmp m n a b = false ↔ Matches cmp m n a b := by
  cases cmp <;> simp [differs, Matches, no_excess, both_bags]

theorem refuted {cmp : Comparison} {m n : Nat} {a b : List K}
    (h : differs cmp m n a b = true) : ¬ Matches cmp m n a b := by
  rw [← comparison, h]; decide

-- Applying DISTINCT to the input of LIMIT would be unsound.
example : Bags.distinct [] (Bags.page [1, 1, 2] 0 2) ≠
    Bags.page (Bags.distinct [] [1, 1, 2]) 0 2 := by decide

example : Within .set [1, 1] [1] ∧ ¬ Within .bag [1, 1] [1] := by
  rw [← no_excess, ← no_excess]; decide

#print axioms set_after_result
#print axioms both_bags
#print axioms comparison
#print axioms refuted
end Containment
