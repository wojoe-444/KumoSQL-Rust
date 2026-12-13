/- Arithmetic after decimal syntax recognition. Parameters n and d are
   magnitudes. Applying the sign after rounding makes ties go away from zero. -/
namespace DecimalRounding

def nearest (n d : Nat) : Nat :=
  let r := n % d
  n / d + if r ≥ d - r then 1 else 0

theorem complement (r d : Nat) (h : r < d) :
    (r ≥ d - r ↔ 2 * r ≥ d) ∧ (r > d - r ↔ 2 * r > d) ∧
      (r = d - r ↔ 2 * r = d) ∧ 0 < d - r ∧ d - r ≤ d := by omega

/-- The left endpoint belongs to the rounded value, the right endpoint
    to the next one. This uniquely specifies nearest with ties upward. -/
theorem interval (n d : Nat) (pos : 0 < d) :
    d * nearest n d ≤ n + d / 2 ∧ n + d / 2 < d * nearest n d + d := by
  have := Nat.div_add_mod n d
  have := Nat.mod_lt n pos
  unfold nearest
  simp only [Nat.mul_add]
  split <;> simp <;> omega

theorem nearest_formula (n d : Nat) (pos : 0 < d) :
    nearest n d = (n + d / 2) / d := by
  obtain ⟨l, r⟩ := interval n d pos
  exact (Nat.div_eq_of_lt_le (by rwa [Nat.mul_comm]) (by rwa [Nat.add_mul, Nat.one_mul,
    Nat.mul_comm])).symm

theorem nearest_exact (n d : Nat) (pos : 0 < d) : nearest (n * d) d = n := by
  simp [nearest, Nat.mul_div_cancel _ pos, Nat.ne_of_gt pos]

theorem nearest_le (n d : Nat) (pos : 0 < d) : nearest n d ≤ n := by
  apply Decidable.byContradiction
  intro h
  have big := Nat.mul_le_mul_left d (show n + 1 ≤ nearest n d by omega)
  rw [Nat.mul_add, Nat.mul_one] at big
  have := Nat.le_mul_of_pos_left n pos
  have := interval n d pos
  omega

/-- The increment at the NUMERIC limit must be checked twice. Even a
    quotient of 2^128 - 1 is possible before the increment. -/
def checked (q r d : Nat) : Option Nat :=
  if q ≥ 10^38 then none
  else
    let m := q + if r ≥ d - r then 1 else 0
    if m < 10^38 then some m else none

theorem checked_exact (n d : Nat) :
    checked (n / d) (n % d) d =
      if nearest n d < 10^38 then some (nearest n d) else none := by
  simp only [checked, nearest]
  split
  · split <;> simp_all <;> omega
  · rfl

theorem increment_fits (q : Nat) (allowed : q < 10^38) : q + 1 < 2^127 := by omega

/-- If the divisor is 10 times the place value of the first discarded
    digit, all following digits together are too small to change the tie. -/
theorem first_digit (q digit tail u : Nat) (hd : digit < 10) (ht : tail < u) :
    nearest ((10 * q + digit) * u + tail) (10 * u) =
      q + if digit ≥ 5 then 1 else 0 := by
  have h10 := Nat.mul_le_mul_right u (show digit ≤ 9 by omega)
  have eq : digit * u + tail + 10 * u * q = (10 * q + digit) * u + tail := by
    rw [Nat.add_mul, Nat.mul_assoc, Nat.mul_assoc, Nat.mul_comm u q]
    omega
  obtain ⟨quot, rem⟩ := (Nat.div_mod_unique (show 0 < 10 * u by omega)).mpr
    ⟨eq, by omega⟩
  simp only [nearest, quot, rem]
  by_cases high : digit ≥ 5
  · have := Nat.mul_le_mul_right u high
    rw [if_pos high, if_pos (by omega)]
  · have := Nat.mul_le_mul_right u (show digit ≤ 4 by omega)
    rw [if_neg high, if_neg (by omega)]

theorem discarded_all (digits len cut : Nat) (bound : digits < 10^len) (small : len < cut) :
    nearest digits (10^cut) = 0 := by
  have cmp := Nat.pow_le_pow_right (by decide : 0 < 10) small
  rw [Nat.pow_succ] at cmp
  rw [nearest_formula _ _ (by omega)]
  exact Nat.div_eq_of_lt (by omega)

/-- Leading zeroes have been stripped. A nonzero result retaining over
    200 decimal places is beyond both scaled domains. -/
theorem too_long (magnitude places : Nat) (lower : 10^places ≤ magnitude)
    (many : 200 ≤ places) : 2^255 ≤ magnitude ∧ 10^38 ≤ magnitude := by
  have := Nat.pow_le_pow_right (by decide : 0 < 10) many
  omega

/-- Rust combines an i64 exponent, two byte lengths and a u32 scale.
    Widen before subtracting, adding, negating or comparing a shift. -/
theorem wide_shift (e frac digits scale : Int)
    (exp : -(2^63) ≤ e ∧ e < 2^63)
    (f : 0 ≤ frac ∧ frac < 2^64) (n : 0 ≤ digits ∧ digits < 2^64)
    (s : 0 ≤ scale ∧ scale < 2^32) :
    let shift := e - frac + scale;
    let kept := digits + shift;
    -(2^127) ≤ e - frac ∧ e - frac < 2^127 ∧
    -(2^127) ≤ shift ∧ shift < 2^127 ∧
    -(2^127) ≤ kept ∧ kept < 2^127 ∧
    (0 ≤ kept → kept ≤ 200 →
      (0 ≤ shift → shift ≤ 200) ∧ (shift < 0 → kept < digits)) := by
  dsimp
  omega

inductive Mode where
  | floor | ceil | trunc | away | even
  deriving DecidableEq

/-- Return the multiplier of the rounding unit. Unlike the magnitude
    algorithm, this uses a floor quotient even for negative inputs. -/
def coefficient (mode : Mode) (x unit : Int) : Int :=
  let q := x / unit
  let r := x % unit
  match mode with
  | .floor => q
  | .ceil => if r = 0 then q else q + 1
  | .trunc => if x < 0 ∧ r ≠ 0 then q + 1 else q
  | .away | .even =>
    if r > unit - r then q + 1
    else if r < unit - r then q
    else if mode = .away then (if x < 0 then q else q + 1)
    else if q % 2 = 0 then q else q + 1

theorem complement_fits (x unit : Int) (pos : 0 < unit) (limit : unit ≤ 10^38) :
    let r := x % unit
    0 ≤ r ∧ r < 2^127 ∧ 0 < unit - r ∧ unit - r < 2^127 := by
  have := Int.emod_nonneg x (by omega : unit ≠ 0)
  have := Int.emod_lt_of_pos x pos
  dsimp
  omega

theorem floor_interval (x d : Int) (pos : 0 < d) :
    d * coefficient .floor x d ≤ x ∧ x < d * coefficient .floor x d + d := by
  have := Int.mul_ediv_add_emod x d
  have := Int.emod_nonneg x (by omega : d ≠ 0)
  have := Int.emod_lt_of_pos x pos
  simp only [coefficient]
  omega

theorem ceil_interval (x d : Int) (pos : 0 < d) :
    d * coefficient .ceil x d - d < x ∧ x ≤ d * coefficient .ceil x d := by
  have := floor_interval x d pos
  have := Int.mul_ediv_add_emod x d
  simp only [coefficient] at *
  split
  · omega
  · rw [Int.mul_add, Int.mul_one]; omega

theorem trunc_direction (x d : Int) :
    coefficient .trunc x d =
      if x < 0 then coefficient .ceil x d else coefficient .floor x d := by
  simp only [coefficient]
  split <;> split <;> simp_all

theorem nearest_interval (x d : Int) (pos : 0 < d) (m : Mode) (h : m = .away ∨ m = .even) :
    let error := d * coefficient m x d - x;
    -d ≤ 2 * error ∧ 2 * error ≤ d := by
  have := Int.mul_ediv_add_emod x d
  have := Int.emod_nonneg x (by omega : d ≠ 0)
  have := Int.emod_lt_of_pos x pos
  rcases h with rfl | rfl <;> simp [coefficient] <;>
    repeat' first | (split) | (simp only [Int.mul_add, Int.mul_one]; omega) | omega

theorem tie_even (x d : Int) (tie : 2 * (x % d) = d) :
    coefficient .even x d % 2 = 0 := by
  simp [coefficient, show ¬ x % d > d - x % d by omega, show ¬ x % d < d - x % d by omega] <;> split <;> omega

theorem tie_away (x d : Int) (tie : 2 * (x % d) = d) :
    coefficient .away x d = if x < 0 then x / d else x / d + 1 := by
  simp [coefficient, show ¬ x % d > d - x % d by omega, show ¬ x % d < d - x % d by omega]

#print axioms nearest_formula
#print axioms nearest_le
#print axioms checked_exact
#print axioms increment_fits
#print axioms first_digit
#print axioms discarded_all
#print axioms too_long
#print axioms wide_shift
#print axioms complement_fits
#print axioms floor_interval
#print axioms ceil_interval
#print axioms trunc_direction
#print axioms nearest_interval
#print axioms tie_even
#print axioms tie_away
end DecimalRounding
