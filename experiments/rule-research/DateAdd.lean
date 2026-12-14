/-!
# Bounded `DATE_ADD` and the composition of intervals (#360)

A self-contained model, written for this experiment. It imports nothing.

## What is modeled

`DATE_ADD(d, INTERVAL n p)` and `DATE_SUB(d, INTERVAL n p)` on `DATE` for the parts `DAY`, `WEEK`,
`MONTH`, `QUARTER` and `YEAR`, in the proleptic Gregorian calendar from 0001-01-01 to
9999-12-31. Every call ends in one of three observations ([`Out`](#Out)): a date, `NULL`, or a
runtime error. `NULL` and an error are kept apart, because rewrites that move a count between
calls can turn one into the other.

The model follows the Rust evaluator (`crates/kumosql-eval`):

* `functions/time.rs`, the `DATE_ADD | DATE_SUB | ...` arm: the date and the count are evaluated,
  then `strict` (`runtime.rs`, `lift_n`) returns NULL when either is NULL. Only then is the count
  multiplied by the sign with `checked_mul`; an overflow is a runtime error of the call
  ([`arith`](#arith)).
* `datetime.rs`, `add_date_part`: `WEEK` is `7` days and `QUARTER` and `YEAR` are `3` and `12`
  months, each multiplied with `checked_mul` ([`addPart`](#addPart)).
* `datetime.rs`, `add_days`: a count whose absolute value exceeds 4,000,000 fails, otherwise the
  result must lie in years 1 to 9999 ([`addDays`](#addDays); `addDays_spec` proves the 4,000,000
  guard never changes an observation on an in-range date).
* `datetime.rs`, `add_months`: `total = year * 12 + (month - 1) + n`, the year is
  `total.div_euclid(12)` and must lie in 1 to 9999, the month is `total.rem_euclid(12) + 1`, and
  the day is clamped to the last day of that month ([`addMonths`](#addMonths)). Lean's `Int`
  division and remainder by `12` are the Euclidean ones.
* `SAFE.` turns an error of the operation into NULL. An error in an argument still propagates
  (`error.rs`) ([`Out.safe`](#Out.safe), [`safeFused`](#safeFused)).

A `DATE` is a civil triple. Day arithmetic goes through `ord`, the number of days since
0001-01-01, and its inverse `ofOrd`. `ord_ofOrd`, `ofOrd_ord`, `ofOrd_valid` and `ord_le_max`
prove that `ord` is a bijection between valid dates and `0 .. maxOrd`, so the day results are
calendar dates and not artefacts of the encoding.

## Results

Two rewrites are compared: the nested calls
`DATE_ADD(DATE_ADD(d, INTERVAL a p), INTERVAL b p)` ([`nested`](#nested)) and the fused call
`DATE_ADD(d, INTERVAL a + b p)` ([`fused`](#fused)), where `a + b` is an `INT64` sum that fails
on overflow.

Days:

* `nested_day`, `fused_day`: closed forms.
* `nested_day_eq_fused_of_sameSign`: on a non-NULL date with non-NULL counts of the same sign
  the rewrite is exact, including overflow of the sum.
* `nested_day_ne_fused_iff`: over all NULL patterns, the two differ exactly when (1) the date is
  NULL and `a + b` overflows (NULL against an error), (2) `b` is NULL and the first step leaves
  the range (an error against NULL), or (3) the first step leaves the range and the total does
  not (an error against a date).
* Boundary observations by evaluation: `top_plus_zero`, `top_plus_one`, `bottom_minus_one`,
  `full_span`, `full_span_plus_one`, `escape_above`, `escape_below`, `safe_escape`,
  `null_date_overflow`, `escape_then_null`, and the leap-day controls `leap_days`.

Months:

* `nested_month`, `fused_month`: closed forms. The nested result clamps twice.
* `nested_month_ne_fused_iff`: the two differ exactly in the three cases above (with "the year
  leaves 1 to 9999" for "the step leaves the range") and in one more: both steps stay in range,
  the intermediate month is shorter than the original day and shorter than the final month.
* `month_clamp_iff`: with both steps in range, the rewrite is exact if and only if that clamping
  condition fails. `month_mid_control`: a day of at most 28 never clamps.
* `jan31_general`: for every year, January 31 plus one month plus one month is March 29 in a leap
  year and March 28 otherwise, while plus two months is March 31. `jan29_general`: from
  January 29 the rewrite is exact if and only if the year is a leap year.
* Concrete leap, non-leap, century and mid-month examples: `leap_2024`, `common_2023`,
  `jan29_2024`, `jan29_2023`, `jan29_1900`, `jan29_2000`, `mid_month_2024`, `leap_day_round_trip`,
  `month_escape_above`.

## Limits

* Only `DATE`. `DATETIME`, `TIMESTAMP` and `TIME` arithmetic, the coercion of a `DATETIME` or
  `TIMESTAMP` argument, `DATE + INTERVAL` operators, `INTERVAL` values with several parts and
  `ADD_MONTHS` are not modeled. Parts other than the five above are analysis errors in Rust and
  are outside the model.
* All runtime errors are one observation: the message ("Date out of range", "int64 overflow") is
  dropped. Analysis errors and the evaluation of argument expressions other than `a + b` are not
  modeled. Inputs are assumed to be valid dates and `INT64` counts.
* Calendar totals use mathematical integers. Rust uses an unsigned day magnitude and checked
  month addition. An overflowing machine month total cannot name a valid calendar year.
  The replay checks the extreme counts that previously panicked in debug builds. Rust's
  machine arithmetic and chrono conversion remain outside these proofs.
* The results are about these two rewrites. The model says nothing about rules that mix parts,
  such as `DAY` and `MONTH`.
-/

namespace RuleResearch.DateAdd

/-! ## Outcomes -/

/-- An observation of one call: NULL, a runtime error, or a value. -/
inductive Out (α : Type) where
  | null
  | error
  | ok (v : α)
  deriving DecidableEq, Repr

namespace Out

/-- Strict propagation, as in `lift_n`: an error or a NULL argument ends the call. -/
def bind {α β : Type} : Out α → (α → Out β) → Out β
  | null, _ => null
  | error, _ => error
  | ok v, f => f v

/-- `SAFE.`: an error of the operation itself becomes NULL. -/
def safe {α : Type} : Out α → Out α
  | error => null
  | o => o

end Out

/-! ## INT64 -/

def minI64 : Int := -9223372036854775808
def maxI64 : Int := 9223372036854775807

/-- `n` is an `INT64` value. -/
def I64 (n : Int) : Prop := minI64 ≤ n ∧ n ≤ maxI64

instance (n : Int) : Decidable (I64 n) := inferInstanceAs (Decidable (_ ∧ _))

/-- A checked `INT64` result: an overflow is a runtime error. -/
def checked (n : Int) : Out Int := if I64 n then .ok n else .error

/-! ## The calendar -/

def isLeap (y : Nat) : Bool := y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)

/-- Days in month `m` of a leap (`true`) or common year. -/
def dimOf (leap : Bool) : Nat → Nat
  | 2 => if leap then 29 else 28
  | 4 | 6 | 9 | 11 => 30
  | _ => 31

/-- Days in month `m` of year `y`. -/
def dim (y m : Nat) : Nat := dimOf (isLeap y) m

def daysInYear (y : Nat) : Nat := if isLeap y then 366 else 365

/-- Days from 0001-01-01 to January 1 of year `y`. -/
def yearStart (y : Nat) : Nat := 365 * (y - 1) + (y - 1) / 4 - (y - 1) / 100 + (y - 1) / 400

/-- Days from January 1 to the first day of month `m`, in a leap (`true`) or common year. -/
def monthStartOf (leap : Bool) : Nat → Nat
  | 0 => 0
  | m + 1 => monthStartOf leap m + if m = 0 then 0 else dimOf leap m

/-- Days from January 1 to the first day of month `m` of year `y`. -/
def monthStart (y m : Nat) : Nat := monthStartOf (isLeap y) m

structure Date where
  y : Nat
  m : Nat
  d : Nat
  deriving DecidableEq, Repr

/-- A `DATE` value: years 1 to 9999 and a day that exists in its month. -/
def Date.Valid (c : Date) : Prop :=
  1 ≤ c.y ∧ c.y ≤ 9999 ∧ 1 ≤ c.m ∧ c.m ≤ 12 ∧ 1 ≤ c.d ∧ c.d ≤ dim c.y c.m

/-- Days since 0001-01-01. -/
def ord (c : Date) : Nat := yearStart c.y + monthStart c.y c.m + (c.d - 1)

/-- `ord` of 9999-12-31. -/
def maxOrd : Nat := 3652058

/-- The year containing day `r` counted from January 1 of year `y`, and the day within it. -/
def findYear : Nat → Nat → Nat → Nat × Nat
  | 0, y, r => (y, r)
  | f + 1, y, r => if r < daysInYear y then (y, r) else findYear f (y + 1) (r - daysInYear y)

/-- The month containing day `r` counted from the first of month `m`, and the day within it. -/
def findMonth : Nat → Nat → Nat → Nat → Nat × Nat
  | 0, _, m, r => (m, r)
  | f + 1, y, m, r => if r < dim y m then (m, r) else findMonth f y (m + 1) (r - dim y m)

/-- The date `k` days after 0001-01-01. -/
def ofOrd (k : Nat) : Date :=
  let p := findYear 10000 1 k
  let q := findMonth 12 p.1 1 p.2
  ⟨p.1, q.1, q.2 + 1⟩

/-! ### Calendar lemmas -/

theorem isLeap_iff (y : Nat) : isLeap y = true ↔ y % 4 = 0 ∧ (y % 100 ≠ 0 ∨ y % 400 = 0) := by
  simp [isLeap]

theorem dim_bounds (y m : Nat) : 28 ≤ dim y m ∧ dim y m ≤ 31 := by
  unfold dim dimOf
  split
  · split <;> omega
  all_goals omega

theorem dim_feb (y : Nat) : dim y 2 = if isLeap y then 29 else 28 := rfl

theorem yearStart_one : yearStart 1 = 0 := rfl

theorem yearStart_succ {y : Nat} (h : 1 ≤ y) :
    yearStart (y + 1) = yearStart y + daysInYear y := by
  have s4 : y / 4 = (y - 1) / 4 + if y % 4 = 0 then 1 else 0 := by split <;> omega
  have s100 : y / 100 = (y - 1) / 100 + if y % 100 = 0 then 1 else 0 := by split <;> omega
  have s400 : y / 400 = (y - 1) / 400 + if y % 400 = 0 then 1 else 0 := by split <;> omega
  have le : (y - 1) / 100 ≤ (y - 1) / 4 := by omega
  unfold yearStart daysInYear
  rw [Nat.add_sub_cancel, s4, s100, s400]
  by_cases hl : isLeap y = true
  · rw [if_pos hl]
    have := (isLeap_iff y).1 hl
    split <;> split <;> split <;> omega
  · rw [if_neg hl]
    have := mt (isLeap_iff y).2 hl
    split <;> split <;> split <;> omega

theorem yearStart_le_succ (y : Nat) : yearStart y ≤ yearStart (y + 1) := by
  cases y with
  | zero => exact Nat.zero_le _
  | succ y => rw [yearStart_succ (Nat.succ_pos y)]; exact Nat.le_add_right _ _

theorem yearStart_mono {a b : Nat} (h : a ≤ b) : yearStart a ≤ yearStart b := by
  induction h with
  | refl => exact Nat.le_refl _
  | step _ ih => exact Nat.le_trans ih (yearStart_le_succ _)

theorem monthStart_succ (y : Nat) {m : Nat} (h : 1 ≤ m) :
    monthStart y (m + 1) = monthStart y m + dim y m := by
  unfold monthStart dim
  rw [monthStartOf, if_neg (by omega)]

theorem monthStart_one (y : Nat) : monthStart y 1 = 0 := rfl

theorem monthStart_le (y a : Nat) : ∀ k, monthStart y a ≤ monthStart y (a + k)
  | 0 => Nat.le_refl _
  | k + 1 => by
    have := monthStart_le y a k
    unfold monthStart at *
    rw [← Nat.add_assoc, monthStartOf]
    omega

theorem monthStart_mono (y : Nat) {a b : Nat} (h : a ≤ b) : monthStart y a ≤ monthStart y b := by
  have := monthStart_le y a (b - a)
  rwa [Nat.add_sub_cancel' h] at this

theorem monthStart_thirteen (y : Nat) : monthStart y 13 = daysInYear y := by
  unfold monthStart daysInYear
  cases isLeap y <;> rfl

theorem findYear_inv (f y r : Nat) (h : 1 ≤ y) :
    yearStart (findYear f y r).1 + (findYear f y r).2 = yearStart y + r ∧
      1 ≤ (findYear f y r).1 := by
  induction f generalizing y r with
  | zero => exact ⟨rfl, h⟩
  | succ f ih =>
    rw [findYear]
    split
    · exact ⟨rfl, h⟩
    · obtain ⟨h1, h2⟩ := ih (y + 1) (r - daysInYear y) (by omega)
      refine ⟨?_, h2⟩
      rw [h1, yearStart_succ h]
      omega

theorem findMonth_inv (f y m r : Nat) (h : 1 ≤ m) :
    monthStart y (findMonth f y m r).1 + (findMonth f y m r).2 = monthStart y m + r := by
  induction f generalizing m r with
  | zero => rfl
  | succ f ih =>
    rw [findMonth]
    split
    · rfl
    · rw [ih (m + 1) (r - dim y m) (by omega), monthStart_succ y h]
      omega

/-- `ord` undoes `ofOrd` on every day number. -/
theorem ord_ofOrd (k : Nat) : ord (ofOrd k) = k := by
  have h1 := findYear_inv 10000 1 k (Nat.le_refl 1)
  have h2 := findMonth_inv 12 (findYear 10000 1 k).1 1 (findYear 10000 1 k).2 (Nat.le_refl 1)
  rw [monthStart_one, yearStart_one] at *
  simp only [ord, ofOrd]
  omega

theorem findYear_fits (f y r : Nat) (h : 1 ≤ y) (hk : yearStart y + r < yearStart (y + f)) :
    (findYear f y r).2 < daysInYear (findYear f y r).1 := by
  induction f generalizing y r with
  | zero => rw [Nat.add_zero] at hk; omega
  | succ f ih =>
    rw [findYear]
    split
    · assumption
    · apply ih (y + 1) _ (by omega)
      have := yearStart_succ h
      rw [show y + 1 + f = y + (f + 1) by omega]
      omega

theorem findMonth_fits (f y m r : Nat) (h : 1 ≤ m) (hk : monthStart y m + r < monthStart y (m + f)) :
    (findMonth f y m r).2 < dim y (findMonth f y m r).1 ∧
      m ≤ (findMonth f y m r).1 ∧ (findMonth f y m r).1 < m + f := by
  induction f generalizing m r with
  | zero => rw [Nat.add_zero] at hk; omega
  | succ f ih =>
    rw [findMonth]
    split
    · exact ⟨by assumption, Nat.le_refl _, by omega⟩
    · have := monthStart_succ y h
      obtain ⟨a, b, c⟩ := ih (m + 1) (r - dim y m) (by omega)
        (by rw [show m + 1 + f = m + (f + 1) by omega]; omega)
      exact ⟨a, by omega, by omega⟩

/-- Every day number up to `maxOrd` is a valid date. -/
theorem ofOrd_valid {k : Nat} (hk : k ≤ maxOrd) : (ofOrd k).Valid := by
  have h1 := findYear_inv 10000 1 k (Nat.le_refl 1)
  have hfit := findYear_fits 10000 1 k (Nat.le_refl 1)
    (by
      have : yearStart (1 + 10000) = 3652425 := rfl
      rw [yearStart_one, this]
      unfold maxOrd at hk
      omega)
  rw [yearStart_one] at h1
  have hy : (findYear 10000 1 k).1 ≤ 9999 := by
    false_or_by_contra
    have := yearStart_mono (show 10000 ≤ (findYear 10000 1 k).1 by omega)
    have h10 : yearStart 10000 = 3652059 := rfl
    unfold maxOrd at hk
    omega
  have hm := findMonth_fits 12 (findYear 10000 1 k).1 1 (findYear 10000 1 k).2 (Nat.le_refl 1)
    (by rw [monthStart_one, monthStart_thirteen]; omega)
  simp only [ofOrd, Date.Valid]
  omega

theorem findYear_hit (f y0 y r : Nat) (h0 : 1 ≤ y0) (hy : y0 ≤ y) (hf : y - y0 < f)
    (hr : r < daysInYear y) : findYear f y0 (yearStart y - yearStart y0 + r) = (y, r) := by
  induction f generalizing y0 with
  | zero => omega
  | succ f ih =>
    rw [findYear]
    by_cases hyy : y0 = y
    · subst hyy
      rw [Nat.sub_self, Nat.zero_add, if_pos hr]
    · have hs := yearStart_succ h0
      have hm := yearStart_mono (show y0 + 1 ≤ y by omega)
      rw [if_neg (by omega)]
      have : yearStart y - yearStart y0 + r - daysInYear y0 = yearStart y - yearStart (y0 + 1) + r := by
        omega
      rw [this]
      exact ih (y0 + 1) (by omega) (by omega) (by omega)

theorem findMonth_hit (f y m0 m r : Nat) (h0 : 1 ≤ m0) (hm : m0 ≤ m) (hf : m - m0 < f)
    (hr : r < dim y m) : findMonth f y m0 (monthStart y m - monthStart y m0 + r) = (m, r) := by
  induction f generalizing m0 with
  | zero => omega
  | succ f ih =>
    rw [findMonth]
    by_cases hmm : m0 = m
    · subst hmm
      rw [Nat.sub_self, Nat.zero_add, if_pos hr]
    · have hs := monthStart_succ y h0
      have hle := monthStart_mono y (show m0 + 1 ≤ m by omega)
      rw [if_neg (by omega)]
      have : monthStart y m - monthStart y m0 + r - dim y m0 = monthStart y m - monthStart y (m0 + 1) + r := by
        omega
      rw [this]
      exact ih (m0 + 1) (by omega) (by omega) (by omega)

theorem day_in_year {c : Date} (hc : c.Valid) : monthStart c.y c.m + (c.d - 1) < daysInYear c.y := by
  obtain ⟨_, _, hm1, hm12, hd1, hd⟩ := hc
  have := monthStart_succ c.y hm1
  have := monthStart_mono c.y (show c.m + 1 ≤ 13 by omega)
  rw [monthStart_thirteen] at this
  omega

/-- `ofOrd` undoes `ord` on every valid date. -/
theorem ofOrd_ord {c : Date} (hc : c.Valid) : ofOrd (ord c) = c := by
  have hin := day_in_year hc
  obtain ⟨hy1, hy, hm1, hm12, hd1, hd⟩ := hc
  have e : ord c = yearStart c.y - yearStart 1 + (monthStart c.y c.m + (c.d - 1)) := by
    rw [yearStart_one]
    simp only [ord]
    omega
  have hY := findYear_hit 10000 1 c.y _ (Nat.le_refl 1) hy1 (by omega) hin
  have hM := findMonth_hit 12 c.y 1 c.m (c.d - 1) (Nat.le_refl 1) hm1 (by omega) (by omega)
  rw [monthStart_one, Nat.sub_zero] at hM
  have : ofOrd (ord c) = ⟨c.y, c.m, c.d - 1 + 1⟩ := by
    unfold ofOrd
    rw [e, hY]
    simp only
    rw [hM]
  rw [this, Nat.sub_add_cancel hd1]

theorem ord_le_max {c : Date} (hc : c.Valid) : ord c ≤ maxOrd := by
  have hin := day_in_year hc
  obtain ⟨hy1, hy, _⟩ := hc
  have hs := yearStart_succ hy1
  have hm := yearStart_mono (show c.y + 1 ≤ 10000 by omega)
  have h10 : yearStart 10000 = 3652059 := rfl
  simp only [ord, maxOrd]
  omega

/-! ## DATE_ADD -/

/-- A day number inside 0001-01-01 .. 9999-12-31. -/
def InRange (k : Int) : Prop := 0 ≤ k ∧ k ≤ (maxOrd : Int)

instance (k : Int) : Decidable (InRange k) := inferInstanceAs (Decidable (_ ∧ _))

/-- `add_days`: the 4,000,000-day guard, then the range check. -/
def addDays (c : Date) (n : Int) : Out Date :=
  if n < -4000000 ∨ 4000000 < n then .error
  else if InRange (ord c + n) then .ok (ofOrd (ord c + n).toNat) else .error

/-- The month count `year * 12 + (month - 1) + n` of `add_months`. -/
def total (c : Date) (n : Int) : Int := (c.y : Int) * 12 + ((c.m : Int) - 1) + n

/-- `div_euclid(12)` of a month count lies in years 1 to 9999. -/
def YearOk (t : Int) : Prop := 1 ≤ t / 12 ∧ t / 12 ≤ 9999

instance (t : Int) : Decidable (YearOk t) := inferInstanceAs (Decidable (_ ∧ _))

def yearAt (t : Int) : Nat := (t / 12).toNat
def monthAt (t : Int) : Nat := (t % 12).toNat + 1

/-- An overflowing checked addition of the month count can be rejected before
calendar conversion without losing any admissible year. -/
theorem checked_month_total {t : Int} (overflow : ¬ I64 t) : ¬ YearOk t := by
  unfold I64 minI64 maxI64 at overflow
  unfold YearOk
  omega

#print axioms checked_month_total

/-- `add_months`: the day is clamped to the end of the month. -/
def addMonths (c : Date) (n : Int) : Out Date :=
  if YearOk (total c n) then
    .ok ⟨yearAt (total c n), monthAt (total c n),
      min c.d (dim (yearAt (total c n)) (monthAt (total c n)))⟩
  else .error

inductive Part where
  | day
  | week
  | month
  | quarter
  | year
  deriving DecidableEq, Repr

/-- `add_date_part`. -/
def addPart : Part → Date → Int → Out Date
  | .day, c, n => addDays c n
  | .week, c, n => (checked (n * 7)).bind (addDays c)
  | .month, c, n => addMonths c n
  | .quarter, c, n => (checked (n * 3)).bind (addMonths c)
  | .year, c, n => (checked (n * 12)).bind (addMonths c)

/-- The `DATE_ADD` / `DATE_SUB` arm: NULL first, then the signed count, then the part. -/
def arith (sign : Int) (part : Part) : Option Date → Option Int → Out Date
  | some c, some n => (checked (n * sign)).bind (addPart part c)
  | _, _ => .null

/-- `DATE_ADD(d, INTERVAL n part)`. -/
def dateAdd (part : Part) (d : Option Date) (n : Option Int) : Out Date := arith 1 part d n

/-- `DATE_SUB(d, INTERVAL n part)`. -/
def dateSub (part : Part) (d : Option Date) (n : Option Int) : Out Date := arith (-1) part d n

/-- `DATE_ADD(DATE_ADD(d, INTERVAL a part), INTERVAL b part)`. -/
def nested (part : Part) (d : Option Date) (a b : Option Int) : Out Date :=
  (dateAdd part d a).bind fun e => dateAdd part (some e) b

/-- The `INT64` sum `a + b` of two nullable counts, evaluated as an argument. -/
def sumCounts : Option Int → Option Int → Out (Option Int)
  | some a, some b => (checked (a + b)).bind fun s => .ok (some s)
  | _, _ => .ok none

/-- `DATE_ADD(d, INTERVAL a + b part)`. -/
def fused (part : Part) (d : Option Date) (a b : Option Int) : Out Date :=
  (sumCounts a b).bind fun s => dateAdd part d s

/-- `SAFE.DATE_ADD(SAFE.DATE_ADD(d, INTERVAL a part), INTERVAL b part)`. -/
def safeNested (part : Part) (d : Option Date) (a b : Option Int) : Out Date :=
  (dateAdd part d a).safe.bind fun e => (dateAdd part (some e) b).safe

/-- `SAFE.DATE_ADD(d, INTERVAL a + b part)`: an overflow of the argument `a + b` still fails. -/
def safeFused (part : Part) (d : Option Date) (a b : Option Int) : Out Date :=
  (sumCounts a b).bind fun s => (dateAdd part d s).safe

/-! ### Basic facts -/

theorem checked_of {n : Int} (h : I64 n) : checked n = .ok n := if_pos h

theorem checked_mul_one {n : Int} (h : I64 n) : checked (n * 1) = .ok n := by
  rw [Int.mul_one]; exact checked_of h

/-- The 4,000,000-day guard of `add_days` never changes an observation on an in-range date. -/
theorem addDays_spec {c : Date} (hc : ord c ≤ maxOrd) (n : Int) :
    addDays c n = if InRange (ord c + n) then .ok (ofOrd (ord c + n).toNat) else .error := by
  unfold addDays
  by_cases hg : n < -4000000 ∨ 4000000 < n
  · rw [if_pos hg, if_neg]
    unfold InRange maxOrd at *
    omega
  · rw [if_neg hg]

theorem dateAdd_day {c : Date} {x : Int} (hx : I64 x) :
    dateAdd .day (some c) (some x) = addDays c x := by
  simp only [dateAdd, arith, checked_mul_one hx, Out.bind, addPart]

theorem dateAdd_month {c : Date} {x : Int} (hx : I64 x) :
    dateAdd .month (some c) (some x) = addMonths c x := by
  simp only [dateAdd, arith, checked_mul_one hx, Out.bind, addPart]

/-- `DATE_SUB` is `DATE_ADD` of the negated count, except at `-2^63`. -/
theorem dateSub_eq_dateAdd_neg (part : Part) (d : Option Date) {n : Int} (hn : I64 n)
    (hmin : n ≠ minI64) : dateSub part d (some n) = dateAdd part d (some (-n)) := by
  have h : I64 (-n) := by unfold I64 minI64 maxI64 at *; omega
  cases d with
  | none => rfl
  | some c =>
    simp only [dateSub, dateAdd, arith, Int.mul_neg, Int.mul_one, checked_of h]

/-- `DATE_SUB(d, INTERVAL -2^63 p)` fails: the negated count is not an `INT64`. -/
theorem dateSub_min (part : Part) (c : Date) : dateSub part (some c) (some minI64) = .error := by
  have : ¬ I64 (minI64 * -1) := by unfold I64 minI64 maxI64; omega
  simp only [dateSub, arith, checked, if_neg this, Out.bind]

/-! ## Days -/

/-- Nested day steps: each step must stay in range. -/
theorem nested_day {c : Date} (hc : c.Valid) {x y : Int} (hx : I64 x) (hy : I64 y) :
    nested .day (some c) (some x) (some y) =
      if InRange (ord c + x) then
        (if InRange (ord c + x + y) then .ok (ofOrd (ord c + x + y).toNat) else .error)
      else .error := by
  have h0 := ord_le_max hc
  simp only [nested, dateAdd_day hx]
  rw [addDays_spec h0]
  by_cases h1 : InRange (ord c + x)
  · rw [if_pos h1, if_pos h1]
    simp only [Out.bind, dateAdd_day hy]
    have he : ord (ofOrd (ord c + x).toNat) = (ord c + x).toNat := ord_ofOrd _
    have hle : ord (ofOrd (ord c + x).toNat) ≤ maxOrd := by
      rw [he]; unfold InRange at h1; omega
    rw [addDays_spec hle, he]
    have : ((ord c + x).toNat : Int) + y = ord c + x + y := by unfold InRange at h1; omega
    rw [this]
  · rw [if_neg h1, if_neg h1]
    rfl

/-- One fused day step: the sum must be an `INT64` and the total must stay in range. -/
theorem fused_day {c : Date} (hc : c.Valid) (x y : Int) :
    fused .day (some c) (some x) (some y) =
      if I64 (x + y) then
        (if InRange (ord c + (x + y)) then .ok (ofOrd (ord c + (x + y)).toNat) else .error)
      else .error := by
  simp only [fused, sumCounts, checked]
  by_cases h : I64 (x + y)
  · rw [if_pos h, if_pos h]
    simp only [Out.bind, dateAdd_day h]
    exact addDays_spec (ord_le_max hc) _
  · rw [if_neg h, if_neg h]
    rfl

/-- Same-sign day counts compose exactly on a non-NULL date, overflow of `a + b` included. -/
theorem nested_day_eq_fused_of_sameSign {c : Date} (hc : c.Valid) {x y : Int}
    (hx : I64 x) (hy : I64 y) (hs : (0 ≤ x ∧ 0 ≤ y) ∨ (x ≤ 0 ∧ y ≤ 0)) :
    nested .day (some c) (some x) (some y) = fused .day (some c) (some x) (some y) := by
  have h0 := ord_le_max hc
  rw [nested_day hc hx hy, fused_day hc x y]
  have e : (ord c : Int) + (x + y) = ord c + x + y := by omega
  rw [e]
  by_cases h1 : InRange (ord c + x) <;> by_cases h2 : InRange (ord c + x + y) <;>
    by_cases h3 : I64 (x + y) <;> simp [h1, h2, h3]
  all_goals unfold InRange I64 minI64 maxI64 maxOrd at *; omega

/-- The general characterization for days, over every NULL pattern. -/
theorem nested_day_ne_fused_iff (d : Option Date) (a b : Option Int)
    (hd : ∀ c, d = some c → c.Valid) (ha : ∀ x, a = some x → I64 x)
    (hb : ∀ y, b = some y → I64 y) :
    nested .day d a b ≠ fused .day d a b ↔
      (d = none ∧ ∃ x y, a = some x ∧ b = some y ∧ ¬ I64 (x + y)) ∨
      (∃ c x, d = some c ∧ a = some x ∧ b = none ∧ ¬ InRange (ord c + x)) ∨
      (∃ c x y, d = some c ∧ a = some x ∧ b = some y ∧
        ¬ InRange (ord c + x) ∧ InRange (ord c + x + y)) := by
  cases d with
  | none =>
    cases a with
    | none => simp [nested, fused, dateAdd, arith, sumCounts, Out.bind]
    | some x =>
      cases b with
      | none => simp [nested, fused, dateAdd, arith, sumCounts, Out.bind]
      | some y =>
        simp only [nested, fused, dateAdd, arith, sumCounts, checked]
        by_cases h : I64 (x + y) <;> simp [h, Out.bind]
  | some c =>
    have hc := hd c rfl
    have h0 := ord_le_max hc
    cases a with
    | none => simp [nested, fused, dateAdd, arith, sumCounts, Out.bind]
    | some x =>
      have hx := ha x rfl
      cases b with
      | none =>
        simp only [nested, fused, sumCounts, dateAdd_day hx, addDays_spec h0]
        by_cases h1 : InRange (ord c + x) <;>
          simp [h1, Out.bind, dateAdd, arith]
      | some y =>
        have hy := hb y rfl
        rw [nested_day hc hx hy, fused_day hc x y]
        have e : (ord c : Int) + (x + y) = ord c + x + y := by omega
        rw [e]
        by_cases h1 : InRange (ord c + x) <;> by_cases h2 : InRange (ord c + x + y) <;>
          by_cases h3 : I64 (x + y) <;> simp [h1, h2, h3]
        all_goals unfold InRange I64 minI64 maxI64 maxOrd at *; omega

/-! ### Day boundaries, by evaluation -/

def minDate : Date := ⟨1, 1, 1⟩
def maxDate : Date := ⟨9999, 12, 31⟩

theorem ord_minDate : ord minDate = 0 := rfl
theorem ord_maxDate : ord maxDate = maxOrd := rfl
/-- The epoch: 1970-01-01 is day 719,162. -/
theorem ord_epoch : ord ⟨1970, 1, 1⟩ = 719162 := rfl

theorem top_plus_zero : dateAdd .day (some maxDate) (some 0) = .ok maxDate := by decide +kernel
theorem top_plus_one : dateAdd .day (some maxDate) (some 1) = .error := by decide +kernel
theorem bottom_minus_one : dateAdd .day (some minDate) (some (-1)) = .error := by decide +kernel
theorem full_span : dateAdd .day (some minDate) (some 3652058) = .ok maxDate := by decide +kernel
theorem full_span_plus_one : dateAdd .day (some minDate) (some 3652059) = .error := by
  decide +kernel

/-- One day past the top and back: the nested calls fail, the fused call returns the top. -/
theorem escape_above :
    nested .day (some maxDate) (some 1) (some (-1)) = .error ∧
      fused .day (some maxDate) (some 1) (some (-1)) = .ok maxDate := by decide +kernel

theorem escape_below :
    nested .day (some minDate) (some (-1)) (some 1) = .error ∧
      fused .day (some minDate) (some (-1)) (some 1) = .ok minDate := by decide +kernel

/-- Under `SAFE.` the escape is NULL against a date. -/
theorem safe_escape :
    safeNested .day (some maxDate) (some 1) (some (-1)) = .null ∧
      safeFused .day (some maxDate) (some 1) (some (-1)) = .ok maxDate := by decide +kernel

/-- A NULL date with an overflowing sum: NULL against an error, also under `SAFE.`. -/
theorem null_date_overflow :
    nested .day none (some maxI64) (some 1) = .null ∧
      fused .day none (some maxI64) (some 1) = .error ∧
      safeFused .day none (some maxI64) (some 1) = .error := by decide

/-- A NULL second count after an escaping first step: an error against NULL. -/
theorem escape_then_null :
    nested .day (some maxDate) (some 1) none = .error ∧
      fused .day (some maxDate) (some 1) none = .null := by decide +kernel

/-- Leap days: 2024 and 2000 have February 29, 2023 and 1900 do not. -/
theorem leap_days :
    dateAdd .day (some ⟨2024, 2, 28⟩) (some 1) = .ok ⟨2024, 2, 29⟩ ∧
      dateAdd .day (some ⟨2023, 2, 28⟩) (some 1) = .ok ⟨2023, 3, 1⟩ ∧
      dateAdd .day (some ⟨2000, 2, 28⟩) (some 1) = .ok ⟨2000, 2, 29⟩ ∧
      dateAdd .day (some ⟨1900, 2, 28⟩) (some 1) = .ok ⟨1900, 3, 1⟩ ∧
      dateSub .day (some ⟨2024, 3, 1⟩) (some 1) = .ok ⟨2024, 2, 29⟩ ∧
      dateAdd .week (some ⟨2024, 2, 22⟩) (some 1) = .ok ⟨2024, 2, 29⟩ := by decide +kernel

/-! ## Months -/

theorem total_add (c : Date) (x y : Int) : total c (x + y) = total c x + y := by
  unfold total; omega

theorem at_bounds {t : Int} (h : YearOk t) :
    (yearAt t : Int) = t / 12 ∧ (monthAt t : Int) = t % 12 + 1 ∧
      1 ≤ monthAt t ∧ monthAt t ≤ 12 := by
  unfold yearAt monthAt
  unfold YearOk at h
  omega

/-- The month count of a date produced by `add_months` is the count it came from. -/
theorem total_next {t : Int} (h : YearOk t) (dd : Nat) (y : Int) :
    total ⟨yearAt t, monthAt t, dd⟩ y = t + y := by
  have := at_bounds h
  unfold total
  simp only
  omega

/-- Nested month steps clamp twice. -/
theorem nested_month {c : Date} {x y : Int} (hx : I64 x) (hy : I64 y) :
    nested .month (some c) (some x) (some y) =
      if YearOk (total c x) then
        (if YearOk (total c x + y) then
          .ok ⟨yearAt (total c x + y), monthAt (total c x + y),
            min (min c.d (dim (yearAt (total c x)) (monthAt (total c x))))
              (dim (yearAt (total c x + y)) (monthAt (total c x + y)))⟩
        else .error)
      else .error := by
  simp only [nested, dateAdd_month hx]
  unfold addMonths
  by_cases h1 : YearOk (total c x)
  · rw [if_pos h1, if_pos h1]
    simp only [Out.bind, dateAdd_month hy]
    unfold addMonths
    rw [total_next h1]
  · rw [if_neg h1, if_neg h1]
    rfl

/-- One fused month step clamps once. -/
theorem fused_month (c : Date) (x y : Int) :
    fused .month (some c) (some x) (some y) =
      if I64 (x + y) then
        (if YearOk (total c x + y) then
          .ok ⟨yearAt (total c x + y), monthAt (total c x + y),
            min c.d (dim (yearAt (total c x + y)) (monthAt (total c x + y)))⟩
        else .error)
      else .error := by
  simp only [fused, sumCounts, checked]
  by_cases h : I64 (x + y)
  · rw [if_pos h, if_pos h]
    simp only [Out.bind, dateAdd_month h]
    unfold addMonths
    rw [total_add]
  · rw [if_neg h, if_neg h]
    rfl

/-- With both steps in range, the rewrite is exact unless the intermediate month is shorter than
both the original day and the final month. -/
theorem month_clamp_iff {c : Date} {x y : Int} (hx : I64 x) (hy : I64 y) (hxy : I64 (x + y))
    (h1 : YearOk (total c x)) (h2 : YearOk (total c x + y)) :
    nested .month (some c) (some x) (some y) = fused .month (some c) (some x) (some y) ↔
      ¬ (dim (yearAt (total c x)) (monthAt (total c x)) < c.d ∧
        dim (yearAt (total c x)) (monthAt (total c x)) <
          dim (yearAt (total c x + y)) (monthAt (total c x + y))) := by
  rw [nested_month hx hy, fused_month c x y, if_pos h1, if_pos h2, if_pos hxy, if_pos h2]
  simp only [Out.ok.injEq, Date.mk.injEq, true_and]
  omega

/-- Mid-month control: a day of at most 28 never clamps, so only a range escape can differ. -/
theorem month_mid_control {c : Date} (hd : c.d ≤ 28) {x y : Int} (hx : I64 x) (hy : I64 y)
    (hxy : I64 (x + y)) (h1 : YearOk (total c x)) :
    nested .month (some c) (some x) (some y) = fused .month (some c) (some x) (some y) := by
  by_cases h2 : YearOk (total c x + y)
  · have := dim_bounds (yearAt (total c x)) (monthAt (total c x))
    exact (month_clamp_iff hx hy hxy h1 h2).2 (by omega)
  · rw [nested_month hx hy, fused_month c x y, if_pos h1, if_neg h2, if_pos hxy, if_neg h2]

/-- The general characterization for months, over every NULL pattern. -/
theorem nested_month_ne_fused_iff (d : Option Date) (a b : Option Int)
    (hd : ∀ c, d = some c → c.Valid) (ha : ∀ x, a = some x → I64 x)
    (hb : ∀ y, b = some y → I64 y) :
    nested .month d a b ≠ fused .month d a b ↔
      (d = none ∧ ∃ x y, a = some x ∧ b = some y ∧ ¬ I64 (x + y)) ∨
      (∃ c x, d = some c ∧ a = some x ∧ b = none ∧ ¬ YearOk (total c x)) ∨
      (∃ c x y, d = some c ∧ a = some x ∧ b = some y ∧
        ¬ YearOk (total c x) ∧ YearOk (total c x + y)) ∨
      (∃ c x y, d = some c ∧ a = some x ∧ b = some y ∧
        YearOk (total c x) ∧ YearOk (total c x + y) ∧
        dim (yearAt (total c x)) (monthAt (total c x)) < c.d ∧
        dim (yearAt (total c x)) (monthAt (total c x)) <
          dim (yearAt (total c x + y)) (monthAt (total c x + y))) := by
  cases d with
  | none =>
    cases a with
    | none => simp [nested, fused, dateAdd, arith, sumCounts, Out.bind]
    | some x =>
      cases b with
      | none => simp [nested, fused, dateAdd, arith, sumCounts, Out.bind]
      | some y =>
        simp only [nested, fused, dateAdd, arith, sumCounts, checked]
        by_cases h : I64 (x + y) <;> simp [h, Out.bind]
  | some c =>
    obtain ⟨hy1, hy9, hm1, hm12, _, _⟩ := hd c rfl
    cases a with
    | none => simp [nested, fused, dateAdd, arith, sumCounts, Out.bind]
    | some x =>
      have hx := ha x rfl
      cases b with
      | none =>
        simp only [nested, fused, sumCounts, dateAdd_month hx]
        unfold addMonths
        by_cases h1 : YearOk (total c x) <;>
          simp [h1, Out.bind, dateAdd, arith]
      | some y =>
        have hy := hb y rfl
        by_cases h3 : I64 (x + y)
        · by_cases h1 : YearOk (total c x)
          · by_cases h2 : YearOk (total c x + y)
            · have := month_clamp_iff hx hy h3 h1 h2
              simp only [ne_eq, this, Decidable.not_not]
              simp [h1, h2]
            · rw [nested_month hx hy, fused_month c x y]
              simp [h1, h2, h3]
          · rw [nested_month hx hy, fused_month c x y]
            by_cases h2 : YearOk (total c x + y) <;> simp [h1, h2, h3]
        · have h2 : ¬ YearOk (total c x + y) := by
            unfold YearOk total I64 minI64 maxI64 at *
            omega
          rw [nested_month hx hy, fused_month c x y]
          by_cases h1 : YearOk (total c x) <;> simp [h1, h2, h3]

theorem yearAt_monthAt {Y M : Nat} (hM : 1 ≤ M ∧ M ≤ 12) {t : Int}
    (h : t = (Y : Int) * 12 + ((M : Int) - 1)) : yearAt t = Y ∧ monthAt t = M := by
  unfold yearAt monthAt
  omega

/-- January 31, plus one month twice against plus two months, in every year 1 to 9999: the
nested calls clamp to February and land on March 29 or March 28. -/
theorem jan31_general {y : Nat} (h1 : 1 ≤ y) (h9 : y ≤ 9999) :
    nested .month (some ⟨y, 1, 31⟩) (some 1) (some 1) =
        .ok ⟨y, 3, if isLeap y then 29 else 28⟩ ∧
      fused .month (some ⟨y, 1, 31⟩) (some 1) (some 1) = .ok ⟨y, 3, 31⟩ := by
  have i1 : I64 1 := by decide
  have i2 : I64 (1 + 1) := by decide
  have hA := yearAt_monthAt (Y := y) (M := 2) (by omega) (t := total ⟨y, 1, 31⟩ 1)
    (by unfold total; dsimp only; omega)
  have hB := yearAt_monthAt (Y := y) (M := 3) (by omega) (t := total ⟨y, 1, 31⟩ 1 + 1)
    (by unfold total; dsimp only; omega)
  have o1 : YearOk (total ⟨y, 1, 31⟩ 1) := by unfold YearOk total; dsimp only; omega
  have o2 : YearOk (total ⟨y, 1, 31⟩ 1 + 1) := by unfold YearOk total; dsimp only; omega
  rw [nested_month i1 i1, fused_month, if_pos o1, if_pos o2, if_pos i2, if_pos o2,
    hA.1, hA.2, hB.1, hB.2]
  refine ⟨?_, rfl⟩
  rw [dim_feb]
  cases isLeap y <;> rfl

/-- From January 29 the rewrite is exact if and only if the year is a leap year. -/
theorem jan29_general {y : Nat} (h1 : 1 ≤ y) (h9 : y ≤ 9999) :
    nested .month (some ⟨y, 1, 29⟩) (some 1) (some 1) =
        fused .month (some ⟨y, 1, 29⟩) (some 1) (some 1) ↔ isLeap y = true := by
  have i1 : I64 1 := by decide
  have i2 : I64 (1 + 1) := by decide
  have hA := yearAt_monthAt (Y := y) (M := 2) (by omega) (t := total ⟨y, 1, 29⟩ 1)
    (by unfold total; dsimp only; omega)
  have hB := yearAt_monthAt (Y := y) (M := 3) (by omega) (t := total ⟨y, 1, 29⟩ 1 + 1)
    (by unfold total; dsimp only; omega)
  have o1 : YearOk (total ⟨y, 1, 29⟩ 1) := by unfold YearOk total; dsimp only; omega
  have o2 : YearOk (total ⟨y, 1, 29⟩ 1 + 1) := by unfold YearOk total; dsimp only; omega
  rw [month_clamp_iff i1 i1 i2 o1 o2, hA.1, hA.2, hB.1, hB.2, dim_feb, show dim y 3 = 31 from rfl]
  dsimp only
  cases isLeap y <;> decide

/-! ### Month examples, by evaluation -/

/-- `DATE_ADD(DATE '2024-01-31', INTERVAL 1 MONTH)` is 2024-02-29, as in `kumosql-eval`'s
`eval.rs`; the nested and fused forms are 2024-03-29 and 2024-03-31, the two `DATETIME`
results of the sqlglot intake test. -/
theorem leap_2024 :
    dateAdd .month (some ⟨2024, 1, 31⟩) (some 1) = .ok ⟨2024, 2, 29⟩ ∧
      nested .month (some ⟨2024, 1, 31⟩) (some 1) (some 1) = .ok ⟨2024, 3, 29⟩ ∧
      fused .month (some ⟨2024, 1, 31⟩) (some 1) (some 1) = .ok ⟨2024, 3, 31⟩ := by decide

theorem common_2023 :
    nested .month (some ⟨2023, 1, 31⟩) (some 1) (some 1) = .ok ⟨2023, 3, 28⟩ ∧
      fused .month (some ⟨2023, 1, 31⟩) (some 1) (some 1) = .ok ⟨2023, 3, 31⟩ := by decide

theorem jan29_2024 :
    nested .month (some ⟨2024, 1, 29⟩) (some 1) (some 1) = .ok ⟨2024, 3, 29⟩ ∧
      fused .month (some ⟨2024, 1, 29⟩) (some 1) (some 1) = .ok ⟨2024, 3, 29⟩ := by decide

theorem jan29_2023 :
    nested .month (some ⟨2023, 1, 29⟩) (some 1) (some 1) = .ok ⟨2023, 3, 28⟩ ∧
      fused .month (some ⟨2023, 1, 29⟩) (some 1) (some 1) = .ok ⟨2023, 3, 29⟩ := by decide

/-- 1900 is not a leap year (divisible by 100), 2000 is (divisible by 400). -/
theorem jan29_1900 :
    nested .month (some ⟨1900, 1, 29⟩) (some 1) (some 1) = .ok ⟨1900, 3, 28⟩ ∧
      fused .month (some ⟨1900, 1, 29⟩) (some 1) (some 1) = .ok ⟨1900, 3, 29⟩ := by decide

theorem jan29_2000 :
    nested .month (some ⟨2000, 1, 29⟩) (some 1) (some 1) = .ok ⟨2000, 3, 29⟩ ∧
      fused .month (some ⟨2000, 1, 29⟩) (some 1) (some 1) = .ok ⟨2000, 3, 29⟩ := by decide

/-- The mid-month control. -/
theorem mid_month_2024 :
    nested .month (some ⟨2024, 1, 15⟩) (some 1) (some 1) = .ok ⟨2024, 3, 15⟩ ∧
      fused .month (some ⟨2024, 1, 15⟩) (some 1) (some 1) = .ok ⟨2024, 3, 15⟩ := by decide

/-- Opposite signs clamp too: February 29 plus a year and back is February 28. -/
theorem leap_day_round_trip :
    nested .month (some ⟨2024, 2, 29⟩) (some 12) (some (-12)) = .ok ⟨2024, 2, 28⟩ ∧
      fused .month (some ⟨2024, 2, 29⟩) (some 12) (some (-12)) = .ok ⟨2024, 2, 29⟩ ∧
      dateAdd .year (some ⟨2024, 2, 29⟩) (some 1) = .ok ⟨2025, 2, 28⟩ ∧
      dateAdd .quarter (some ⟨2023, 11, 30⟩) (some 1) = .ok ⟨2024, 2, 29⟩ := by decide

/-- A month past the top and back: an error against a date. -/
theorem month_escape_above :
    nested .month (some maxDate) (some 1) (some (-1)) = .error ∧
      fused .month (some maxDate) (some 1) (some (-1)) = .ok maxDate ∧
      dateAdd .month (some minDate) (some (-1)) = .error := by decide

#print axioms ord_ofOrd
#print axioms ofOrd_ord
#print axioms ofOrd_valid
#print axioms ord_le_max
#print axioms addDays_spec
#print axioms dateSub_eq_dateAdd_neg
#print axioms dateSub_min
#print axioms nested_day
#print axioms fused_day
#print axioms nested_day_eq_fused_of_sameSign
#print axioms nested_day_ne_fused_iff
#print axioms top_plus_zero
#print axioms top_plus_one
#print axioms bottom_minus_one
#print axioms full_span
#print axioms full_span_plus_one
#print axioms escape_above
#print axioms escape_below
#print axioms safe_escape
#print axioms null_date_overflow
#print axioms escape_then_null
#print axioms leap_days
#print axioms nested_month
#print axioms fused_month
#print axioms month_clamp_iff
#print axioms month_mid_control
#print axioms nested_month_ne_fused_iff
#print axioms jan31_general
#print axioms jan29_general
#print axioms leap_2024
#print axioms common_2023
#print axioms jan29_2024
#print axioms jan29_2023
#print axioms jan29_1900
#print axioms jan29_2000
#print axioms mid_month_2024
#print axioms leap_day_round_trip
#print axioms month_escape_above

end RuleResearch.DateAdd
