/-!
FLOAT64 to INT64 casts (#368).

A self-contained reference model, written for this experiment. It imports nothing and uses
only exact `Nat` and `Int` arithmetic: no floating-point operation of Lean or of the host is
used anywhere, in definitions or in proofs.

Layers:

1. `roundQ n d` rounds the rational `n / d` (`d > 0`) to the nearest integer, ties away from
   zero, as BigQuery documents for `CAST(x AS INT64)` from FLOAT64 and as Rust's `f64::round`
   documents. `roundQ_eq_iff` characterizes it completely. General properties: nearest
   (`roundQ_near`, `roundQ_nearest`), ties away from zero (`roundQ_tie`), odd symmetry
   (`roundQ_neg`), integers fixed (`roundQ_int`), scale invariance (`roundQ_scale`) and
   monotonicity across denominators (`roundQ_mono`).
2. `castQ n d` is the cast of a finite rational: the rounded value if it lies in
   `[-2^63, 2^63 - 1]`, otherwise an out-of-range error. `castQ_ok_iff` gives the exact,
   asymmetric real boundary: the cast succeeds iff `-2^63 - 1/2 < x < 2^63 - 1/2`.
3. `decode` reads raw IEEE 754 binary64 bits (a `UInt64`) into NaN, an infinity or a finite
   value `±m * 2^e`. `cast` and `safeCast` take a SQL FLOAT64 value, `Option UInt64` with
   `none` for NULL. `castBits` and `safeCastBits` are the executable entry points for replay:
   a Rust test can print `f64::to_bits` and the observed outcome and check it here by
   `decide`. `binary64_cast_ok_iff`: on binary64 inputs the boundary becomes the half-open
   interval `[-2^63, 2^63)`, because no binary64 value lies in either half-unit gap.
4. Models of the two Rust casts, read from the source at origin/main `f8eed43f`:
   * `evalCast` is `float_to_int` in `crates/kumosql-eval/src/value.rs` (line 952) as called
     from `cast` (line 1018). `evalCast_eq` proves it equal to the reference on every input.
   * `proverCast` is the FLOAT64 arm of `cast` in `crates/kumosql-prover/src/eval.rs`
     (line 1788), which rejects `|round(x)| >= 9.2e18`. `prover_ok_sound` shows it never
     returns a wrong value; `prover_disagree_iff` shows it disagrees exactly on the in-range
     inputs with `|round(x)| >= 9200000000000000000`, and `control_prover_921` is the
     concrete counterexample `CAST(9.21e18 AS INT64)`.

Fidelity assumptions, not checked here:

* Rust's `f64::round` returns the binary64 value of `roundQ` of its input. Its documentation
  says "Rounds half-way cases away from 0.0". `binary64_round_exact` shows that this integer
  is always a binary64 value (either the input itself or of magnitude at most 2^52), so the
  rounding step itself is exact and the following comparisons are exact.
* `(1u64 << 63) as f64` and the literal `9.2e18` are exactly `2^63` and
  `9200000000000000000`; `control_92_exact` checks the bits of the latter.
* `r as i64` is exact for an integer-valued `r` in range; Rust's saturating `as` only matters
  outside the range, which both Rust casts reject first.
* SQL literals such as `9.21e18` are parsed by a correctly rounded parser. The controls use
  the bit patterns of the parsed values; `9.21e18` and `9.2e18` are exact binary64 values.
* BigQuery itself was not queried. Its documented rule is "round half away from zero, error
  on overflow or non-finite input; SAFE_CAST returns NULL on error".

Limitations: errors carry a reason (`nonFinite` or `outOfRange`, the two messages of
`kumosql-eval`), but `proverCast` reports both as `outOfRange` because its Rust message
("cast overflow") does not distinguish them; comparisons with it use `Out.observe`, which
forgets reasons. NaN payloads and signs are not distinguished. The model covers only
FLOAT64 to INT64, not NUMERIC, BIGNUMERIC, STRING or BOOL sources.
-/

namespace RuleResearch.Int64Cast

/-! ## Exact rounding of rationals, ties away from zero -/

/-- Round `a / d` (`a, d : Nat`) to the nearest natural number, ties upward. -/
def roundMag (a d : Nat) : Nat := (2 * a + d) / (2 * d)

/-- Round `n / d` to the nearest integer, ties away from zero. -/
def roundQ (n : Int) (d : Nat) : Int :=
  if n < 0 then -((roundMag n.natAbs d : Nat) : Int) else ((roundMag n.natAbs d : Nat) : Int)

theorem roundMag_spec {a d : Nat} (hd : 0 < d) :
    2 * (d * roundMag a d) ≤ 2 * a + d ∧ 2 * a + d < 2 * (d * roundMag a d) + 2 * d := by
  have h1 := Nat.div_add_mod (2 * a + d) (2 * d)
  have h2 := Nat.mod_lt (2 * a + d) (show 2 * d > 0 by omega)
  unfold roundMag
  rw [Nat.mul_assoc] at h1
  omega

private theorem mul_step {d x y : Int} (hd : 0 ≤ d) (h : x + 1 ≤ y) : d * x + d ≤ d * y := by
  have := Int.mul_le_mul_of_nonneg_left h hd
  rwa [Int.mul_add, Int.mul_one] at this

private theorem mul_mono {d x y : Int} (hd : 0 ≤ d) (h : x ≤ y) : d * x ≤ d * y :=
  Int.mul_le_mul_of_nonneg_left h hd

/-- The two half-open intervals that define rounding half away from zero:
`r - 1/2 ≤ x < r + 1/2` when `x ≥ 0`, and `r - 1/2 < x ≤ r + 1/2` when `x < 0`. -/
def Rounds (n : Int) (d : Nat) (r : Int) : Prop :=
  (0 ≤ n → 2 * ((d : Int) * r) ≤ 2 * n + d ∧ 2 * n + d < 2 * ((d : Int) * r) + 2 * d) ∧
  (n < 0 → 2 * ((d : Int) * r) < 2 * n + d ∧ 2 * n ≤ 2 * ((d : Int) * r) + d)

theorem roundQ_rounds {n : Int} {d : Nat} (hd : 0 < d) : Rounds n d (roundQ n d) := by
  have ⟨h1, h2⟩ := roundMag_spec (a := n.natAbs) hd
  have h1' : ((2 * (d * roundMag n.natAbs d) : Nat) : Int) ≤ ((2 * n.natAbs + d : Nat) : Int) :=
    Int.ofNat_le.mpr h1
  have h2' : ((2 * n.natAbs + d : Nat) : Int) < ((2 * (d * roundMag n.natAbs d) + 2 * d : Nat) : Int) :=
    Int.ofNat_lt.mpr h2
  simp only [Int.natCast_add, Int.natCast_mul] at h1' h2'
  unfold roundQ Rounds
  constructor
  · intro hn
    have : ((n.natAbs : Nat) : Int) = n := Int.natAbs_of_nonneg hn
    rw [if_neg (by omega)]
    omega
  · intro hn
    have : ((n.natAbs : Nat) : Int) = -n := by omega
    rw [if_pos hn, Int.mul_neg]
    omega

theorem roundQ_nonneg {n : Int} {d : Nat} (hn : 0 ≤ n) : 0 ≤ roundQ n d := by
  unfold roundQ; rw [if_neg (by omega)]; omega

theorem roundQ_nonpos {n : Int} {d : Nat} (hn : n < 0) : roundQ n d ≤ 0 := by
  unfold roundQ; rw [if_pos hn]; omega

/-- The defining intervals determine the rounded value. -/
theorem rounds_unique {n : Int} {d : Nat} {r s : Int} (hd : 0 < d)
    (hr : Rounds n d r) (hs : Rounds n d s) : r = s := by
  have hd' : (0 : Int) ≤ d := by omega
  rcases Int.lt_trichotomy r s with h | h | h
  · have := mul_step hd' h
    rcases Int.lt_or_le n 0 with hn | hn
    · have := hr.2 hn; have := hs.2 hn; omega
    · have := hr.1 hn; have := hs.1 hn; omega
  · exact h
  · have := mul_step hd' h
    rcases Int.lt_or_le n 0 with hn | hn
    · have := hr.2 hn; have := hs.2 hn; omega
    · have := hr.1 hn; have := hs.1 hn; omega

/-- Complete characterization of `roundQ`. -/
theorem roundQ_eq_iff {n : Int} {d : Nat} {r : Int} (hd : 0 < d) :
    roundQ n d = r ↔ Rounds n d r :=
  ⟨fun h => h ▸ roundQ_rounds hd, fun h => rounds_unique hd (roundQ_rounds hd) h⟩

/-- Rounding error at most one half: `|x - roundQ x| ≤ 1/2`, scaled by `2 d`. -/
theorem roundQ_near {n : Int} {d : Nat} (hd : 0 < d) :
    -(d : Int) ≤ 2 * n - 2 * ((d : Int) * roundQ n d) ∧
      2 * n - 2 * ((d : Int) * roundQ n d) ≤ d := by
  have h := roundQ_rounds (n := n) hd
  rcases Int.lt_or_le n 0 with hn | hn
  · have := h.2 hn; omega
  · have := h.1 hn; omega

/-- `roundQ` is a nearest integer: no integer `k` is strictly closer to `n / d`.
Distances are scaled by `2 d`. -/
theorem roundQ_nearest {n : Int} {d : Nat} (hd : 0 < d) (k : Int) :
    (2 * n - 2 * ((d : Int) * roundQ n d)).natAbs ≤ (2 * n - 2 * ((d : Int) * k)).natAbs := by
  have hd' : (0 : Int) ≤ d := by omega
  have ⟨h1, h2⟩ := roundQ_near (n := n) hd
  rcases Int.lt_trichotomy k (roundQ n d) with h | h | h
  · have := mul_step hd' h; omega
  · subst h; omega
  · have := mul_step hd' h; omega

/-- Ties go away from zero: when `n / d` is exactly halfway between two integers, the
result is the one of larger magnitude. -/
theorem roundQ_tie {n : Int} {d : Nat} (hd : 0 < d)
    (tie : 2 * n - 2 * ((d : Int) * roundQ n d) = d ∨
      2 * n - 2 * ((d : Int) * roundQ n d) = -(d : Int)) :
    (0 ≤ n → 2 * ((d : Int) * roundQ n d) = 2 * n + d) ∧
      (n < 0 → 2 * ((d : Int) * roundQ n d) = 2 * n - d) := by
  have h := roundQ_rounds (n := n) hd
  constructor
  · intro hn; have := h.1 hn; omega
  · intro hn; have := h.2 hn; omega

theorem roundQ_int {d : Nat} (hd : 0 < d) (k : Int) : roundQ (k * d) d = k := by
  apply (roundQ_eq_iff hd).mpr
  unfold Rounds
  rw [Int.mul_comm k]
  constructor <;> intro <;> omega

theorem roundQ_neg {n : Int} {d : Nat} (hd : 0 < d) : roundQ (-n) d = -roundQ n d := by
  by_cases h0 : n = 0
  · subst h0
    have := roundQ_int hd 0
    rw [Int.zero_mul] at this
    rw [Int.neg_zero, this, Int.neg_zero]
  apply (roundQ_eq_iff hd).mpr
  have h := roundQ_rounds (n := n) hd
  unfold Rounds at *
  rw [Int.mul_neg]
  rcases Int.lt_or_le n 0 with hn | hn
  · have := h.2 hn; constructor <;> intro <;> omega
  · have := h.1 hn; constructor <;> intro <;> omega

theorem roundQ_scale {n : Int} {d c : Nat} (hc : 0 < c) :
    roundQ (n * c) (d * c) = roundQ n d := by
  have hm : roundMag (n * c).natAbs (d * c) = roundMag n.natAbs d := by
    unfold roundMag
    rw [Int.natAbs_mul, Int.natAbs_natCast,
      show 2 * (n.natAbs * c) + d * c = (2 * n.natAbs + d) * c by
        rw [Nat.add_mul, Nat.mul_assoc],
      show 2 * (d * c) = (2 * d) * c by rw [Nat.mul_assoc]]
    exact Nat.mul_div_mul_right _ _ hc
  have hs : (n * c < 0) ↔ (n < 0) := by
    have hc' : (0 : Int) < c := by omega
    constructor
    · intro h; rcases Int.lt_or_le n 0 with hn | hn
      · exact hn
      · have := Int.mul_nonneg hn (Int.le_of_lt hc'); omega
    · intro h; exact Int.mul_neg_of_neg_of_pos h hc'
  unfold roundQ
  rw [hm]
  by_cases h : n < 0
  · rw [if_pos (hs.mpr h), if_pos h]
  · rw [if_neg (fun h' => h (hs.mp h')), if_neg h]

theorem roundQ_mono_num {m₁ m₂ : Int} {d : Nat} (hd : 0 < d) (h : m₁ ≤ m₂) :
    roundQ m₁ d ≤ roundQ m₂ d := by
  have hd' : (0 : Int) ≤ d := by omega
  have r₁ := roundQ_rounds (n := m₁) hd
  have r₂ := roundQ_rounds (n := m₂) hd
  apply Int.not_lt.mp
  intro hlt
  have := mul_step hd' hlt
  rcases Int.lt_or_le m₁ 0 with h₁ | h₁
  · have := r₁.2 h₁
    rcases Int.lt_or_le m₂ 0 with h₂ | h₂
    · have := r₂.2 h₂; omega
    · have := r₂.1 h₂; omega
  · have := r₁.1 h₁; have := r₂.1 (by omega); omega

/-- Monotone across denominators: `n₁ / d₁ ≤ n₂ / d₂` implies the same order after rounding. -/
theorem roundQ_mono {n₁ n₂ : Int} {d₁ d₂ : Nat} (h₁ : 0 < d₁) (h₂ : 0 < d₂)
    (h : n₁ * d₂ ≤ n₂ * d₁) : roundQ n₁ d₁ ≤ roundQ n₂ d₂ := by
  rw [← roundQ_scale (n := n₁) (d := d₁) h₂, ← roundQ_scale (n := n₂) (d := d₂) h₁,
    Nat.mul_comm d₂ d₁]
  exact roundQ_mono_num (Nat.mul_pos h₁ h₂) h

/-! ## The cast of a finite value -/

inductive CastError where
  /-- NaN or an infinity. -/
  | nonFinite
  /-- The rounded value is not an INT64. -/
  | outOfRange
  deriving DecidableEq, Repr

/-- Outcome of a cast: SQL NULL, an INT64 value, or a runtime error. -/
inductive Out where
  | null
  | int (v : Int)
  | error (e : CastError)
  deriving DecidableEq, Repr

/-- What a query observes: NULL, a value, or that it failed, whatever the message. -/
def Out.observe : Out → Option (Option Int)
  | .null => some none
  | .int v => some (some v)
  | .error _ => none

/-- `-2^63` -/
def int64Min : Int := -9223372036854775808
/-- `2^63 - 1` -/
def int64Max : Int := 9223372036854775807

/-- Reference cast of the finite rational `n / d`. -/
def castQ (n : Int) (d : Nat) : Out :=
  if int64Min ≤ roundQ n d ∧ roundQ n d ≤ int64Max then .int (roundQ n d)
  else .error .outOfRange

theorem castQ_cases (n : Int) (d : Nat) :
    (castQ n d = .int (roundQ n d) ∧ int64Min ≤ roundQ n d ∧ roundQ n d ≤ int64Max) ∨
      (castQ n d = .error .outOfRange ∧ ¬(int64Min ≤ roundQ n d ∧ roundQ n d ≤ int64Max)) := by
  unfold castQ
  by_cases h : int64Min ≤ roundQ n d ∧ roundQ n d ≤ int64Max
  · exact Or.inl ⟨if_pos h, h⟩
  · exact Or.inr ⟨if_neg h, h⟩

/-- The asymmetric real boundary: the cast of `x = n / d` succeeds exactly when
`-2^63 - 1/2 < x < 2^63 - 1/2`. Both halves are excluded because ties go away from zero:
`2^63 - 1/2` rounds to `2^63` and `-2^63 - 1/2` to `-2^63 - 1`, while `-2^63 + 1/2`
rounds to `-2^63`, which is in range. -/
theorem castQ_ok_iff {n : Int} {d : Nat} (hd : 0 < d) :
    (∃ v, castQ n d = .int v) ↔
      -(18446744073709551617 * (d : Int)) < 2 * n ∧ 2 * n < 18446744073709551615 * (d : Int) := by
  have hd' : (0 : Int) ≤ d := by omega
  have h := roundQ_rounds (n := n) hd
  have lo := mul_mono hd' (x := -9223372036854775808) (y := roundQ n d)
  have hi := mul_mono hd' (x := roundQ n d) (y := 9223372036854775807)
  have lo' := mul_step hd' (x := roundQ n d) (y := -9223372036854775808)
  have hi' := mul_step hd' (x := 9223372036854775807) (y := roundQ n d)
  rw [Int.mul_comm _ (-9223372036854775808)] at lo lo'
  rw [Int.mul_comm _ 9223372036854775807] at hi hi'
  have p := roundQ_nonneg (n := n) (d := d)
  have q := roundQ_nonpos (n := n) (d := d)
  rcases castQ_cases n d with ⟨e, r⟩ | ⟨e, r⟩ <;> unfold int64Min int64Max at r
  · rw [e]
    simp only [Out.int.injEq, exists_eq', true_iff]
    rcases Int.lt_or_le n 0 with hn | hn
    · have := h.2 hn; have := lo r.1; have := q hn; omega
    · have := h.1 hn; have := hi r.2; have := p hn; omega
  · rw [e]
    simp only [reduceCtorEq, exists_false, false_iff]
    intro ⟨b1, b2⟩
    apply r
    rcases Int.lt_or_le n 0 with hn | hn
    · have := h.2 hn; have := q hn
      refine ⟨?_, by omega⟩
      apply Int.not_lt.mp; intro c; have := lo' (by omega); omega
    · have := h.1 hn; have := p hn
      refine ⟨by omega, ?_⟩
      apply Int.not_lt.mp; intro c; have := hi' (by omega); omega

/-! ## Binary64 bits -/

/-- A decoded binary64 value: NaN, a signed infinity, or `(-1)^neg * m * 2^e`. -/
inductive F64 where
  | nan
  | inf (neg : Bool)
  | fin (neg : Bool) (m : Nat) (e : Int)
  deriving DecidableEq, Repr

/-- IEEE 754 binary64: sign bit 63, exponent bits 52..62, fraction bits 0..51. -/
def decode (b : UInt64) : F64 :=
  let x : Nat := b.toNat
  let neg : Bool := decide (x / 2 ^ 63 = 1)
  let ex : Nat := x / 2 ^ 52 % 2 ^ 11
  let fr : Nat := x % 2 ^ 52
  if ex = 2047 then (if fr = 0 then .inf neg else .nan)
  else if ex = 0 then .fin neg fr (-1074)
  else .fin neg (fr + 2 ^ 52) ((ex : Int) - 1075)

/-- The exact value of `(-1)^neg * m * 2^e` as a numerator and a positive denominator. -/
def finQ (neg : Bool) (m : Nat) (e : Int) : Int × Nat :=
  let mag : Nat := if 0 ≤ e then m * 2 ^ e.toNat else m
  ((if neg then -(mag : Int) else mag), if 0 ≤ e then 1 else 2 ^ (-e).toNat)

/-- `CAST(x AS INT64)` for a FLOAT64 `x`; `none` is SQL NULL. -/
def cast : Option UInt64 → Out
  | none => .null
  | some b =>
    match decode b with
    | .nan | .inf _ => .error .nonFinite
    | .fin s m e => castQ (finQ s m e).1 (finQ s m e).2

/-- `SAFE_CAST(x AS INT64)`: NULL instead of any error. -/
def safeCast (x : Option UInt64) : Out :=
  match cast x with
  | .error _ => .null
  | o => o

/-- Executable entry points for Rust replay from `f64::to_bits`. -/
def castBits (b : UInt64) : Out := cast (some b)
def safeCastBits (b : UInt64) : Out := safeCast (some b)

theorem decode_fin {b : UInt64} {s : Bool} {m : Nat} {e : Int} (h : decode b = .fin s m e) :
    m < 2 ^ 53 ∧ -1074 ≤ e ∧ e ≤ 971 := by
  have h1 : b.toNat < 2 ^ 64 := b.toNat_lt
  unfold decode at h
  dsimp only at h
  split at h
  · split at h <;> cases h
  · split at h
    · cases h; omega
    · cases h; omega

theorem finQ_den_pos (s : Bool) (m : Nat) (e : Int) : 0 < (finQ s m e).2 := by
  unfold finQ
  by_cases he : 0 ≤ e
  · simp [he]
  · simp only [he, if_false]; exact Nat.two_pow_pos _

theorem cast_fin {b : UInt64} {s : Bool} {m : Nat} {e : Int} (h : decode b = .fin s m e) :
    cast (some b) = castQ (finQ s m e).1 (finQ s m e).2 := by
  simp only [cast, h]

theorem cast_nan {b : UInt64} (h : decode b = .nan) : cast (some b) = .error .nonFinite := by
  simp only [cast, h]

theorem cast_inf {b : UInt64} {s : Bool} (h : decode b = .inf s) :
    cast (some b) = .error .nonFinite := by
  simp only [cast, h]

theorem cast_null : cast none = .null := rfl
theorem safeCast_null : safeCast none = .null := rfl

theorem castQ_ne_null (n : Int) (d : Nat) : castQ n d ≠ .null := by
  rcases castQ_cases n d with ⟨e, _⟩ | ⟨e, _⟩ <;> rw [e] <;> simp

theorem castQ_ne_nonFinite (n : Int) (d : Nat) : castQ n d ≠ .error .nonFinite := by
  rcases castQ_cases n d with ⟨e, _⟩ | ⟨e, _⟩ <;> rw [e] <;> simp

/-- CAST of a non-NULL value never yields NULL. -/
theorem cast_some_ne_null (b : UInt64) : cast (some b) ≠ .null := by
  cases hb : decode b with
  | nan => rw [cast_nan hb]; simp
  | inf s => rw [cast_inf hb]; simp
  | fin s m e => rw [cast_fin hb]; exact castQ_ne_null _ _

/-- NULL in, NULL out; otherwise SAFE_CAST is NULL exactly where CAST fails, and equals
CAST where CAST returns a value. -/
theorem safeCast_spec (x : Option UInt64) :
    (safeCast x = .null ↔ x = none ∨ ∃ e, cast x = .error e) ∧
      ∀ v, safeCast x = .int v ↔ cast x = .int v := by
  cases x with
  | none => simp [safeCast, cast]
  | some b =>
    have hn := cast_some_ne_null b
    unfold safeCast
    generalize cast (some b) = o at *
    cases o <;> simp_all

/-- Every successful cast is an INT64. -/
theorem cast_range {x : Option UInt64} {v : Int} (h : cast x = .int v) :
    int64Min ≤ v ∧ v ≤ int64Max := by
  cases x with
  | none => cases h
  | some b =>
    cases hb : decode b with
    | nan => rw [cast_nan hb] at h; cases h
    | inf s => rw [cast_inf hb] at h; cases h
    | fin s m e =>
      rw [cast_fin hb] at h
      rcases castQ_cases (finQ s m e).1 (finQ s m e).2 with ⟨e', r⟩ | ⟨e', _⟩ <;> rw [e'] at h
      · cases h; exact r
      · cases h

/-- The cast fails as non-finite exactly on NaN and the infinities (exponent field 2047). -/
theorem cast_nonFinite_iff (b : UInt64) :
    cast (some b) = .error .nonFinite ↔ b.toNat / 2 ^ 52 % 2 ^ 11 = 2047 := by
  by_cases h : b.toNat / 2 ^ 52 % 2 ^ 11 = 2047
  · have hd : decode b = .nan ∨ ∃ s, decode b = .inf s := by
      unfold decode; simp only [h, if_true]; split
      · exact Or.inr ⟨_, rfl⟩
      · exact Or.inl rfl
    simp only [h, iff_true]
    rcases hd with hd | ⟨s, hd⟩
    · exact cast_nan hd
    · exact cast_inf hd
  · have hd : ∃ s m e, decode b = .fin s m e := by
      unfold decode; simp only [h, if_false]; split
      · exact ⟨_, _, _, rfl⟩
      · exact ⟨_, _, _, rfl⟩
    simp only [h, iff_false]
    have ⟨s, m, e, hd⟩ := hd
    rw [cast_fin hd]
    exact castQ_ne_nonFinite _ _

/-- A finite binary64 value is an integer, or has magnitude below `2^52`. -/
theorem finQ_shape {b : UInt64} {s : Bool} {m : Nat} {e : Int} (h : decode b = .fin s m e) :
    (finQ s m e).2 = 1 ∨
      (2 ≤ (finQ s m e).2 ∧ 2 * (finQ s m e).1.natAbs < 2 ^ 53 * (finQ s m e).2) := by
  have ⟨hm, _, _⟩ := decode_fin h
  unfold finQ
  by_cases he : 0 ≤ e
  · left; simp [he]
  · right
    simp only [he, if_false]
    have hk : (-e).toNat = ((-e).toNat - 1) + 1 := by omega
    rw [hk, Nat.pow_succ]
    have : 1 ≤ 2 ^ ((-e).toNat - 1) := Nat.two_pow_pos _
    have ha : (if s = true then -(m : Int) else (m : Int)).natAbs = m := by
      split <;> simp
    rw [ha]
    constructor
    · omega
    · have := Nat.mul_le_mul_left (2 ^ 53) this
      rw [← Nat.mul_assoc]
      omega

/-- On binary64 inputs the boundary is the half-open interval `[-2^63, 2^63)`: no binary64
value lies in `[2^63 - 1/2, 2^63)` or in `(-2^63 - 1/2, -2^63)`, so `castQ_ok_iff` reduces to
this. In particular `-2^63` casts and `2^63` fails. -/
theorem binary64_cast_ok_iff {b : UInt64} {s : Bool} {m : Nat} {e : Int}
    (h : decode b = .fin s m e) :
    (∃ v, castBits b = .int v) ↔
      -(9223372036854775808 * ((finQ s m e).2 : Int)) ≤ (finQ s m e).1 ∧
        (finQ s m e).1 < 9223372036854775808 * ((finQ s m e).2 : Int) := by
  have ok := castQ_ok_iff (n := (finQ s m e).1) (finQ_den_pos s m e)
  unfold castBits
  rw [cast_fin h, ok]
  rcases finQ_shape h with h1 | ⟨h2, h3⟩
  · rw [h1]; omega
  · omega

/-- `f64::round` is exact on binary64 inputs: the rounded integer is the input itself when
the input is an integer, and otherwise has magnitude at most `2^52`. Every integer of
magnitude at most `2^53` is a binary64 value. -/
theorem binary64_round_exact {b : UInt64} {s : Bool} {m : Nat} {e : Int}
    (h : decode b = .fin s m e) :
    ((finQ s m e).2 = 1 ∧ roundQ (finQ s m e).1 (finQ s m e).2 = (finQ s m e).1) ∨
      (roundQ (finQ s m e).1 (finQ s m e).2).natAbs ≤ 2 ^ 52 := by
  rcases finQ_shape h with h1 | ⟨h2, h3⟩
  · left
    refine ⟨h1, ?_⟩
    have := roundQ_int (d := 1) (by decide) (finQ s m e).1
    rw [h1]; rwa [Int.natCast_one, Int.mul_one] at this
  · right
    have hd : 0 < (finQ s m e).2 := by omega
    have ⟨n1, n2⟩ := roundQ_near (n := (finQ s m e).1) hd
    have hd' : (0 : Int) ≤ ((finQ s m e).2 : Int) := by omega
    have lo := mul_step hd' (x := 4503599627370496) (y := roundQ (finQ s m e).1 (finQ s m e).2)
    have hi := mul_step hd' (x := roundQ (finQ s m e).1 (finQ s m e).2) (y := -4503599627370496)
    rw [Int.mul_comm _ 4503599627370496] at lo
    rw [Int.mul_comm _ (-4503599627370496)] at hi
    apply Nat.le_of_not_lt
    intro c
    rcases Int.lt_or_le (roundQ (finQ s m e).1 (finQ s m e).2) 0 with hr | hr
    · have := hi (by omega); omega
    · have := lo (by omega); omega

/-! ## The Rust casts -/

/-- `kumosql-eval` (`float_to_int`, `crates/kumosql-eval/src/value.rs:952`): non-finite input
fails; otherwise `rounded = x.round()` fails if `rounded < -limit || rounded >= limit` with
`limit = (1u64 << 63) as f64 = 2^63`, and is returned as `rounded as i64`. NULL stays NULL
(`cast`, line 968). SAFE_CAST maps every error to NULL in the caller. -/
def evalCast : Option UInt64 → Out
  | none => .null
  | some b =>
    match decode b with
    | .nan | .inf _ => .error .nonFinite
    | .fin s m e =>
      if roundQ (finQ s m e).1 (finQ s m e).2 < -9223372036854775808 ∨
          roundQ (finQ s m e).1 (finQ s m e).2 ≥ 9223372036854775808 then .error .outOfRange
      else .int (roundQ (finQ s m e).1 (finQ s m e).2)

theorem evalCast_eq (x : Option UInt64) : evalCast x = cast x := by
  cases x with
  | none => rfl
  | some b =>
    cases hb : decode b with
    | nan => rw [cast_nan hb]; simp only [evalCast, hb]
    | inf s => rw [cast_inf hb]; simp only [evalCast, hb]
    | fin s m e =>
      rw [cast_fin hb]
      simp only [evalCast, hb]
      unfold castQ int64Min int64Max
      by_cases h : roundQ (finQ s m e).1 (finQ s m e).2 < -9223372036854775808 ∨
          roundQ (finQ s m e).1 (finQ s m e).2 ≥ 9223372036854775808
      · rw [if_pos h, if_neg (by omega)]
      · rw [if_neg h, if_pos (by omega)]

/-- `kumosql-prover` (`cast`, `crates/kumosql-prover/src/eval.rs:1788`): `r = f.round()`,
error "cast overflow" if `!r.is_finite() || r.abs() >= 9.2e18`, else `r as i64`. NULL stays
NULL. Its single message is modeled as `outOfRange` for both failures. -/
def proverCast : Option UInt64 → Out
  | none => .null
  | some b =>
    match decode b with
    | .nan | .inf _ => .error .outOfRange
    | .fin s m e =>
      if (roundQ (finQ s m e).1 (finQ s m e).2).natAbs ≥ 9200000000000000000 then
        .error .outOfRange
      else .int (roundQ (finQ s m e).1 (finQ s m e).2)

/-- The prover's SAFE_CAST: `Err(EvalError::Runtime(_)) if *safe => Ok(Value::Null)`. -/
def proverSafeCast (x : Option UInt64) : Out :=
  match proverCast x with
  | .error _ => .null
  | o => o

/-- The prover never returns a wrong value: its successes are reference successes. -/
theorem prover_ok_sound {x : Option UInt64} {v : Int} (h : proverCast x = .int v) :
    cast x = .int v := by
  cases x with
  | none => cases h
  | some b =>
    cases hb : decode b with
    | nan => simp only [proverCast, hb] at h; cases h
    | inf s => simp only [proverCast, hb] at h; cases h
    | fin s m e =>
      simp only [proverCast, hb] at h
      rw [cast_fin hb]
      split at h
      · cases h
      · cases h
        unfold castQ int64Min int64Max
        rw [if_pos (by omega)]

/-- The prover and the reference disagree exactly on in-range inputs with
`|round(x)| ≥ 9200000000000000000`, where the reference returns the value and the prover fails.
Up to error messages they agree everywhere else, NULL and non-finite inputs included. -/
theorem prover_disagree_iff (x : Option UInt64) :
    (proverCast x).observe ≠ (cast x).observe ↔
      ∃ v, cast x = .int v ∧ 9200000000000000000 ≤ v.natAbs := by
  cases x with
  | none => simp [proverCast, cast, Out.observe]
  | some b =>
    cases hb : decode b with
    | nan => rw [cast_nan hb]; simp [proverCast, hb, Out.observe]
    | inf s => rw [cast_inf hb]; simp [proverCast, hb, Out.observe]
    | fin s m e =>
      rw [cast_fin hb]
      simp only [proverCast, hb]
      rcases castQ_cases (finQ s m e).1 (finQ s m e).2 with ⟨e', r⟩ | ⟨e', r⟩ <;> rw [e'] <;>
        unfold int64Min int64Max at r
      · by_cases hg : (roundQ (finQ s m e).1 (finQ s m e).2).natAbs ≥ 9200000000000000000
        · rw [if_pos hg]; simp [Out.observe]; omega
        · rw [if_neg hg]; simp [Out.observe]; omega
      · rw [if_pos (by omega)]
        simp [Out.observe]

theorem prover_safe_sound {x : Option UInt64} {v : Int} (h : proverSafeCast x = .int v) :
    safeCast x = .int v := by
  have : proverCast x = .int v := by
    unfold proverSafeCast at h
    generalize proverCast x = o at *
    cases o <;> simp_all
  exact ((safeCast_spec x).2 v).mpr (prover_ok_sound this)

/-! ## Rational controls: halves and the asymmetric boundary -/

theorem control_half : castQ 1 2 = .int 1 := by decide
theorem control_neg_half : castQ (-1) 2 = .int (-1) := by decide
theorem control_three_halves : castQ (-3) 2 = .int (-2) := by decide
theorem control_five_halves : castQ 5 2 = .int 3 := by decide
/-- `2^63 - 1/2` is a tie and goes to `2^63`: error. -/
theorem control_max_half : castQ 18446744073709551615 2 = .error .outOfRange := by decide
/-- `2^63 - 3/4` is just inside. -/
theorem control_max_inside : castQ 36893488147419103229 4 = .int 9223372036854775807 := by decide
/-- `2^63 - 3/2` is a tie and goes to `2^63 - 1`. -/
theorem control_max_three_halves :
    castQ 18446744073709551613 2 = .int 9223372036854775807 := by decide
/-- `-2^63 - 1/2` is a tie and goes to `-2^63 - 1`: error. -/
theorem control_min_half : castQ (-18446744073709551617) 2 = .error .outOfRange := by decide
/-- `-2^63 - 1/4` is just inside and rounds to `-2^63`. -/
theorem control_min_inside :
    castQ (-36893488147419103233) 4 = .int (-9223372036854775808) := by decide
/-- `-2^63 + 1/2` is a tie and goes away from zero, to `-2^63`. -/
theorem control_min_plus_half :
    castQ (-18446744073709551615) 2 = .int (-9223372036854775808) := by decide

/-! ## Binary64 controls (bits of the parsed literals) -/

/-- `9.2e18` is exactly `9200000000000000000`. -/
theorem control_92_exact : decode 0x43dfeb3dd0676600 = .fin false 8984375000000000 10 := by decide
theorem control_921_exact :
    finQ false 8994140625000000 10 = (9210000000000000000, 1) ∧
      decode 0x43dff41f8d035640 = .fin false 8994140625000000 10 := by decide

theorem control_921 : castBits 0x43dff41f8d035640 = .int 9210000000000000000 := by decide
theorem control_neg_921 : castBits 0xc3dff41f8d035640 = .int (-9210000000000000000) := by decide
/-- The counterexample for the `9.2e18` cutoff: BigQuery and `kumosql-eval` return the
value, the prover fails, and its SAFE_CAST returns NULL instead of the value. -/
theorem control_prover_921 :
    proverCast (some 0x43dff41f8d035640) = .error .outOfRange ∧
      evalCast (some 0x43dff41f8d035640) = .int 9210000000000000000 ∧
      proverSafeCast (some 0x43dff41f8d035640) = .null ∧
      safeCast (some 0x43dff41f8d035640) = .int 9210000000000000000 ∧
      proverCast (some 0xc3dff41f8d035640) = .error .outOfRange := by decide
/-- At the cutoff itself the prover already fails. -/
theorem control_prover_92 :
    proverCast (some 0x43dfeb3dd0676600) = .error .outOfRange ∧
      castBits 0x43dfeb3dd0676600 = .int 9200000000000000000 ∧
      proverCast (some 0x43dfeb3dd06765ff) = .int 9199999999999998976 := by decide
theorem control_93 :
    castBits 0x43e02207973f6440 = .error .outOfRange ∧
      safeCastBits 0x43e02207973f6440 = .null := by decide

/-- `2^63` fails; the binary64 value just below it, `2^63 - 1024`, casts. -/
theorem control_pow63 :
    castBits 0x43e0000000000000 = .error .outOfRange ∧
      castBits 0x43dfffffffffffff = .int 9223372036854774784 ∧
      castBits 0x43e0000000000001 = .error .outOfRange := by decide
/-- `-2^63` casts to the least INT64; the neighbours are `-2^63 - 2048` (fails) and
`-2^63 + 1024` (casts). -/
theorem control_neg_pow63 :
    castBits 0xc3e0000000000000 = .int (-9223372036854775808) ∧
      castBits 0xc3e0000000000001 = .error .outOfRange ∧
      castBits 0xc3dfffffffffffff = .int (-9223372036854774784) := by decide

set_option exponentiation.threshold 1100 in
/-- Halves round away from zero; `0.49999999999999994` and `2^52 + 1` are exact traps for
`floor(x + 0.5)`. `-0.0` gives `0`. -/
theorem control_binary64_halves :
    castBits 0x3fe0000000000000 = .int 1 ∧
      castBits 0xbfe0000000000000 = .int (-1) ∧
      castBits 0x3ff8000000000000 = .int 2 ∧
      castBits 0x4004000000000000 = .int 3 ∧
      castBits 0xc004000000000000 = .int (-3) ∧
      castBits 0x3fdfffffffffffff = .int 0 ∧
      castBits 0x3fe0000000000001 = .int 1 ∧
      castBits 0x4330000000000001 = .int 4503599627370497 ∧
      castBits 0x432fffffffffffff = .int 4503599627370496 ∧
      castBits 0xc32fffffffffffff = .int (-4503599627370496) ∧
      castBits 0x8000000000000000 = .int 0 ∧
      castBits 0x0000000000000001 = .int 0 := by decide

set_option exponentiation.threshold 1100 in
/-- NaN (quiet, signalling, negative) and the infinities fail; SAFE_CAST gives NULL. The
largest finite values fail as out of range. -/
theorem control_nonFinite :
    castBits 0x7ff8000000000000 = .error .nonFinite ∧
      castBits 0xfff0000000000001 = .error .nonFinite ∧
      castBits 0x7ff0000000000000 = .error .nonFinite ∧
      castBits 0xfff0000000000000 = .error .nonFinite ∧
      safeCastBits 0x7ff8000000000000 = .null ∧
      safeCastBits 0xfff0000000000000 = .null ∧
      castBits 0x7fefffffffffffff = .error .outOfRange ∧
      castBits 0xffefffffffffffff = .error .outOfRange ∧
      proverCast (some 0x7ff0000000000000) = .error .outOfRange := by decide

theorem control_null :
    cast none = .null ∧ safeCast none = .null ∧ evalCast none = .null ∧
      proverCast none = .null ∧ proverSafeCast none = .null := by decide

end RuleResearch.Int64Cast

open RuleResearch.Int64Cast in
#print axioms roundQ_eq_iff
open RuleResearch.Int64Cast in
#print axioms roundQ_nearest
open RuleResearch.Int64Cast in
#print axioms roundQ_tie
open RuleResearch.Int64Cast in
#print axioms roundQ_neg
open RuleResearch.Int64Cast in
#print axioms roundQ_int
open RuleResearch.Int64Cast in
#print axioms roundQ_mono
open RuleResearch.Int64Cast in
#print axioms castQ_ok_iff
open RuleResearch.Int64Cast in
#print axioms safeCast_spec
open RuleResearch.Int64Cast in
#print axioms cast_range
open RuleResearch.Int64Cast in
#print axioms cast_nonFinite_iff
open RuleResearch.Int64Cast in
#print axioms binary64_cast_ok_iff
open RuleResearch.Int64Cast in
#print axioms binary64_round_exact
open RuleResearch.Int64Cast in
#print axioms evalCast_eq
open RuleResearch.Int64Cast in
#print axioms prover_ok_sound
open RuleResearch.Int64Cast in
#print axioms prover_disagree_iff
open RuleResearch.Int64Cast in
#print axioms prover_safe_sound
open RuleResearch.Int64Cast in
#print axioms control_prover_921
open RuleResearch.Int64Cast in
#print axioms control_pow63
open RuleResearch.Int64Cast in
#print axioms control_neg_pow63
open RuleResearch.Int64Cast in
#print axioms control_binary64_halves
open RuleResearch.Int64Cast in
#print axioms control_nonFinite
