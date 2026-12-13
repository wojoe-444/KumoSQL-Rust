import Std

/- Exact arithmetic in kumosql-prover/src/exact.rs, after classification and
   interning. The arithmetic laws are conditional on exact evaluation. -/
namespace ExactPoly
open Lean.Grind
attribute [local instance] Ring.intCast
variable {R : Type} [CommRing R]

inductive Term where
  | lit (z : Int)
  | atom (id : Nat)
  | neg (x : Term)
  | add (x y : Term)
  | sub (x y : Term)
  | mul (x y : Term)

def eval (ρ : Nat → R) : Term → R
  | .lit z => Int.cast z
  | .atom i => ρ i
  | .neg x => -eval ρ x
  | .add x y => eval ρ x + eval ρ y
  | .sub x y => eval ρ x - eval ρ y
  | .mul x y => eval ρ x * eval ρ y

abbrev Mono := List Nat
abbrev Poly := List (Mono × Int)

def word (ρ : Nat → R) : Mono → R
  | [] => 1
  | i :: is => ρ i * word ρ is

def total (ρ : Nat → R) : Poly → R
  | [] => 0
  | (m, c) :: ps => word ρ m * Int.cast c + total ρ ps

-- Like the Rust map, an update keeps the key even at coefficient zero.
def bump (m : Mono) (c : Int) : Poly → Poly
  | [] => [(m, c)]
  | (n, d) :: ps =>
    if m = n then (m, c + d) :: ps else (n, d) :: bump m c ps

def plus (p : Poly) : Poly → Poly
  | [] => p
  | (m, c) :: qs => bump m c (plus p qs)

def opposite (p : Poly) : Poly := p.map fun (m, c) => (m, -c)

-- Structural recursion keeps the certificate reducible in the kernel.
def place (i : Nat) : Mono → Mono
  | [] => [i]
  | j :: js => if i ≤ j then i :: j :: js else j :: place i js

def sort : Mono → Mono
  | [] => []
  | i :: is => place i (sort is)

theorem place_perm (i : Nat) (m : Mono) : (place i m).Perm (i :: m) := by
  induction m with
  | nil => exact .refl _
  | cons j js ih =>
    rw [place]
    split
    · exact .refl _
    · exact (ih.cons j).trans (.swap i j js)

theorem sort_perm (m : Mono) : (sort m).Perm m := by
  induction m with
  | nil => exact .refl _
  | cons i is ih => exact (place_perm i (sort is)).trans (ih.cons i)

def scale (m : Mono) (c : Int) (p : Poly) : Poly :=
  p.map fun (n, d) => (sort (m ++ n), c * d)

def times (p : Poly) : Poly → Poly
  | [] => []
  | (m, c) :: qs => plus (times p qs) (scale m c p)

def expand : Term → Poly
  | .lit z => [([], z)]
  | .atom i => [([i], 1)]
  | .neg x => opposite (expand x)
  | .add x y => plus (expand x) (expand y)
  | .sub x y => plus (expand x) (opposite (expand y))
  | .mul x y => times (expand x) (expand y)

variable (ρ : Nat → R)

theorem word_perm {m n : Mono} (h : m.Perm n) : word ρ m = word ρ n := by
  induction h with
  | nil => rfl
  | cons _ _ ih => simp only [word, ih]
  | swap => simp only [word]; grind
  | trans _ _ ih jk => exact ih.trans jk

theorem word_append (m n : Mono) : word ρ (m ++ n) = word ρ m * word ρ n := by
  induction m <;> simp [word, *, Semiring.mul_assoc, Semiring.one_mul]

theorem total_bump (m : Mono) (c : Int) (p : Poly) :
    total ρ (bump m c p) = word ρ m * Int.cast c + total ρ p := by
  induction p with
  | nil => rfl
  | cons a ps ih =>
    obtain ⟨n, d⟩ := a
    simp only [bump]
    split
    · subst n; simp only [total]; grind
    · simp only [total, ih]; grind

theorem total_plus (p q : Poly) : total ρ (plus p q) = total ρ p + total ρ q := by
  induction q <;> simp [plus, total_bump, total, *] <;> grind

theorem total_opposite (p : Poly) : total ρ (opposite p) = -total ρ p := by
  induction p <;> simp [opposite, total] at * <;> grind

theorem total_scale (m : Mono) (c : Int) (p : Poly) :
    total ρ (scale m c p) = word ρ m * Int.cast c * total ρ p := by
  induction p with
  | nil => simp [scale, total, Semiring.mul_zero]
  | cons a ps ih =>
    obtain ⟨n, d⟩ := a
    change total ρ ((sort (m ++ n), c * d) :: scale m c ps) = _
    rw [total, word_perm ρ (sort_perm _), word_append, ih, total]
    grind

theorem total_times (p q : Poly) : total ρ (times p q) = total ρ p * total ρ q := by
  induction q <;> simp [times, total_plus, total_scale, total, *] <;> grind

theorem total_expand (x : Term) : total ρ (expand x) = eval ρ x := by
  induction x <;> simp only [expand, eval, total_plus, total_times, total_opposite,
    total, word, *] <;> grind

def vanishes (p : Poly) := p.all fun t => t.2 == 0

theorem total_zero {p : Poly} (h : vanishes p = true) : total ρ p = 0 := by
  induction p with
  | nil => rfl
  | cons a ps ih =>
    obtain ⟨m, c⟩ := a
    simp only [vanishes, List.all_cons, Bool.and_eq_true, beq_iff_eq] at h
    rw [total, h.1, ih h.2]
    grind

theorem difference_zero {x y : Term} (h : vanishes (expand (.sub x y)) = true) :
    eval ρ x = eval ρ y := by
  have hz := total_zero ρ h
  rw [total_expand, eval] at hz
  grind

#print axioms total_expand
#print axioms difference_zero
end ExactPoly
