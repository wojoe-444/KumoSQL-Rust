/- Numbering functions for one sorted partition. -/
namespace Numbering

/-- First row after k complete buckets. -/
def boundary (n b k : Nat) := k * (n / b) + min k (n % b)

def ntile (n b i : Nat) :=
  let base := n / b
  let extra := n % b
  let cut := extra * (base + 1)
  if i < cut then i / (base + 1) + 1
  else extra + (i - cut) / max base 1 + 1

theorem ends (n b : Nat) (hb : 0 < b) :
    boundary n b 0 = 0 ∧ boundary n b b = n := by
  simp [boundary, Nat.min_eq_right (Nat.le_of_lt (Nat.mod_lt n hb)), Nat.div_add_mod]

/-- Only the initial remainder buckets receive an extra occurrence. -/
theorem widths (n b k : Nat) :
    boundary n b (k+1) = boundary n b k + n / b + (if k < n % b then 1 else 0) := by
  unfold boundary
  rw [Nat.add_mul, Nat.one_mul]
  split <;> omega

theorem cut_le (n b : Nat) (hb : 0 < b) : n % b * (n / b + 1) ≤ n := by
  have := Nat.mul_le_mul_right (n / b) (Nat.le_of_lt (Nat.mod_lt n hb))
  rw [Nat.mul_add, Nat.mul_one]
  have := Nat.div_add_mod n b
  omega

theorem excess (n b i : Nat) (row : i < n) (more : n < b) : ntile n b i = i+1 := by
  simp [ntile, Nat.div_eq_of_lt more, Nat.mod_eq_of_lt more, row]

theorem narrow (n b i wordMax : Nat) (row : i < n) (fits : n < wordMax) :
    ntile n (min b wordMax) i = ntile n b i := by
  by_cases h : b ≤ wordMax
  · rw [Nat.min_eq_left h]
  · rw [Nat.min_eq_right (by omega), excess n wordMax i row fits, excess n b i row (by omega)]

/-- The quotient in the implementation selects precisely the half-open
    interval between two successive mathematical bucket boundaries. -/
theorem assigned (n b k i : Nat)
    (lo : boundary n b k ≤ i) (hi : i < boundary n b (k+1)) : ntile n b i = k+1 := by
  unfold boundary at lo hi
  unfold ntile
  dsimp only
  by_cases first : k < n % b
  · rw [Nat.min_eq_left (Nat.le_of_lt first)] at lo
    rw [Nat.min_eq_left first] at hi
    have hlo : k * (n / b + 1) ≤ i := by simpa [Nat.mul_add] using lo
    have hhi : i < (k+1) * (n / b + 1) := by simpa [Nat.mul_add] using hi
    have before := Nat.lt_of_lt_of_le hhi (Nat.mul_le_mul_right _ first)
    rw [if_pos before, Nat.div_eq_of_lt_le hlo hhi]
  · let base := n / b
    let extra := n % b
    let cut := extra * (base + 1)
    have earlier : extra ≤ k := by omega
    rw [Nat.min_eq_right earlier] at lo
    rw [Nat.min_eq_right (by omega)] at hi
    change k * base + extra ≤ i at lo
    change i < (k+1) * base + extra at hi
    have prev : cut + (k - extra) * base = k * base + extra := by
      unfold cut
      rw [Nat.mul_add, Nat.mul_one, Nat.add_right_comm, ← Nat.add_mul, Nat.add_sub_of_le earlier]
    have next : (k + 1) * base = k * base + base := by simp [Nat.add_mul]
    have pos : 0 < base := by omega
    have after : ¬ i < cut := by omega
    have hlo : (k - extra) * base ≤ i - cut := by omega
    have hhi : i - cut < (k - extra + 1) * base := by rw [Nat.add_mul, Nat.one_mul]; omega
    rw [if_neg after, Nat.max_eq_left pos, Nat.div_eq_of_lt_le hlo hhi]
    rw [Nat.add_sub_of_le earlier]

/-- Every row lies in a bucket and the implementation returns that bucket.
    This also rules out a result of zero or one larger than the bucket count. -/
theorem total (n b i : Nat) (hb : 0 < b) (row : i < n) :
    ∃ k, k < b ∧ boundary n b k ≤ i ∧ i < boundary n b (k+1) ∧ ntile n b i = k+1 := by
  suffices find : ∀ m ≤ b, i < boundary n b m →
      ∃ k, k < m ∧ boundary n b k ≤ i ∧ i < boundary n b (k+1) ∧ ntile n b i = k+1 by
    exact find b (by omega) (by rw [(ends n b hb).2]; exact row)
  intro m
  induction m with
  | zero => simp [boundary]
  | succ m ih =>
    intro le hi
    by_cases h : i < boundary n b m
    · obtain ⟨k, lt, rest⟩ := ih (by omega) h
      exact ⟨k, by omega, rest⟩
    · exact ⟨m, by omega, by omega, hi, assigned n b m i (by omega) hi⟩

/-- Sort keys are encoded by their order classes within a partition.
    An arbitrary class can stand for NULL, a composite key or a peer group. -/
def rank (keys : List Nat) (key : Nat) := (keys.filter (· < key)).length + 1
def peerEnd (keys : List Nat) (key : Nat) := (keys.filter (· ≤ key)).length

/-- A row's rank and cumulative count use the beginning and exclusive
    end of its peer group. This characterizes the scan in partitions()
    by counts over the entire partition, including repeated occurrences. -/
theorem peers (before after : List Nat) (key width : Nat)
    (earlier : ∀ x ∈ before, x < key) (later : ∀ x ∈ after, key < x) :
    let keys := before ++ List.replicate width key ++ after
    rank keys key = before.length + 1 ∧ peerEnd keys key = before.length + width := by
  have a : before.filter (· < key) = before :=
    List.filter_eq_self.mpr (by simpa using earlier)
  have b : before.filter (· ≤ key) = before :=
    List.filter_eq_self.mpr (by simp; intro x hx; exact Nat.le_of_lt (earlier x hx))
  have c : after.filter (· < key) = [] :=
    List.filter_eq_nil_iff.mpr (by simp; intro x hx; exact Nat.le_of_lt (later x hx))
  have d : after.filter (· ≤ key) = [] :=
    List.filter_eq_nil_iff.mpr (by simpa using later)
  simp [rank, peerEnd, List.filter_append, a, b, c, d]

/-- DENSE_RANK is RANK on a list with one key per peer group. -/
theorem dense (earlier later : List Nat) (key : Nat)
    (lo : ∀ x ∈ earlier, x < key) (hi : ∀ x ∈ later, key < x) :
    rank (earlier ++ [key] ++ later) key = earlier.length + 1 :=
  (peers earlier later key 1 lo hi).1

def ranks (keys : List Nat) := keys.map (rank keys)

#print axioms peers
#print axioms dense
#print axioms ends
#print axioms widths
#print axioms cut_le
#print axioms narrow
#print axioms assigned
#print axioms total
end Numbering
