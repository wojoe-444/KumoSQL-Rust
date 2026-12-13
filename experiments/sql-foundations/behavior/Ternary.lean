import NullTruth
import Bags
import Aggregates

/- Ternary partitioning and verified filter differences on arbitrary
   finite bags of rows. Each predicate is total and deterministic. -/
namespace Ternary
open JoinTrial.NullTruth

variable {α β : Type}

def yes (p : α → Truth) (xs : List α) := xs.filter (fun x => holds (p x))
def no (p : α → Truth) (xs : List α) := xs.filter (fun x => holds (not3 (p x)))
def missing (p : α → Truth) (xs : List α) := xs.filter (fun x => decide (p x = .unknown))
def other (p : α → Truth) (xs : List α) := xs.filter (fun x => !holds (p x))
def branches (p : α → Truth) (xs : List α) := yes p xs ++ no p xs ++ missing p xs

theorem merged (p : α → Truth) (xs : List α) :
    (no p xs ++ missing p xs).Perm (other p xs) := by
  have h := List.filter_append_perm (fun x => holds (not3 (p x))) (other p xs)
  unfold other at h
  rw [List.filter_filter, List.filter_filter] at h
  have a : (fun x => holds (not3 (p x)) && !holds (p x)) =
      (fun x => holds (not3 (p x))) := by
    funext x; cases p x <;> rfl
  have b : (fun x => !holds (not3 (p x)) && !holds (p x)) =
      (fun x => decide (p x = .unknown)) := by
    funext x; cases p x <;> rfl
  rw [a,b] at h
  exact h

theorem partition (p : α → Truth) (xs : List α) : (branches p xs).Perm xs := by
  unfold branches
  rw [List.append_assoc]
  exact ((merged p xs).append_left _).trans (List.filter_append_perm _ _)

theorem project (p : α → Truth) (xs : List α) (f : α → β) :
    ((yes p xs).map f ++ (no p xs).map f ++ (missing p xs).map f).Perm (xs.map f) := by
  simpa [branches] using (partition p xs).map f

theorem reorder (parts : List (List α)) (reordered : List (List α))
    (h : parts.Perm reordered) : parts.flatten.Perm reordered.flatten := h.flatten

theorem distinct [DecidableEq β] (p : α → Truth) (xs : List α) (key : α → β) :
    (Bags.distinct [] ((branches p xs).map key)).Perm (Bags.distinct [] (xs.map key)) := by
  apply List.perm_iff_count.mpr
  intro k
  have mem : k ∈ (branches p xs).map key ↔ k ∈ xs.map key :=
    ((partition p xs).map key).mem_iff
  simp only [Bags.first_only, mem]

theorem counts (p : α → Truth) (xs : List α) :
    (yes p xs).length + (no p xs).length + (missing p xs).length = xs.length := by
  simpa [branches, Nat.add_assoc] using (partition p xs).length_eq

/-- Every branch emits one non-NULL COUNT, including on empty input.
    The sum of those counts and each of its prefixes fit whenever COUNT(*) fits. -/
theorem sum_counts (p : α → Truth) (xs : List α) (fits : xs.length ≤ 9223372036854775807) :
    Aggregates.sum64 [some (yes p xs).length, some (no p xs).length,
      some (missing p xs).length] = .value xs.length := by
  have := counts p xs
  apply (Aggregates.sum_value _ _).mpr
  simp [Aggregates.safeFrom, Aggregates.fits]
  omega

/-- Dropping the NULL branch is sound exactly on inputs without UNKNOWN. -/
theorem drop_iff (p : α → Truth) (xs : List α) :
    (yes p xs ++ no p xs).Perm xs ↔ ∀ x ∈ xs, p x ≠ .unknown := by
  have empty : missing p xs = [] ↔ ∀ x ∈ xs, p x ≠ .unknown := by
    simp [missing, List.filter_eq_nil_iff]
  rw [← empty]
  constructor
  · intro h
    have len := h.length_eq
    rw [List.length_append] at len
    have := counts p xs
    apply List.length_eq_zero_iff.mp
    omega
  · intro h
    simpa [branches, h] using partition p xs

theorem duplicate_iff (p : α → Truth) (xs : List α) :
    (branches p xs ++ yes p xs).Perm xs ↔ yes p xs = [] := by
  constructor
  · intro h
    have len := h.length_eq
    rw [List.length_append, (partition p xs).length_eq] at len
    exact List.length_eq_zero_iff.mp (by omega)
  · intro h
    simpa [h] using partition p xs

theorem lost_duplicates_iff [DecidableEq β] (p : α → Truth) (xs : List α) (key : α → β) :
    (Bags.distinct [] ((branches p xs).map key)).Perm (xs.map key) ↔
      ∀ k, (xs.map key).count k ≤ 1 := by
  rw [List.perm_iff_count]
  apply forall_congr'
  intro k
  rw [(distinct p xs key).count_eq, Bags.first_only]
  simp only [← List.count_pos_iff, List.count_nil]
  split <;> omega

/-- The masked filter check in difference_surface.rs. The cover
    predicate being UNKNOWN leaves the row subject to the check. -/
def covers (l r s : Truth) := (holds l && !holds s) == (holds r && !holds s)

theorem covers_iff (l r s : Truth) :
    covers l r s = true ↔ (holds l ≠ holds r → s = .isTrue) := by
  cases l <;> cases r <;> cases s <;> decide

theorem off_surface (l r s : α → Truth) (xs : List α)
    (verified : ∀ x ∈ xs, covers (l x) (r x) (s x) = true)
    (clear : yes s xs = []) : yes l xs = yes r xs := by
  unfold yes at *
  apply List.filter_congr
  intro x hx
  apply Decidable.byContradiction
  intro different
  have := (covers_iff _ _ _).mp (verified x hx) different
  exact List.filter_eq_nil_iff.mp clear x hx (by rw [this]; rfl)

inductive Comparison where
  | null | lt | eq | gt | unordered
  deriving DecidableEq

def lt3 : Comparison → Truth
  | .null => .unknown
  | .lt => .isTrue
  | _ => .isFalse

def ge3 : Comparison → Truth
  | .null => .unknown
  | .gt | .eq => .isTrue
  | _ => .isFalse

theorem invert_iff (c : Comparison) :
    not3 (lt3 c) = ge3 c ↔ c ≠ .unordered := by cases c <;> decide

/-- The unsafe negation loses precisely the unordered occurrences.
    No assumption is needed about the frequency of NULLs or NaNs. -/
theorem nan_gap (cmp : α → Comparison) (xs : List α) :
    (no (lt3 ∘ cmp) xs).length =
      (yes (ge3 ∘ cmp) xs).length + (xs.filter (fun x => decide (cmp x = .unordered))).length := by
  unfold no yes
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    cases h : cmp x <;>
      simp only [List.filter_cons, Function.comp_apply, h, lt3, ge3, holds, not3] at * <;>
      simp at * <;> omega

/-- A structurally recursive sort for kernel reduction on small observations. -/
def insertId (x : Nat) : List Nat → List Nat
  | [] => [x]
  | y :: ys => if x ≤ y then x :: y :: ys else y :: insertId x ys

theorem insert_perm (x : Nat) (xs : List Nat) : List.Perm (insertId x xs) (x :: xs) := by
  induction xs with
  | nil => exact .refl _
  | cons y ys ih =>
    rw [insertId]
    split
    · exact .refl _
    · exact (List.Perm.cons y ih).trans (.swap _ _ _)

def sortedIds (xs : List Nat) := xs.foldr insertId []

theorem sorted_perm (xs : List Nat) : List.Perm (sortedIds xs) xs := by
  induction xs with
  | nil => exact .refl _
  | cons x xs ih => exact (insert_perm x _).trans (.cons x ih)

/-- Compare the three base variants, then the eleven structural rules
    in lean_partition_replay order. Group IDs preserve full typed rows.
    Each safe rewrite must recover the unpartitioned bag. -/
def replay (xs : List (Nat × Comparison)) : List (List Nat) :=
  let p := fun x : Nat × Comparison => lt3 x.2
  let ids := fun rows : List (Nat × Comparison) => sortedIds (rows.map Prod.fst)
  let pos := yes p xs
  let neg := no p xs
  let nul := missing p xs
  let normal := ids xs
  let unique := sortedIds (Bags.distinct [] (xs.map Prod.fst))
  let gt := xs.filter fun x => decide (x.2 = .gt)
  let ge := yes (fun x => ge3 x.2) xs
  [ids (branches p xs), unique, [xs.length],
   ids (pos ++ neg), unique, ids (pos ++ gt ++ nul), ids (xs ++ pos),
   ids (pos ++ ge ++ nul), normal, ids (pos ++ other p xs),
   normal, normal, normal, normal]

#print axioms merged
#print axioms partition
#print axioms project
#print axioms reorder
#print axioms distinct
#print axioms counts
#print axioms sum_counts
#print axioms drop_iff
#print axioms duplicate_iff
#print axioms lost_duplicates_iff
#print axioms covers_iff
#print axioms off_surface
#print axioms invert_iff
#print axioms nan_gap
#print axioms sorted_perm
end Ternary
