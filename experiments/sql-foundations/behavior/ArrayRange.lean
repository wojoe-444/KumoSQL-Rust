import ConditionalEval

/- GENERATE_ARRAY on INT64 or scaled NUMERIC inputs. The integral
   FLOAT64 path delegates to the INT64 implementation after validation. -/
namespace ArrayRange
open ConditionalEval

def count (a b s : Int) : Nat :=
  if (0 < s ∧ b < a) ∨ (s < 0 ∧ a < b) then 0
  else (b - a).natAbs / s.natAbs + 1

def term (a s : Int) (i : Nat) := a + i * s

theorem increasing (a b s : Int) (hs : 0 < s) (i : Nat) :
    i < count a b s ↔ term a s i ≤ b := by
  have hp := Int.mul_nonneg (Int.natCast_nonneg i) (Int.le_of_lt hs)
  unfold count term
  split
  · omega
  · rw [Nat.lt_succ_iff, Nat.le_div_iff_mul_le (Int.natAbs_pos.mpr (by omega)),
        ← Int.ofNat_le, Int.natCast_mul, Int.natAbs_of_nonneg (by omega : 0 ≤ s),
        Int.natAbs_of_nonneg (by omega : 0 ≤ b - a)]
    omega

theorem decreasing (a b s : Int) (hs : s < 0) (i : Nat) :
    i < count a b s ↔ b ≤ term a s i := by
  have c : count a b s = count (-a) (-b) (-s) := by
    have eq : -b - -a = -(b - a) := by omega
    unfold count
    rw [eq, Int.natAbs_neg, Int.natAbs_neg]
    split <;> split <;> first | rfl | omega
  rw [c, increasing _ _ _ (by omega)]
  simp [term, Int.mul_neg]
  omega

-- A finite FLOAT64 endpoint is a rational b/d. For integral starts
-- and steps, rounding it toward the start preserves the stopping test.
def rounded (b d s : Int) : Int := if 0 < s then b / d else -((-b) / d)

theorem rounded_count (a b d s : Int) (hd : 0 < d) (hs : s ≠ 0) (i : Nat) :
    i < count a (rounded b d s) s ↔
      if 0 < s then term a s i * d ≤ b else b ≤ term a s i * d := by
  unfold rounded
  split
  · next h => rw [increasing a _ s h, Int.le_ediv_iff_mul_le hd]
  · rw [decreasing a _ s (by omega)]
    have h := Int.le_ediv_iff_mul_le (a := -term a s i) (b := -b) hd
    rw [Int.neg_mul, Int.neg_le_neg_iff] at h
    omega

theorem contained (a b s : Int) (hs : s ≠ 0) (i : Nat) (hi : i < count a b s) :
    min a b ≤ term a s i ∧ term a s i ≤ max a b := by
  by_cases h : 0 < s
  · have right := (increasing a b s h i).mp hi
    have left := Int.mul_nonneg (Int.natCast_nonneg i) (Int.le_of_lt h)
    unfold term at *
    omega
  · have left := (decreasing a b s (by omega) i).mp hi
    have right := Int.mul_nonneg (Int.natCast_nonneg i) (by omega : 0 ≤ -s)
    rw [Int.mul_neg] at right
    unfold term at *
    omega

-- The loop adds a step only for a subsequent output. The next value
-- always fits the same bounds as the inputs, even for opposite signs.
theorem next_fits (lo hi a b s : Int) (i : Nat) (hs : s ≠ 0)
    (ha : lo ≤ a ∧ a ≤ hi) (hb : lo ≤ b ∧ b ≤ hi) (h : i + 1 < count a b s) :
    lo ≤ term a s i + s ∧ term a s i + s ≤ hi := by
  have bound := contained a b s hs (i+1) h
  have eq : term a s (i+1) = term a s i + s := by simp [term, Int.add_mul, Int.add_assoc]
  omega

theorem unsigned_distance (a b : Int)
    (ha : -(2^127) ≤ a ∧ a < 2^127) (hb : -(2^127) ≤ b ∧ b < 2^127) :
    (b - a).natAbs < 2^128 := by omega

def advance (a s : Int) : Nat → List Int
  | 0 => []
  | n+1 => a :: advance (a+s) s n

theorem exact (a s : Int) (n : Nat) :
    advance a s n = (List.range n).map (term a s) := by
  induction n generalizing a with
  | zero => rfl
  | succ n ih =>
    rw [advance, ih, List.range_succ_eq_map, List.map_cons, List.map_map]
    have eq : term (a+s) s = term a s ∘ Nat.succ := by
      funext i
      simp [term, Int.add_mul]
      omega
    simp [eq, term]

theorem at_index (a b s : Int) (i : Nat) :
    (advance a s (count a b s))[i]? =
      if i < count a b s then some (term a s i) else none := by
  rw [exact, List.getElem?_map]
  split
  · next h => simp [List.getElem?_eq_getElem (by simpa using h : i < (List.range (count a b s)).length)]
  · next h => simp [List.getElem?_eq_none (by simpa using Nat.le_of_not_lt h :
                 (List.range (count a b s)).length ≤ i)]

def plan (a b s : Int) : Result Nat :=
  if s = 0 then .fail .runtime
  else if 16000 < count a b s then .fail .unsupported else .val (count a b s)

theorem cap (a b s : Int) (hs : s ≠ 0)
    (dir : (0 < s → a ≤ b) ∧ (s < 0 → b ≤ a)) :
    plan a b s = .fail .unsupported ↔ 16000 * s.natAbs ≤ (b-a).natAbs := by
  have forward : ¬((0 < s ∧ b < a) ∨ (s < 0 ∧ a < b)) := by omega
  simp [plan, hs, count, forward, Nat.lt_succ_iff, Nat.le_div_iff_mul_le (Int.natAbs_pos.mpr hs)]

def generate (a b s : Int) : Result (List Int) :=
  match plan a b s with
  | .val n => .val (advance a s n)
  | .fail e => .fail e
  | .null => .null

theorem success (a b s : Int) (xs : List Int) :
    generate a b s = .val xs ↔ s ≠ 0 ∧ count a b s ≤ 16000 ∧
      xs = (List.range (count a b s)).map (term a s) := by
  by_cases h : s = 0
  · simp [generate, plan, h]
  by_cases tooLong : 16000 < count a b s <;>
    simp [generate, plan, h, tooLong, exact, eq_comm, ← Nat.not_lt]

#print axioms increasing
#print axioms decreasing
#print axioms rounded_count
#print axioms contained
#print axioms next_fits
#print axioms unsigned_distance
#print axioms exact
#print axioms at_index
#print axioms cap
#print axioms success
end ArrayRange
