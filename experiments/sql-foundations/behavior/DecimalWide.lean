import DecimalRounding

/- Magnitude operations for NUMERIC in value.rs. Interpret a 64-bit
   half as a base-B digit and a 128-bit word as a base-W digit. -/
namespace DecimalWide
open DecimalRounding

abbrev B : Nat := 18446744073709551616
abbrev W : Nat := 340282366920938463463374607431768211456

def multiply (a b : Nat) : Nat × Nat :=
  let p00 := a % B * (b % B)
  let p01 := a % B * (b / B)
  let p10 := a / B * (b % B)
  let p11 := a / B * (b / B)
  let mid := p00 / B + p01 % B + p10 % B
  let lo := p00 % B + mid % B * B
  let hi := p11 + p01 / B + p10 / B + mid / B
  (hi, lo)

theorem reconstruct (a b : Nat) :
    (multiply a b).1 * W + (multiply a b).2 = a * b := by
  have decomp :
      a * b = a % B * (b % B) + (a % B * (b / B) + a / B * (b % B)) * B +
        a / B * (b / B) * W := by
    calc
      a * b = (a % B + B * (a / B)) * (b % B + B * (b / B)) := by
        rw [Nat.mod_add_div, Nat.mod_add_div]
      _ = _ := by unfold B W; grind
  rw [decomp]
  simp only [multiply, B, W]
  omega

theorem halves_fit (a b : Nat) (ha : a < W) (hb : b < W) :
    a * b < W * W ∧ (multiply a b).1 < W ∧ (multiply a b).2 < W := by
  have prod := Nat.mul_le_mul (show a ≤ W - 1 by omega) (show b ≤ W - 1 by omega)
  have full := reconstruct a b
  unfold W at *
  refine ⟨by omega, by omega, ?_⟩
  simp only [multiply, B]
  omega

theorem middle_fits (a b : Nat) (ha : a < W) (hb : b < W) :
    let p00 := a % B * (b % B)
    let p01 := a % B * (b / B)
    let p10 := a / B * (b % B)
    let p11 := a / B * (b / B)
    p00 < W ∧ p01 < W ∧ p10 < W ∧ p11 < W ∧ p00 / B + p01 % B + p10 % B < W := by
  have small (x y : Nat) (hx : x < B) (hy : y < B) : x * y < W := by
    have := Nat.mul_le_mul (show x ≤ B - 1 by omega) (show y ≤ B - 1 by omega)
    unfold B W at *
    omega
  unfold W at ha hb
  have h := small (a % B) (b % B) (by unfold B; omega) (by unfold B; omega)
  dsimp
  refine ⟨h, small _ _ ?_ ?_, small _ _ ?_ ?_, small _ _ ?_ ?_, ?_⟩ <;>
    unfold B W at * <;> omega

/-- Model the carry, truncated left shift and wrapping subtraction in
    one iteration of divrem_u256. The new input bit is zero or one. -/
def step (d q r bit : Nat) : Nat × Nat :=
  let t := 2 * r + bit
  let low := t % W
  if t ≥ W ∨ low ≥ d then (2 * q + 1, (low + W - d) % W)
  else (2 * q, low)

theorem step_exact (d q r bit : Nat) (hd : d < W) (hr : r < d) (hb : bit < 2) :
    let next := step d q r bit
    next.2 < d ∧ d * next.1 + next.2 = 2 * (d * q + r) + bit ∧ next.1 ≤ 2 * q + 1 := by
  unfold step W at *
  dsimp only
  split <;> simp only [Nat.mul_add, Nat.mul_one, ← Nat.mul_assoc,
    Nat.mul_comm d 2] <;> omega

/-- Read the low word most significant bit first. Recursing on low/2
    processes the higher bits before the final step on low%2. -/
def scan (d hi : Nat) : Nat → Nat → Nat × Nat
  | 0, _ => (0, hi)
  | i+1, lo =>
    let prev := scan d hi i (lo / 2)
    step d prev.1 prev.2 (lo % 2)

theorem scan_inv (d hi i lo : Nat) (hd : d < W) (hh : hi < d) (hl : lo < 2^i) :
    let s := scan d hi i lo
    s.1 < 2^i ∧ s.2 < d ∧ d * s.1 + s.2 = hi * 2^i + lo := by
  induction i generalizing lo with
  | zero => simp [scan] at *; omega
  | succ i ih =>
    rw [Nat.pow_succ] at hl
    obtain ⟨q, rem, eq⟩ := ih (lo / 2) (by omega)
    have next := step_exact d (scan d hi i (lo / 2)).1 (scan d hi i (lo / 2)).2
      (lo % 2) hd rem (by omega)
    simp only [scan, Nat.pow_succ, ← Nat.mul_assoc] at *
    omega

def divide (hi lo d : Nat) : Option (Nat × Nat) :=
  if hi ≥ d then none else some (scan d hi 128 lo)

theorem divide_exact (hi lo d : Nat) (hd : 0 < d) (limit : d < W) (hl : lo < W) :
    let n := hi * W + lo
    divide hi lo d = if n / d < W then some (n / d, n % d) else none := by
  dsimp only [divide]
  simp only [Nat.div_lt_iff_lt_mul hd, Nat.mul_comm W d]
  by_cases big : hi ≥ d
  · have := Nat.mul_le_mul_right W big
    rw [if_pos big, if_neg (by omega)]
  · have h := Nat.mul_le_mul_right W (show hi + 1 ≤ d by omega)
    rw [Nat.add_mul, Nat.one_mul] at h
    rw [if_neg big, if_pos (by omega)]
    obtain ⟨_, rem, eq⟩ := scan_inv d hi 128 lo limit (by omega) hl
    obtain ⟨q, r⟩ := (Nat.div_mod_unique hd).mpr
      ⟨show (scan d hi 128 lo).2 + d * (scan d hi 128 lo).1 = hi * W + lo by
        rw [Nat.add_comm, eq], rem⟩
    rw [q, r]

/-- Both multiplication and division of NUMERIC values use this core.
    It rejects exactly when the rounded magnitude reaches the limit. -/
def mulDiv (a b d : Nat) : Option Nat := do
  let p := multiply a b
  let (q,r) ← divide p.1 p.2 d
  checked q r d

theorem mulDiv_exact (a b d : Nat) (ha : a < W) (hb : b < W) (hd : 0 < d) (limit : d < W) :
    mulDiv a b d = if nearest (a*b) d < 10^38 then some (nearest (a*b) d) else none := by
  have lo := (halves_fit a b ha hb).2.2
  simp only [mulDiv, divide_exact _ _ _ hd limit lo, reconstruct]
  split
  · exact checked_exact _ _
  · have high : ¬ nearest (a*b) d < 10^38 := by simp only [nearest, W] at *; omega
    rw [if_neg high]
    rfl

#print axioms reconstruct
#print axioms halves_fit
#print axioms middle_fits
#print axioms step_exact
#print axioms scan_inv
#print axioms divide_exact
#print axioms mulDiv_exact
end DecimalWide
