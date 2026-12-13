import NullTruth

/- Runtime semantics for already typed expressions. The outcomes in
   unselected branches describe what would happen if they were forced.
   Analysis and coercion of all branches happen before this model. -/
namespace ConditionalEval
open JoinTrial.NullTruth

inductive Failure where
  | runtime | unsupported | analysis
  deriving DecidableEq

inductive Result (α : Type) where
  | val (x : α)
  | null
  | fail (e : Failure)
  deriving DecidableEq

variable {α β : Type}

def choose (guard : Result Bool) (yes no : Result α) : Result α :=
  match guard with
  | .val true => yes
  | .fail e => .fail e
  | _ => no

abbrev Branch (α : Type) := Result Bool × Result α

def searched : List (Branch α) → Result α → Result α
  | [], other => other
  | (c, v) :: bs, other => choose c v (searched bs other)

def skip (b : Branch α) : Bool :=
  match b.1 with
  | .null | .val false => true
  | _ => false

theorem bypass (bs : List (Branch α)) (tail : List (Branch α)) (other : Result α)
    (h : ∀ b ∈ bs, skip b = true) :
    searched (bs ++ tail) other = searched tail other := by
  induction bs with
  | nil => rfl
  | cons b bs ih =>
    rw [List.forall_mem_cons] at h
    rw [List.cons_append, searched, ih h.2]
    rcases b with ⟨(_ | _ | _), v⟩ <;> simp_all [skip, choose] <;> grind

theorem first_match (bs tail : List (Branch α)) (v other : Result α)
    (h : ∀ b ∈ bs, skip b = true) :
    searched (bs ++ (.val true, v) :: tail) other = v := by
  rw [bypass _ _ _ h]; rfl

theorem first_failure (bs tail : List (Branch α)) (e : Failure) (v other : Result α)
    (h : ∀ b ∈ bs, skip b = true) :
    searched (bs ++ (.fail e, v) :: tail) other = .fail e := by
  rw [bypass _ _ _ h]; rfl

def boolean : Truth → Result Bool
  | .isTrue => .val true
  | .isFalse => .val false
  | .unknown => .null

def test (equal : α → α → Truth) (x y : Result α) : Result Bool :=
  match x, y with
  | .fail e, _ | _, .fail e => .fail e
  | .val a, .val b => boolean (equal a b)
  | _, _ => .null

def simple (equal : α → α → Truth) (x : Result α)
    (bs : List (Result α × Result β)) (other : Result β) : Result β :=
  match x with
  | .fail e => .fail e
  | _ => searched (bs.map fun b => (test equal x b.1, b.2)) other

def nullIf (equal : α → α → Truth) (x y : Result α) : Result α :=
  match x with
  | .null => .null
  | .fail e => .fail e
  | .val _ => choose (test equal x y) .null x

theorem nullIf_exception (equal : α → α → Truth) (x y : Result α) :
    nullIf equal x y ≠ simple equal x [(y, .null)] x ↔
      x = .null ∧ ∃ e, y = .fail e := by
  cases x <;> cases y <;> simp [nullIf, simple, searched, test, choose]

def coalesce : List (Result α) → Result α
  | [] => .null
  | .null :: xs => coalesce xs
  | x :: _ => x

theorem all_null (xs : List (Result α)) :
    coalesce xs = .null ↔ ∀ x ∈ xs, x = .null := by
  induction xs with
  | nil => simp [coalesce]
  | cons x xs ih => cases x <;> simp [coalesce, ih]

theorem first_nonnull (xs ys : List (Result α)) (v : Result α)
    (h : ∀ x ∈ xs, x = .null) (hv : v ≠ .null) :
    coalesce (xs ++ v :: ys) = v := by
  induction xs with
  | nil => cases v <;> simp_all [coalesce]
  | cons x xs ih =>
    rw [List.forall_mem_cons] at h
    simp [h.1, coalesce, ih h.2]

theorem coalesce_append (xs ys : List (Result α)) :
    coalesce (xs ++ ys) = coalesce [coalesce xs, coalesce ys] := by
  induction xs with
  | nil => cases h : coalesce ys <;> simp [coalesce, h]
  | cons x xs ih => cases x <;> simp [coalesce, ih]

def ifError (x fallback : Result α) : Result α :=
  match x with
  | .fail .runtime => fallback
  | _ => x

def isError (x : Result α) : Result Bool :=
  match x with
  | .fail .runtime => .val true
  | .fail e => .fail e
  | _ => .val false

theorem catch_iff (x fallback : Result α) :
    ifError x fallback ≠ x ↔ x = .fail .runtime ∧ fallback ≠ x := by
  rcases x with _ | _ | (_ | _ | _) <;> simp [ifError]

theorem catch_test (x fallback : Result α) :
    ifError x fallback = choose (isError x) fallback x := by
  rcases x with _ | _ | (_ | _ | _) <;> rfl

theorem catch_vs_null (x fallback : Result α) :
    ifError x fallback ≠ coalesce [x, fallback] ↔
      (x = .fail .runtime ∨ x = .null) ∧ fallback ≠ x := by
  rcases x with _ | _ | (_ | _ | _) <;> cases fallback <;> simp [ifError, coalesce]

def boolEq (x y : Bool) : Truth := if x == y then .isTrue else .isFalse

def code : Result Bool → Nat
  | .val false => 0
  | .val true => 1
  | .null => 2
  | .fail .runtime => 3
  | .fail .unsupported => 4
  | .fail .analysis => 5

def observed (x y z : Result Bool) : List Nat :=
  [choose x y z,
   searched [(x, y)] z,
   searched [(x, y), (z, .val true)] .null,
   simple boolEq x [(y, z), (.val true, .val false)] (.val true),
   coalesce [x, y, z],
   coalesce [x, y],
   nullIf boolEq x y,
   simple boolEq x [(y, .null)] x,
   ifError x y,
   ifError x .null,
   isError x,
   ifError (coalesce [x, y]) z,
   coalesce [ifError x .null, y, z]].map code

-- A successful zero test need only recognize the zero class. This
-- does not require reflexive equality on NaN. Signed zeros share a class.
def zeros (zero : α) (equal : α → α → Truth) (x : Result α) : List (Result α) :=
  let z := coalesce [x, .val zero]
  let n := nullIf equal x (.val zero)
  [z, n, coalesce [n, .val zero], nullIf equal z (.val zero)]

theorem zero_compositions (zero : α) (equal : α → α → Truth)
    (hz : ∀ v, equal v zero = .isTrue ↔ v = zero) (x : Result α) :
    let z := coalesce [x, .val zero]
    let n := nullIf equal x (.val zero)
    zeros zero equal x = [z, n, z, n] := by
  have z0 := (hz zero).mpr rfl
  cases x with
  | null => simp [zeros, coalesce, nullIf, test, z0, boolean, choose]
  | fail => rfl
  | val v =>
    cases h : equal v zero with
    | isTrue =>
      have e := (hz v).mp h
      subst v
      simp [zeros, coalesce, nullIf, test, z0, boolean, choose]
    | _ => simp [zeros, coalesce, nullIf, test, h, boolean, choose]

def zeroResults (x : Result Bool) := (zeros false boolEq x).map code

#print axioms zero_compositions
#print axioms bypass
#print axioms first_match
#print axioms first_failure
#print axioms nullIf_exception
#print axioms all_null
#print axioms first_nonnull
#print axioms coalesce_append
#print axioms catch_iff
#print axioms catch_test
#print axioms catch_vs_null
end ConditionalEval
