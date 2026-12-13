import ExactSupport

namespace ExactPoly
open Lean.Grind
attribute [local instance] Ring.intCast
variable {R : Type} [CommRing R]

def strict (f : R → R → R) (a b : Option R) : Option R :=
  a.bind fun x => b.map (f x)

def sql (row : Nat → Option R) : Term → Option R
  | .lit z => some (Int.cast z)
  | .atom i => row i
  | .neg x => (sql row x).map Neg.neg
  | .add x y => strict (· + ·) (sql row x) (sql row y)
  | .sub x y => strict (· - ·) (sql row x) (sql row y)
  | .mul x y => strict (· * ·) (sql row x) (sql row y)

-- INT64 < NUMERIC < BIGNUMERIC, with integer literals at rank 0.
def rank (k : Nat → Nat) : Term → Nat
  | .lit _ => 0
  | .atom i => k i
  | .neg x => rank k x
  | .add x y | .sub x y | .mul x y => max (rank k x) (rank k y)

theorem rank_le (k : Nat → Nat) (x : Term) (n : Nat) :
    rank k x ≤ n ↔ ∀ i ∈ support x, k i ≤ n := by
  induction x <;> simp [rank, support, Nat.max_le, *] <;> grind

omit [CommRing R] in
theorem strict_if (f : R → R → R) (a b : R) (u v : Bool) :
    strict f (if u then some a else none) (if v then some b else none) =
      if u && v then some (f a b) else none := by
  cases u <;> cases v <;> rfl

theorem sql_eq (row : Nat → Option R) (x : Term) :
    sql row x = if (support x).all (fun i => (row i).isSome)
      then some (eval (fun i => (row i).getD 0) x) else none := by
  induction x with
  | lit => rfl
  | atom i => simp [sql, support, eval]; cases row i <;> rfl
  | neg x ih => rw [sql, ih, support, eval]; split <;> rfl
  | _ => simp only [sql, support, List.all_append, eval, *, strict_if]

def Equivalent (x y : Term) : Prop :=
  ∀ (R : Type) [CommRing R] (row : Nat → Option R) (k : Nat → Nat),
    (sql row x, rank k x) = (sql row y, rank k y)

theorem equivalent_of {x y : Term}
    (hs : ∀ i, i ∈ support x ↔ i ∈ support y)
    (he : ∀ (R : Type) [CommRing R] (ρ : Nat → R), eval ρ x = eval ρ y) :
    Equivalent x y := by
  intro R _ row k
  have hk : rank k x = rank k y := by
    apply Nat.le_antisymm
    · rw [rank_le]; simp only [hs]; exact (rank_le ..).mp (Nat.le_refl _)
    · rw [rank_le]; simp only [← hs]; exact (rank_le ..).mp (Nat.le_refl _)
  simp only [sql_eq, List.all_eq_true, hs, he, hk]

-- Any lost dependency gives a counterexample, even for integer columns.
theorem necessary {x y : Term} (h : Equivalent x y) (i : Nat) :
    i ∈ support x ↔ i ∈ support y := by
  let row := fun j : Nat => if j = i then none else some (0 : Int)
  have eq := congrArg Prod.fst (h Int row (fun _ => 0))
  have present (t : Term) : (sql row t).isSome = true ↔ i ∉ support t := by
    rw [sql_eq]
    simp [List.all_eq_true, row]
    grind
  change sql row x = sql row y at eq
  have : i ∉ support x ↔ i ∉ support y := by rw [← present, ← present, eq]
  grind only

def check (x y : Term) : Bool :=
  (support x).all (support y).contains &&
  (support y).all (support x).contains &&
  vanishes (expand (.sub x y))

theorem sound {x y : Term} (h : check x y = true) : Equivalent x y := by
  simp [check] at h
  exact equivalent_of (fun i => ⟨h.1.1 i, h.1.2 i⟩) (fun _ _ ρ => difference_zero ρ h.2)

theorem projection {x y : Term} (h : Equivalent x y)
    (rows : List (Nat → Option R)) (k : Nat → Nat) :
    rows.map (fun row => (sql row x, rank k x)) =
    rows.map (fun row => (sql row y, rank k y)) :=
  List.map_congr_left fun row _ => h R row k

-- A sum-of-products rendering. Rust can additionally reorder factors and
-- use subtraction. Its actual ASTs are checked directly with 'sound'.
def factors : Mono → Term
  | [] => .lit 1
  | i :: is => .mul (.atom i) (factors is)

def render : Poly → Term
  | [] => .lit 0
  | (m, c) :: ps => .add (.mul (factors m) (.lit c)) (render ps)

theorem support_factors (m : Mono) : support (factors m) = m := by
  induction m <;> simp [factors, support, *]

theorem support_render (p : Poly) : support (render p) = atoms p := by
  induction p with
  | nil => rfl
  | cons a ps ih => cases a; simp [render, support, support_factors, ih]

theorem eval_factors (ρ : Nat → R) (m : Mono) : eval ρ (factors m) = word ρ m := by
  induction m <;> simp [factors, word, eval, *] <;> grind

theorem eval_render (ρ : Nat → R) (p : Poly) : eval ρ (render p) = total ρ p := by
  induction p with
  | nil => simp only [render, eval, total]; grind
  | cons a ps ih => cases a; simp [render, eval, total, eval_factors, ih]

theorem normalize (x : Term) (ids : Mono)
    (h : ∀ i, i ∈ ids ↔ i ∈ missing (expand x)) :
    Equivalent x (render (restore (expand x) ids)) := by
  apply equivalent_of
  · intro i; rw [support_render, mem_restore _ _ h, mem_expand]
  · intro R _ ρ; rw [eval_render, total_restore, total_expand]

example : ¬ Equivalent (.sub (.atom 0) (.atom 0)) (.lit 0) := by
  intro h
  have := necessary h 0
  simp [support] at this

#print axioms normalize
#print axioms necessary
#print axioms sound
#print axioms projection
end ExactPoly
