import Sentinel

namespace Sentinel
open Sqlx List

/-- Locate the first exact match, retaining both sides. -/
def cut (k : Bytes) : Bytes → Option (Bytes × Bytes)
  | [] => if k.isEmpty then some ([],[]) else none
  | x :: xs =>
    if k.isPrefixOf (x :: xs) then some ([], (x :: xs).drop k.length)
    else (cut k xs).map fun (a,b) => (x :: a,b)

theorem cut_sound (k text a b : Bytes) (h : cut k text = some (a,b)) :
    text = a ++ (k ++ b) := by
  induction text generalizing a with
  | nil =>
    cases k <;> simp [cut] at h
    simp [h]
  | cons x xs ih =>
    rw [cut] at h
    split at h
    · rename_i found
      obtain ⟨t,eq⟩ := isPrefixOf_iff_prefix.mp found
      simp [← eq] at h
      simp [← eq, ← h.1, ← h.2]
    · cases e : cut k xs with
      | none => simp [e] at h
      | some pair =>
        obtain ⟨l,r⟩ := pair
        simp [e] at h
        rw [← h.1, ih l (by rw [e,h.2]), cons_append]

theorem cut_none (k text : Bytes) : cut k text = none ↔ ¬ k <:+: text := by
  constructor
  · rintro absent ⟨a,b,rfl⟩
    rw [append_assoc] at absent
    induction a with
    | nil =>
      cases k <;> cases b <;> simp [cut] at absent
    | cons x xs ih =>
      simp only [cons_append, cut] at absent
      split at absent
      · contradiction
      · exact ih (by simpa using absent)
  · intro free
    cases h : cut k text with
    | none => rfl
    | some pair =>
      obtain ⟨a,b⟩ := pair
      exact False.elim (free ⟨a,b, by rw [cut_sound _ _ _ _ h, append_assoc]⟩)

def uniqueAt (k text l r : Bytes) :=
  text = l ++ (k ++ r) ∧
  ∀ a b, text = a ++ (k ++ b) → a = l ∧ b = r

/-- Reject a missing key or a second non-overlapping occurrence. -/
def once (k text : Bytes) : Option (Bytes × Bytes) := do
  let (a,b) ← cut k text
  if (cut k b).isSome then none else some (a,b)

theorem once_unique (k text l r : Bytes) (nonempty : k ≠ [])
    (unique : uniqueAt k text l r) : once k text = some (l,r) := by
  have first : cut k text = some (l,r) := by
    cases h : cut k text with
    | none =>
      exact False.elim ((cut_none _ _).mp h ⟨l,r, by rw [unique.1, append_assoc]⟩)
    | some pair =>
      obtain ⟨a,b⟩ := pair
      have e := unique.2 a b (cut_sound _ _ _ _ h)
      rw [e.1,e.2]
  have last : cut k r = none := by
    apply (cut_none _ _).mpr
    rintro ⟨a,b,eq⟩
    have he := (unique.2 (l ++ k ++ a) b (by simp [unique.1, ← eq])).1
    have := congrArg List.length he
    have := List.length_pos_iff.mpr nonempty
    simp only [List.length_append] at *
    omega
  simp [once,first,last]

/-- Skip exactly the ordinals whose interiors occur in the source. -/
def choose (src : Bytes) (start : Nat) : Nat → Nat
  | 0 => start
  | f+1 => if (cut (core start) src).isSome then choose src (start+1) f else start

private theorem choose_spec (src : Bytes) (start fuel : Nat) (pool : List Bytes)
    (includes : ∀ i ≥ start, core i <:+: src → core i ∈ pool)
    (bound : pool.length ≤ fuel) :
    start ≤ choose src start fuel ∧ ¬ core (choose src start fuel) <:+: src ∧
      ∀ i, start ≤ i → i < choose src start fuel → core i <:+: src := by
  induction fuel generalizing start pool with
  | zero =>
    have empty : pool = [] := List.eq_nil_of_length_eq_zero (by omega)
    simp only [choose]
    exact ⟨(Nat.le_refl _), fun h => by simpa [empty] using includes start (Nat.le_refl _) h, by omega⟩
  | succ f ih =>
    rw [choose]
    split
    · rename_i h
      have used : core start <:+: src := by
        apply Classical.byContradiction
        intro bad
        rw [(cut_none _ _).mpr bad] at h
        contradiction
      have mem := includes start (Nat.le_refl _) used
      have shorter : (pool.erase (core start)).length ≤ f := by
        rw [length_erase_of_mem mem]
        omega
      obtain ⟨ge,free,skipped⟩ := ih (start+1) _ (by
        intro i later hit
        apply List.mem_erase_of_ne _ |>.mpr (includes i (by omega) hit)
        intro same
        have : i = start := names.unique same
        omega) shorter
      refine ⟨by omega,free,?_⟩
      intro i a b
      by_cases e : i = start
      · exact e.symm ▸ used
      · exact skipped i (by omega) b
    · rename_i h
      exact ⟨(Nat.le_refl _), (cut_none _ _).mp (by simpa using h), by omega⟩

def fresh (src : Bytes) (start : Nat) := choose src start ((src.length+1)*(src.length+1))

theorem fresh_spec (src : Bytes) (start : Nat) :
    start ≤ fresh src start ∧ ¬ core (fresh src start) <:+: src ∧
      ∀ i, start ≤ i → i < fresh src start → core i <:+: src := by
  apply choose_spec src start _ (substrings src)
  · rintro i _ ⟨l,r,eq⟩
    rw [← eq]
    exact substring_mem l _ r
  · have total (xs : List Nat) (n : Nat) : (xs.map fun _ => n).sum = xs.length * n := by
      induction xs <;> simp_all [Nat.add_mul, Nat.add_comm]
    simp [substrings, length_flatMap, total]

#print axioms fresh_spec
#print axioms once_unique
end Sentinel
