import ExactPolynomial

namespace ExactPoly

def support : Term → List Nat
  | .lit _ => []
  | .atom i => [i]
  | .neg x => support x
  | .add x y | .sub x y | .mul x y => support x ++ support y

def atoms (p : Poly) := p.flatMap Prod.fst

@[simp] theorem atoms_cons (m : Mono) (c : Int) (ps : Poly) :
    atoms ((m, c) :: ps) = m ++ atoms ps := rfl

@[simp] theorem atoms_nil : atoms [] = [] := rfl

theorem mem_bump (i : Nat) (m : Mono) (c : Int) (p : Poly) :
    i ∈ atoms (bump m c p) ↔ i ∈ m ∨ i ∈ atoms p := by
  induction p with
  | nil => simp [bump]
  | cons a ps ih =>
    obtain ⟨n, d⟩ := a
    simp only [bump]
    split <;> simp [*] <;> grind

theorem mem_plus (i : Nat) (p q : Poly) :
    i ∈ atoms (plus p q) ↔ i ∈ atoms p ∨ i ∈ atoms q := by
  induction q with
  | nil => simp [plus]
  | cons a qs ih => cases a; simp [plus, mem_bump, ih]; grind only

theorem mem_opposite (i : Nat) (p : Poly) :
    i ∈ atoms (opposite p) ↔ i ∈ atoms p := by
  simp [opposite, atoms, List.flatMap_map]

theorem mem_scale (i : Nat) (m : Mono) (c : Int) (p : Poly) :
    i ∈ atoms (scale m c p) ↔ (i ∈ m ∧ p ≠ []) ∨ i ∈ atoms p := by
  induction p with
  | nil => simp [scale]
  | cons a ps ih =>
    obtain ⟨n, d⟩ := a
    change i ∈ atoms ((sort (m ++ n), c * d) :: scale m c ps) ↔ _
    simp [ih, (sort_perm (m ++ n)).mem_iff]
    grind only

theorem mem_times (i : Nat) (p q : Poly) :
    i ∈ atoms (times p q) ↔ (i ∈ atoms p ∧ q ≠ []) ∨ (i ∈ atoms q ∧ p ≠ []) := by
  induction q with
  | nil => simp [times]
  | cons a qs ih => cases a; simp [times, mem_plus, mem_scale, ih]; grind only

theorem bump_ne (m : Mono) (c : Int) (p : Poly) : bump m c p ≠ [] := by
  cases p <;> simp [bump] <;> split <;> simp

@[simp] theorem plus_nil (p q : Poly) : plus p q = [] ↔ p = [] ∧ q = [] := by
  cases q <;> simp [plus, bump_ne]

theorem expand_ne (x : Term) : expand x ≠ [] := by
  induction x with
  | mul x y hx hy =>
    simp only [expand]
    cases h : expand y with
    | nil => contradiction
    | cons => simp [times, scale, hx]
  | _ => simp [expand, opposite, *]

theorem mem_expand (i : Nat) (x : Term) : i ∈ atoms (expand x) ↔ i ∈ support x := by
  induction x <;> simp [support, expand, mem_plus, mem_opposite, mem_times, expand_ne, *]

-- Collect uncovered factors into a single zero product. Sorting and deduplication
-- can use any key, provided they preserve membership.
def kept (p : Poly) : Poly := p.filter fun t => t.2 != 0

def missing (p : Poly) := (atoms p).filter fun i => !(atoms (kept p)).contains i

def restore (p : Poly) (ids : Mono) : Poly :=
  if ids.isEmpty then kept p else (ids, 0) :: kept p

theorem mem_kept {i : Nat} {p : Poly} (h : i ∈ atoms (kept p)) : i ∈ atoms p := by
  obtain ⟨t, ht, hi⟩ := List.mem_flatMap.mp h
  exact List.mem_flatMap.mpr ⟨t, (List.mem_filter.mp ht).1, hi⟩

theorem mem_restore (p : Poly) (ids : Mono)
    (h : ∀ i, i ∈ ids ↔ i ∈ missing p) (i : Nat) :
    i ∈ atoms (restore p ids) ↔ i ∈ atoms p := by
  have hm := h i
  simp [missing] at hm
  have hk : i ∈ atoms (kept p) → i ∈ atoms p := mem_kept
  cases ids <;> simp [restore] at * <;> grind

open Lean.Grind
variable {R : Type} [CommRing R] (ρ : Nat → R)

theorem total_kept (p : Poly) : total ρ (kept p) = total ρ p := by
  induction p with
  | nil => rfl
  | cons a ps ih =>
    obtain ⟨m, c⟩ := a
    by_cases h : c = 0 <;> simp [kept, h, total] at * <;> grind

theorem total_restore (p : Poly) (ids : Mono) :
    total ρ (restore p ids) = total ρ p := by
  cases ids <;> simp [restore, total, total_kept] <;> grind

#print axioms mem_expand
#print axioms mem_restore
#print axioms total_restore
end ExactPoly
