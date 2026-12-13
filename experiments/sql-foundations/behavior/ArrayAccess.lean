import ConditionalEval

/- Array offsets after analysis and successful operand evaluation.
   The outer option represents a NULL array. The inner options represent
   NULL elements, distinct from the failure of a positional lookup. -/
namespace ArrayAccess
open ConditionalEval
variable {α : Type}

abbrev SqlArray (α : Type) := Option (List (Option α))

def lookup (xs : List α) (base p : Int) : Option α :=
  if p < base then none else xs[(p-base).toNat]?

def checked (xs : List α) (base p : Int) (maxIndex : Nat) : Option α :=
  let i := p - base
  if i < -(2^63) ∨ 2^63 ≤ i then none
  else if i < 0 ∨ (maxIndex : Int) < i then none else xs[i.toNat]?

theorem checked_lookup (xs : List α) (base p : Int) (limit : Nat)
    (fits : xs.length ≤ limit + 1) (baseOk : base = 0 ∨ base = 1) (upper : p < 2^63) :
    checked xs base p limit = lookup xs base p := by
  simp only [checked, lookup]
  split
  · rw [if_pos (by omega)]
  · split
    · split
      · rfl
      · exact (List.getElem?_eq_none (by omega)).symm
    · rw [if_neg (by omega)]

theorem outside (xs : List α) (base p : Int) :
    lookup xs base p = none ↔ p < base ∨ base + (xs.length : Int) ≤ p := by
  unfold lookup
  split <;> simp <;> omega

theorem ordinal (xs : List α) (p : Int) :
    lookup xs 1 (p+1) = lookup xs 0 p := by
  have h : p + 1 < 1 ↔ p < 0 := by omega
  simp [lookup, h]

def result (safe : Bool) : Option (Option α) → Result α
  | none => if safe then .null else .fail .runtime
  | some none => .null
  | some (some v) => .val v

def readAt (xs : SqlArray α) (p : Option Int) (base : Int) (safe : Bool) : Result α :=
  match xs, p with
  | some items, some position => result safe (lookup items base position)
  | _, _ => .null

theorem fails_iff (xs : List (Option α)) (p base : Int) (safe : Bool) :
    readAt (some xs) (some p) base safe = .fail .runtime ↔
      safe = false ∧ (p < base ∨ base + (xs.length : Int) ≤ p) := by
  rw [← outside, readAt]
  rcases lookup xs base p with _ | (_ | _) <;> cases safe <;> simp [result]

theorem safe_read (xs : SqlArray α) (p : Option Int) (base : Int) :
    readAt xs p base true = ifError (readAt xs p base false) .null := by
  cases xs with
  | none => rfl
  | some xs =>
    cases p with
    | none => rfl
    | some p =>
      simp only [readAt]
      rcases lookup xs base p with _ | (_ | _) <;> rfl

theorem first_last (xs : List (Option α)) (safe : Bool) :
    readAt (some xs) (some 0) 0 safe = result safe xs.head? ∧
    readAt (some xs.reverse) (some 0) 0 safe = result safe xs.getLast? := by
  have first (ys : List (Option α)) :
      readAt (some ys) (some 0) 0 safe = result safe ys.head? := by
    simp [readAt, lookup, List.head?_eq_getElem?]
  exact ⟨first xs, by rw [first, List.head?_reverse]⟩

theorem reverse_at (xs : List α) (i : Nat) (h : i < xs.length) :
    lookup xs.reverse 0 i = lookup xs 0 ((xs.length : Int) - 1 - i) := by
  simp only [lookup, if_neg (by omega : ¬ (i : Int) < 0),
    if_neg (by omega : ¬ (xs.length : Int) - 1 - i < 0), Int.sub_zero, Int.toNat_natCast]
  rw [List.getElem?_reverse h]
  congr 1
  omega

theorem concat_at (xs ys : List α) (i : Nat) :
    lookup (xs ++ ys) 0 i =
      if i < xs.length then xs[i]? else ys[i - xs.length]? := by
  simp [lookup, List.getElem?_append, show ¬(i : Int) < 0 by omega]

def relative (n : Nat) (p : Int) : Int := if p < 0 then n + p else p

def slice (xs : List α) (a b : Int) : List α :=
  let lo := max 0 (relative xs.length a)
  let hi := min (xs.length - 1 : Int) (relative xs.length b)
  if lo ≤ hi then (xs.drop lo.toNat).take (hi-lo+1).toNat else []

theorem endpoints (xs : List α) (a b : Int) (i : Nat) :
    (slice xs a b)[i]? =
      let j := (relative xs.length a).toNat + i
      if j < xs.length ∧ (j : Int) ≤ relative xs.length b then xs[j]? else none := by
  simp only [slice]
  split
  · rw [List.getElem?_take, List.getElem?_drop]
    have h : (max 0 (relative xs.length a)).toNat = (relative xs.length a).toNat := by omega
    rw [h]
    split <;> split <;> first | rfl | omega
  · simp only [List.getElem?_nil]
    split <;> first | rfl | omega

theorem slice_length (xs : List α) (a b : Int) :
    (slice xs a b).length =
      (min (xs.length : Int) (relative xs.length b + 1) -
       max 0 (relative xs.length a)).toNat := by
  simp only [slice]
  split <;> simp only [List.length_take, List.length_drop, List.length_nil] <;> omega

theorem whole (xs : List α) : slice xs 0 (-1) = xs := by
  apply List.ext_getElem?
  intro i
  rw [endpoints]
  simp [relative]
  omega

theorem relative_fits (n : Nat) (p : Int)
    (size : n < 2^63) (lower : -(2^63) ≤ p) (upper : p < 2^63) :
    -(2^63) ≤ relative n p ∧ relative n p < 2^63 := by
  unfold relative
  split <;> omega

-- A NULL element is legal during evaluation. At the public output
-- boundary a returned array containing such an element fails to write.
def output : SqlArray α → Result (List α)
  | none => .null
  | some xs => if xs.any Option.isNone then .fail .runtime else .val (xs.filterMap id)

theorem unwritable (xs : List (Option α)) :
    output (some xs) = .fail .runtime ↔ none ∈ xs := by
  simp [output, List.any_eq_true]

def concat (a b : SqlArray α) : SqlArray α :=
  match a, b with
  | some xs, some ys => some (xs ++ ys)
  | _, _ => none

theorem concat_assoc (xs ys zs : SqlArray α) :
    concat (concat xs ys) zs = concat xs (concat ys zs) := by
  cases xs <;> cases ys <;> cases zs <;> simp [concat]

theorem concat_null (xs ys : SqlArray α) :
    concat xs ys = none ↔ xs = none ∨ ys = none := by
  cases xs <;> cases ys <;> simp [concat]

def subarray (xs : SqlArray α) (a b : Option Int) : SqlArray α :=
  match xs, a, b with
  | some items, some s, some e => some (slice items s e)
  | _, _, _ => none

def indices (xs : SqlArray Int) (p : Option Int) : List (Result Int) :=
  [readAt xs p 0 false, readAt xs p 0 false, readAt xs p 1 false,
   readAt xs p 0 true, readAt xs p 1 true]

def ends (xs : SqlArray Int) : List (Result Int) :=
  let rev := xs.map List.reverse
  let len := match xs with
    | none => Result.null
    | some a => .val (a.length : Int)
  [len, readAt xs (some 0) 0 false, readAt rev (some 0) 0 false,
   readAt xs (some 0) 0 true, readAt rev (some 0) 0 true]

def arrays (xs ys : SqlArray Int) : List (Result (List Int)) :=
  [output (xs.map List.reverse), output (concat xs ys), output (concat xs ys),
   output (concat (concat xs ys) xs)]

def sliced (xs : SqlArray Int) (a b : Option Int) : Result (List Int) × Result Nat :=
  let sub := subarray xs a b
  (output sub, match sub with | some items => .val items.length | none => .null)

#print axioms unwritable
#print axioms concat_assoc
#print axioms concat_null
#print axioms checked_lookup
#print axioms outside
#print axioms ordinal
#print axioms fails_iff
#print axioms safe_read
#print axioms first_last
#print axioms reverse_at
#print axioms concat_at
#print axioms endpoints
#print axioms slice_length
#print axioms whole
#print axioms relative_fits
end ArrayAccess
