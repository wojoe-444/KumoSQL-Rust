/- Analytic windows over a single sorted partition. Indices are zero-based. -/
namespace WindowFrames

abbrev lo128 : Int := -170141183460469231731687303715884105728
abbrev hi128 : Int := 170141183460469231731687303715884105727
abbrev limit64 : Nat := 9223372036854775807
abbrev decimalLimit : Int := 100000000000000000000000000000000000000

def target (i offset : Nat) (forward : Bool) : Int :=
  if forward then (i : Int) + offset else (i : Int) - offset

/-- Includes the extra one used to turn an inclusive ROWS bound into
    an exclusive endpoint. A one-based row number fits INT64. -/
theorem wide_enough (i n d : Nat) (forward : Bool) (row : i < n)
    (size : n ≤ limit64) (offset : d ≤ limit64) :
    i + 1 ≤ limit64 ∧ lo128 ≤ target i d forward ∧ target i d forward + 1 ≤ hi128 := by
  unfold limit64 lo128 hi128 at *
  cases forward <;> simp [target] <;> omega

def position (n i d : Nat) (forward : Bool) : Option Nat :=
  let j := target i d forward
  if 0 ≤ j ∧ j < n then some j.toNat else none

theorem lead (n i d : Nat) :
    position n i d true = if i + d < n then some (i + d) else none := by
  simp [position, target]
  split <;> split <;> first | rfl | congr 1 <;> omega

theorem lag (n i d : Nat) (row : i < n) :
    position n i d false = if d ≤ i then some (i - d) else none := by
  simp only [position, target, Bool.false_eq_true, ↓reduceIte]
  split <;> split <;> first | rfl | congr 1 <;> omega

theorem zero (n i : Nat) (row : i < n) (forward : Bool) :
    position n i 0 forward = some i := by
  cases forward <;> simp [lead, lag n i 0 row, row]

/-- Out-of-partition selects the default. An in-range SQL NULL
    remains NULL even if the supplied default is non-NULL. -/
def navigate {α : Type} (rows : List (Option α)) (i d : Nat) (forward : Bool)
    (fallback : Option α) : Option α :=
  ((position rows.length i d forward).bind (fun j => rows[j]?)).getD fallback

theorem in_partition {α : Type} (xs : List (Option α)) (i d j : Nat) (f : Bool)
    (fallback x : Option α) (pos : position xs.length i d f = some j) (val : xs[j]? = some x) :
    navigate xs i d f fallback = x := by
  simp [navigate, pos, val]

/-- Scan in frame order for FIRST/NTH, reverse frame order for LAST,
    or outwards from the current row for LAG/LEAD IGNORE NULLS.
    k is the number of qualifying occurrences to skip. -/
def scan {α : Type} (ignore : Bool) : List (Option α) → Nat → Option (Option α)
  | [], _ => none
  | x :: xs, k =>
    if ignore && x.isNone then scan ignore xs k else
      match k with
      | 0 => some x
      | j + 1 => scan ignore xs j

theorem scan_spec {α : Type} (xs : List (Option α)) (ignore : Bool) (k : Nat) :
    scan ignore xs k = (xs.filter (fun x => !(ignore && x.isNone)))[k]? := by
  induction xs generalizing k with
  | nil => simp [scan]
  | cons x xs ih =>
    cases ignore <;> cases x <;> cases k <;> simp [scan, ih]

def bounds (n : Nat) (start stop : Int) : Nat × Nat :=
  let lo := min n start.toNat
  let hi := min n stop.toNat
  if hi > lo then (lo, hi) else (0, 0)

/-- The implementation uses (0,0) for every empty frame. -/
theorem bounded (n : Nat) (start stop : Int) :
    (bounds n start stop).1 ≤ (bounds n start stop).2 ∧ (bounds n start stop).2 ≤ n := by
  unfold bounds
  dsimp only
  split <;> simp only <;> omega

theorem rows_iff (n j : Nat) (start stop : Int) :
    ((bounds n start stop).1 ≤ j ∧ j < (bounds n start stop).2) ↔
    (j < n ∧ start ≤ (j : Int) ∧ (j : Int) < stop) := by
  unfold bounds
  dsimp only
  split <;> simp only <;> omega

def saturate (z : Int) := max lo128 (min hi128 z)

/-- Both strict and inclusive partition points are preserved, even for
    endpoints outside i128. The strict interior hypothesis is essential. -/
theorem comparisons (key z : Int) (low : lo128 < key) (high : key < hi128) :
    (key < saturate z ↔ key < z) ∧ (key ≤ saturate z ↔ key ≤ z) := by
  unfold saturate
  omega

/-- All scaled NUMERIC and INT64 keys, including descending order's
    negated keys, lie strictly inside the i128 range. -/
theorem range_search (key z : Int) (desc : Bool)
    (low : -decimalLimit < key) (high : key < decimalLimit) :
    let k := if desc then -key else key
    (k < saturate z ↔ k < z) ∧ (k ≤ saturate z ↔ k ≤ z) := by
  dsimp only
  unfold decimalLimit at low high
  apply comparisons <;> simp only [lo128, hi128] <;> split <;> omega

def cut (inclusive : Bool) (z : Int) (keys : List Int) : Nat :=
  (keys.takeWhile (fun key => if inclusive then decide (key ≤ z) else decide (key < z))).length

theorem cut_exact (keys : List Int) (z : Int) (inclusive : Bool)
    (valid : ∀ k ∈ keys, -decimalLimit < k ∧ k < decimalLimit) :
    cut inclusive (saturate z) keys = cut inclusive z keys := by
  induction keys with
  | nil => rfl
  | cons k ks ih =>
    have h := valid k (by simp)
    have cmp := range_search k z false h.1 h.2
    simp only [Bool.false_eq_true, ↓reduceIte] at cmp
    have tail := ih (fun a ha => valid a (by simp [ha]))
    unfold cut at *
    cases inclusive <;> simp [List.takeWhile_cons, cmp.1, cmp.2] at * <;>
      split <;> simp [tail]

#print axioms wide_enough
#print axioms lead
#print axioms lag
#print axioms zero
#print axioms in_partition
#print axioms scan_spec
#print axioms bounded
#print axioms rows_iff
#print axioms range_search
#print axioms cut_exact
end WindowFrames
