import ConditionalEval

namespace TextSize
open ConditionalEval
abbrev Units := List Nat

-- Width in bytes of an already valid scalar or octet.
def width (bytes : Bool) (x : Nat) : Nat :=
  if bytes || x < 128 then 1 else if x < 2048 then 2 else if x < 65536 then 3 else 4

def encoded (bytes : Bool) (xs : Units) := (xs.map (width bytes)).sum

theorem bounds (b : Bool) (xs : Units) :
    xs.length ≤ encoded b xs ∧ encoded b xs ≤ 4 * xs.length := by
  induction xs with
  | nil => simp [encoded]
  | cons x xs ih =>
    have w : 1 ≤ width b x ∧ width b x ≤ 4 := by
      unfold width
      split <;> first | omega | split <;> first | omega | split <;> omega
    simp only [encoded, List.map_cons, List.sum_cons, List.length_cons] at *
    omega

theorem octets (xs : Units) : encoded true xs = xs.length := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp [encoded, width] at *
    omega

theorem reverse_bytes (b : Bool) (xs : Units) : encoded b xs.reverse = encoded b xs := by
  simp [encoded, List.map_reverse]

theorem concat_bytes (b : Bool) (xs ys : Units) :
    encoded b (xs ++ ys) = encoded b xs + encoded b ys := by
  simp [encoded]

inductive Limit where
  | ok | runtime | unsupported
  deriving DecidableEq

def check (units bytes : Nat) : Limit :=
  if 1048576 < units then .runtime
  else if 1000000 < bytes then .unsupported else .ok

theorem accepted (n m : Nat) :
    check n m = .ok ↔ n ≤ 1048576 ∧ m ≤ 1000000 := by
  unfold check
  split <;> simp <;> omega

-- Saturating to the largest machine size preserves both thresholds.
theorem saturation (n m limit : Nat) (h : 1048576 < limit) :
    check (min n limit) (min m limit) = check n m := by
  simp [check, Nat.lt_min, h, show 1000000 < limit by omega]

theorem saturating_product (a n limit : Nat) :
    min (a * min n limit) limit = min (a * n) limit := by
  by_cases h : n ≤ limit
  · rw [Nat.min_eq_left h]
  by_cases z : a = 0
  · simp [z]
  have pos : 0 < a := by omega
  rw [Nat.min_eq_right (by omega : limit ≤ n)]
  have := Nat.le_mul_of_pos_left n pos
  have := Nat.le_mul_of_pos_left limit pos
  omega

def copies (xs : Units) (n : Nat) := (List.replicate n xs).flatten

theorem copy_length (xs : Units) (n : Nat) :
    (copies xs n).length = n * xs.length := by
  simp [copies, List.length_flatten, List.sum_replicate_nat]

theorem copy_bytes (b : Bool) (xs : Units) (n : Nat) :
    encoded b (copies xs n) = n * encoded b xs := by
  induction n with
  | zero => simp [copies, encoded]
  | succ n ih =>
    simp [copies, encoded, List.replicate_succ, Nat.add_mul] at *
    omega

def fill (pat : Units) (n : Nat) :=
  (List.range n).map fun i => pat[i % pat.length]?.getD 0

theorem cyclic (pat : Units) (n i : Nat) (hi : i < n) (hp : pat ≠ []) :
    (fill pat n)[i]? = pat[i % pat.length]? := by
  have h := Nat.mod_lt i (List.length_pos_iff.mpr hp)
  rw [fill, List.getElem?_map, List.getElem?_range hi]
  simp [List.getElem?_eq_getElem h]

def padded (left : Bool) (xs pat : Units) (n : Nat) :=
  let extra := fill pat (n-xs.length)
  let original := xs.take n
  if left then extra ++ original else original ++ extra

theorem pad_length (left : Bool) (xs pat : Units) (n : Nat) :
    (padded left xs pat n).length = n := by
  cases left <;> simp [padded, fill] <;> omega

theorem truncate (left : Bool) (xs pat : Units) (n : Nat) (h : n ≤ xs.length) :
    padded left xs pat n = xs.take n := by
  simp [padded, Nat.sub_eq_zero_of_le h, fill]

theorem pad_bytes (b : Bool) (xs pat : Units) (n : Nat) :
    encoded b (padded true xs pat n) = encoded b (padded false xs pat n) := by
  simp [encoded, padded, Nat.add_comm]

def guarded (units bytes : Nat) (xs : Units) : Result Units :=
  match check units bytes with
  | .ok => .val xs
  | .runtime => .fail .runtime
  | .unsupported => .fail .unsupported

def rep (b : Bool) (xs : Units) (n : Int) : Result Units :=
  if n < 0 then .fail .runtime
  else if xs = [] then .val []
  else guarded (n.toNat * xs.length) (n.toNat * encoded b xs) (copies xs n.toNat)

def pad (b left : Bool) (xs pat : Units) (n : Int) : Result Units :=
  if n < 0 then .fail .runtime
  else if pat = [] then .fail .unsupported
  else
    let out := padded left xs pat n.toNat
    guarded n.toNat (encoded b out) out

theorem successful_rep (b : Bool) (xs out : Units) (n : Int) :
    rep b xs n = .val out ↔
      0 ≤ n ∧ n.toNat * xs.length ≤ 1048576 ∧ n.toNat * encoded b xs ≤ 1000000 ∧
      out = copies xs n.toNat := by
  by_cases neg : n < 0
  · simp [rep, neg, Int.not_le.mpr neg]
  have hn : 0 ≤ n := by omega
  by_cases empty : xs = []
  · subst xs
    have h (k : Nat) : copies [] k = [] := by
      rw [← List.length_eq_zero_iff, copy_length]
      simp
    simp [rep, neg, hn, h, encoded, eq_comm]
  simp only [rep, if_neg neg, if_neg empty, hn, true_and, guarded]
  have eq := accepted (n.toNat * xs.length) (n.toNat * encoded b xs)
  cases h : check (n.toNat * xs.length) (n.toNat * encoded b xs) <;> simp [h] at eq ⊢ <;> grind

theorem pad_success_iff (b left : Bool) (xs pat out : Units) (n : Int) :
    pad b left xs pat n = .val out ↔ 0 ≤ n ∧ pat ≠ [] ∧ n ≤ 1048576 ∧
      encoded b out ≤ 1000000 ∧ out = padded left xs pat n.toNat := by
  by_cases neg : n < 0
  · simp [pad, neg, Int.not_le.mpr neg]
  have hn : 0 ≤ n := by omega
  by_cases empty : pat = []
  · simp [pad, neg, empty]
  have bound : n ≤ 1048576 ↔ n.toNat ≤ 1048576 := by omega
  simp only [pad, if_neg neg, hn, empty, true_and, guarded, bound]
  have eq := accepted n.toNat (encoded b (padded left xs pat n.toNat))
  cases h : check n.toNat (encoded b (padded left xs pat n.toNat)) <;>
    simp [h] at eq ⊢ <;> grind

theorem successful_pad (b left : Bool) (xs pat out : Units) (n : Int)
    (h : pad b left xs pat n = .val out) :
    (out.length : Int) = n ∧ encoded b out ≤ 1000000 := by
  obtain ⟨hn, _, _, hb, rfl⟩ := (pad_success_iff b left xs pat out n).mp h
  exact ⟨by rw [pad_length]; omega, hb⟩

def measured (units bytes : Nat) : Result Nat :=
  match check units bytes with
  | .ok => .val bytes
  | .runtime => .fail .runtime
  | .unsupported => .fail .unsupported

theorem measure_guard (b : Bool) (xs : Units) :
    (match guarded xs.length (encoded b xs) xs with
     | .val ys => Result.val (encoded b ys)
     | .null => .null
     | .fail e => .fail e) = measured xs.length (encoded b xs) := by
  unfold guarded measured
  cases check xs.length (encoded b xs) <;> rfl

def limits (b : Bool) (unit n : Nat) :=
  List.replicate 3 (measured n (n * width b unit))

def basics (b : Bool) (xs ys : Units) : List Nat × List Units :=
  let bytes := encoded b xs
  let lengths := [xs.length, bytes, bytes] ++ (if b then [] else [xs.length, xs.length])
  (lengths, [xs.reverse, xs ++ ys, xs ++ ys, xs ++ ys ++ xs])

def observe (b : Bool) (xs pat : Units) (n : Int) : List (Result Units) :=
  [pad b true xs pat n, pad b false xs pat n, pad b true xs [32] n,
   pad b false xs [32] n, rep b xs n]

#print axioms reverse_bytes
#print axioms concat_bytes
#print axioms bounds
#print axioms octets
#print axioms accepted
#print axioms saturation
#print axioms saturating_product
#print axioms copy_length
#print axioms copy_bytes
#print axioms cyclic
#print axioms pad_length
#print axioms truncate
#print axioms pad_bytes
#print axioms successful_rep
#print axioms pad_success_iff
#print axioms successful_pad
#print axioms measure_guard
end TextSize
