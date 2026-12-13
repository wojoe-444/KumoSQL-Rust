import Aggregates
import DecimalWide

/- Scaled integers after argument evaluation and type coercion. -/
namespace DecimalSQL
open Aggregates DecimalRounding

inductive Kind where
  | num | big
  deriving DecidableEq

def scale : Kind → Nat
  | .num => 9
  | .big => 38

def unit (k : Kind) : Nat := 10 ^ scale k

def within : Kind → Int → Bool
  | .num, x => decide (-(10^38) < x ∧ x < 10^38)
  | .big, x => decide (-(2^255) ≤ x ∧ x < 2^255)

def check (k : Kind) (x : Int) := if within k x then Result.value x else .runtime

theorem checked_i128 (x : Int) :
    (if -(2^127) ≤ x ∧ x < 2^127 then check .num x else .runtime) = check .num x := by
  simp only [check, within, decide_eq_true_eq]
  split <;> split <;> first | rfl | omega

def signed (negative : Bool) (n : Nat) : Int := if negative then -(n : Int) else n

def ratio (x : Int) (d : Nat) := signed (decide (x < 0)) (nearest x.natAbs d)

/-- Signed truncation and remainder, as used by BigInt and i128 AVG. -/
def truncated (x : Int) (d : Nat) : Int :=
  let q := x.tdiv d
  if (x.tmod d).natAbs * 2 ≥ d then (if x < 0 then q - 1 else q + 1) else q

theorem ratio_truncated (x : Int) (d : Nat) (pos : 0 < d) : ratio x d = truncated x d := by
  have rem := Nat.mod_lt x.natAbs pos
  have cmp := (complement _ _ rem).1
  simp only [ratio, truncated, signed, nearest, Int.natAbs_tmod, Int.natAbs_natCast, cmp,
    Nat.mul_comm 2, decide_eq_true_eq]
  cases x with
  | ofNat n =>
    simp only [Int.ofNat_eq_natCast, ← Int.ofNat_tdiv, Int.natAbs_natCast]
    repeat' first | split | omega
  | negSucc n =>
    rw [Int.negSucc_eq, ← Int.natCast_add_one, Int.neg_tdiv, ← Int.ofNat_tdiv,
      Int.natAbs_neg, Int.natAbs_natCast]
    repeat' first | split | omega

theorem ratio_fits (k : Kind) (x : Int) (d : Nat) (pos : 0 < d) (ok : within k x = true) :
    within k (ratio x d) = true := by
  have := nearest_le x.natAbs d pos
  cases k <;> simp only [within, ratio, signed, decide_eq_true_eq] at * <;> split <;> omega

theorem widen (x : Int) (h : within .num x = true) :
    within .big (x * 10^29) = true ∧ ratio (x * 10^29) (10^29) = x := by
  simp only [within, decide_eq_true_eq, ratio, signed, Int.natAbs_mul] at *
  rw [show Int.natAbs (10^29) = 10^29 by decide, nearest_exact _ _ (by decide)]
  split <;> omega

inductive Op where
  | add | sub | mul | div

def arithmetic (k : Kind) (op : Op) (a b : Int) : Result :=
  match op with
  | .add => check k (a + b)
  | .sub => check k (a - b)
  | .mul => check k (ratio (a * b) (unit k))
  | .div =>
    if b = 0 then .runtime
    else check k (ratio ((if b < 0 then -a else a) * unit k) b.natAbs)

/-- Connect the wide unsigned calculation to a signed SQL result.
    A zero product may have either sign in the magnitude algorithm. -/
def signedResult (neg : Bool) : Option Nat → Result
  | none => .runtime
  | some m => .value (signed neg m)

theorem wide_ratio (a b d : Nat) (x : Int) (neg : Bool)
    (ha : a < DecimalWide.W) (hb : b < DecimalWide.W)
    (hd : 0 < d) (lim : d < DecimalWide.W)
    (magnitude : x.natAbs = a*b) (sign : x ≠ 0 → neg = decide (x < 0)) :
    signedResult neg (DecimalWide.mulDiv a b d) = check .num (ratio x d) := by
  rw [DecimalWide.mulDiv_exact _ _ _ ha hb hd lim, ← magnitude]
  by_cases zero : x = 0
  · subst x
    have tiny := Nat.eq_zero_of_le_zero (nearest_le 0 d hd)
    cases neg <;> simp [tiny, signedResult, signed, check, within, ratio]
  rw [sign zero]
  simp only [check, within, ratio, decide_eq_true_eq]
  split <;> simp only [signedResult, signed, decide_eq_true_eq] <;>
    repeat' first | split | rfl | omega

theorem wide_mul (a b : Int) (ha : within .num a = true) (hb : within .num b = true) :
    signedResult (decide (a < 0) != decide (b < 0))
      (DecimalWide.mulDiv a.natAbs b.natAbs (unit .num)) = arithmetic .num .mul a b := by
  apply wide_ratio
  · simp only [within, decide_eq_true_eq] at ha; unfold DecimalWide.W; omega
  · simp only [within, decide_eq_true_eq] at hb; unfold DecimalWide.W; omega
  · decide
  · decide
  · exact Int.natAbs_mul _ _
  · intro nz
    have na : a ≠ 0 := by intro e; simp [e] at nz
    have nb : b ≠ 0 := by intro e; simp [e] at nz
    by_cases sa : a < 0 <;> by_cases sb : b < 0
    · have h := Int.mul_pos_of_neg_of_neg sa sb
      simp [sa, sb, show ¬a*b < 0 by omega]
    · simp [sa, sb, Int.mul_neg_of_neg_of_pos sa (show 0 < b by omega)]
    · simp [sa, sb, Int.mul_neg_of_pos_of_neg (show 0 < a by omega) sb]
    · have h := Int.mul_nonneg (Int.not_lt.mp sa) (Int.not_lt.mp sb)
      simp [sa, sb, Int.not_lt.mpr h]

theorem wide_div (a b : Int) (ha : within .num a = true) (hb : within .num b = true)
    (nonzero : b ≠ 0) :
    signedResult (decide (a < 0) != decide (b < 0))
      (DecimalWide.mulDiv a.natAbs (unit .num) b.natAbs) = arithmetic .num .div a b := by
  rw [arithmetic, if_neg nonzero]
  apply wide_ratio
  · simp only [within, decide_eq_true_eq] at ha; unfold DecimalWide.W; omega
  · decide
  · exact Int.natAbs_pos.mpr nonzero
  · simp only [within, decide_eq_true_eq] at hb; unfold DecimalWide.W; omega
  · rw [Int.natAbs_mul, Int.natAbs_natCast]
    split <;> simp
  · intro nz
    simp only [unit, scale] at *
    by_cases neg : b < 0 <;> simp only [neg, ↓reduceIte, decide_true, decide_false] at * <;>
      by_cases lt : a < 0 <;> simp [lt] <;> omega

theorem division_zero (k : Kind) (a : Int) : arithmetic k .div a 0 = .runtime := by
  simp [arithmetic]

theorem identity (k : Kind) (a : Int) (ok : within k a = true) :
    arithmetic k .mul a (unit k) = .value a ∧ arithmetic k .div a (unit k) = .value a := by
  have u : 0 < unit k := Nat.pow_pos (by decide)
  have h : ratio (a * unit k) (unit k) = a := by
    simp only [ratio, signed, Int.natAbs_mul, Int.natAbs_natCast, nearest_exact _ _ u]
    have neg : a * (unit k : Int) < 0 ↔ a < 0 := by
      simpa using (Int.mul_lt_mul_right (b := a) (c := 0) (Int.natCast_pos.mpr u))
    simp only [decide_eq_true_eq, neg]
    split <;> omega
  simp [arithmetic, Nat.ne_of_gt u, h, check, ok, Int.not_lt.mpr (Int.natCast_nonneg _)]

def round (k : Kind) (mode : Mode) (x digits : Int) : Result :=
  let drop := (scale k : Int) - digits
  if drop ≤ 0 then .value x
  else if drop > (if k = .num then 38 else 120) then .value 0
  else
    let d : Int := 10 ^ drop.toNat
    check k (coefficient mode x d * d)

/-- The early return is used only for TRUNC and the two nearest
    rounding modes. FLOOR and CEIL are evaluated at zero digits. -/
theorem far_left (k : Kind) (x : Int) (ok : within k x = true) (drop : Nat)
    (far : drop > (if k = .num then 38 else 120)) :
    nearest x.natAbs (10^drop) = 0 := by
  apply discarded_all _ (if k = .num then 38 else 120) _ _ far
  cases k <;> simp only [within, decide_eq_true_eq, ↓reduceIte, reduceCtorEq] at * <;> omega

/-- A widened text exponent can place every digit below the rounding
    threshold. Work with the significant digits after leading zeros. -/
def textValue (k : Kind) (negative : Bool) (n len : Nat) (shift : Int) : Result :=
  let kept := (len : Int) + shift
  if n = 0 ∨ kept < 0 then .value 0
  else if kept > 200 then .runtime
  else if shift ≥ 0 then check k (signed negative (n * 10^shift.toNat))
  else check k (signed negative (nearest n (10^(-shift).toNat)))

theorem underflow (n len : Nat) (shift : Int) (digits : n < 10^len)
    (h : (len : Int) + shift < 0) : nearest n (10^(-shift).toNat) = 0 :=
  discarded_all n len (-shift).toNat digits (by omega)

/-- Validate both early exits of the parser against an exact power of
    ten, without needing to compute that power on extreme inputs. -/
theorem text_exact (k : Kind) (neg : Bool) (n len : Nat) (shift : Int)
    (lo : n = 0 ∨ 10^(len - 1) ≤ n) (hi : n < 10^len) :
    textValue k neg n len shift =
      check k (signed neg (if shift ≥ 0 then n * 10^shift.toNat
                            else nearest n (10^(-shift).toNat))) := by
  have zero : check k (signed neg 0) = .value 0 := by cases k <;> cases neg <;> decide +kernel
  by_cases nz : n = 0
  · subst n
    have tiny : nearest 0 (10^(-shift).toNat) = 0 :=
      Nat.eq_zero_of_le_zero (nearest_le _ _ (Nat.pow_pos (by decide)))
    simp [textValue, tiny, zero]
  unfold textValue
  dsimp only
  split
  · rename_i h
    have small : (len : Int) + shift < 0 := h.resolve_left nz
    rw [if_neg (by omega : ¬shift ≥ 0), underflow n len shift hi small, zero]
  split
  · rename_i many
    have lower := lo.resolve_left nz
    have overflow (v : Nat) (large : 10^200 ≤ v) : check k (signed neg v) = .runtime := by
      have outside : ¬within k (signed neg v) = true := by
        cases k <;> simp only [signed, within, decide_eq_true_eq] <;> split <;> omega
      exact if_neg outside
    symm
    apply overflow
    split
    · have p := Nat.pow_le_pow_right (by decide : 0 < 10)
        (show 200 ≤ len - 1 + shift.toNat by omega)
      rw [Nat.pow_add] at p
      exact Nat.le_trans p (Nat.mul_le_mul_right _ lower)
    · have p := Nat.pow_le_pow_right (by decide : 0 < 10)
        (show 200 + (-shift).toNat ≤ len - 1 by omega)
      rw [Nat.pow_add] at p
      have q := (Nat.le_div_iff_mul_le (Nat.pow_pos (by decide : 0 < 10))).mpr
        (Nat.le_trans p lower)
      simp only [nearest]
      omega
  · split <;> rfl

def storage : Kind → Int → Bool
  | .num, x => decide (-(2^127) ≤ x ∧ x < 2^127)
  | .big, _ => true

def safe (test : Int → Bool) : Int → List Int → Bool
  | _, [] => true
  | acc, x :: xs => test (acc + x) && safe test (acc + x) xs

theorem prefixes (test : Int → Bool) (acc : Int) (xs : List Int) :
    safe test acc xs = true ↔
      ∀ left right : List Int, xs = left ++ right → left ≠ [] → test (acc + left.sum) = true := by
  induction xs generalizing acc with
  | nil => simp [safe]
  | cons x xs ih =>
    rw [safe, Bool.and_eq_true, ih]
    constructor
    · rintro ⟨h,t⟩ (_ | ⟨y,ys⟩) right eq ne
      · contradiction
      · simp only [List.cons_append, List.cons.injEq] at eq
        obtain ⟨rfl, rfl⟩ := eq
        cases ys with
        | nil => simpa using h
        | cons a rest => simpa [Int.add_assoc] using t (a :: rest) right rfl (by simp)
    · intro h
      refine ⟨by simpa using h [x] xs rfl (by simp), ?_⟩
      intro left right eq _
      subst xs
      simpa [Int.add_assoc] using h (x :: left) right rfl (by simp)

theorem stored (k : Kind) (xs : List Int) (h : safe (within k) 0 xs = true) :
    safe (storage k) 0 xs = true := by
  rw [prefixes] at *
  intro left right eq ne
  have := h left right eq ne
  cases k <;> simp [storage, within] at * <;> omega

def aggregate (k : Kind) (average : Bool) (rows : List (Option Int)) : Result :=
  let xs := rows.filterMap id
  if xs.isEmpty then .null
  else if !safe (storage k) 0 xs then .unsupported
  else if !average && !within k xs.sum then .runtime
  else if !safe (within k) 0 xs then .unsupported
  else if average then check k (ratio xs.sum xs.length) else .value xs.sum

theorem aggregate_nonempty (k : Kind) (avg : Bool) (rows : List (Option Int))
    (nonempty : rows.filterMap id ≠ []) :
    let xs := rows.filterMap id
    aggregate k avg rows =
      if safe (within k) 0 xs then .value (if avg then ratio xs.sum xs.length else xs.sum)
      else if !avg && safe (storage k) 0 xs && !within k xs.sum then .runtime
      else .unsupported := by
  unfold aggregate
  generalize rows.filterMap id = xs at *
  have pos := List.length_pos_iff.mpr nonempty
  cases h : safe (within k) 0 xs with
  | true =>
    have sum := (prefixes _ _ _).mp h xs [] (by simp) nonempty
    simp only [Int.zero_add] at sum
    have fits := ratio_fits k xs.sum xs.length pos sum
    cases avg <;> simp [nonempty, h, stored k xs h, sum, check, fits]
  | false =>
    cases avg <;> cases hs : safe (storage k) 0 xs <;> cases ht : within k xs.sum <;>
      simp [nonempty, h, hs, ht]

theorem aggregate_null (k : Kind) (avg : Bool) (rows : List (Option Int)) :
    aggregate k avg rows = .null ↔ ∀ x ∈ rows, x = none := by
  have empty : rows.filterMap id = [] ↔ ∀ x ∈ rows, x = none := by simp
  rw [← empty]
  by_cases h : rows.filterMap id = []
  · simp [aggregate, h]
  rw [aggregate_nonempty _ _ _ h]
  simp only [h]
  split <;> simp <;> split <;> simp

#print axioms wide_mul
#print axioms wide_div
#print axioms text_exact
#print axioms checked_i128
#print axioms ratio_truncated
#print axioms ratio_fits
#print axioms widen
#print axioms division_zero
#print axioms identity
#print axioms far_left
#print axioms underflow
#print axioms prefixes
#print axioms stored
#print axioms aggregate_nonempty
#print axioms aggregate_null
end DecimalSQL
