/- The line index in scripts.rs uses byte positions of LF. The partition
   point counts the strictly earlier breaks, even at an LF byte itself. -/
namespace ScriptLines

def indexFrom (pos : Nat) : List Bool → List Nat
  | [] => []
  | lf :: bs =>
    let tail := indexFrom (pos+1) bs
    if lf then pos :: tail else tail

def lineAt (breaks : List Nat) (start : Nat) :=
  (breaks.takeWhile (· < start)).length + 1

theorem lower {pos b : Nat} {bs : List Bool} (h : b ∈ indexFrom pos bs) : pos ≤ b := by
  induction bs generalizing pos with
  | nil => contradiction
  | cons x xs ih =>
    cases x <;> simp [indexFrom] at h
    · exact Nat.le_trans (Nat.le_succ _) (ih h)
    · rcases h with rfl|h
      · exact Nat.le_refl _
      · exact Nat.le_trans (Nat.le_succ _) (ih h)

theorem sorted (pos : Nat) (bs : List Bool) :
    (indexFrom pos bs).Pairwise (· < ·) := by
  induction bs generalizing pos with
  | nil => exact .nil
  | cons x xs ih =>
    cases x
    · exact ih _
    · exact .cons (fun _ h => lower h) (ih _)

theorem earlier (breaks : List Nat) (start : Nat) (order : breaks.Pairwise (· < ·)) :
    breaks.takeWhile (· < start) = breaks.filter (· < start) := by
  induction breaks with
  | nil => rfl
  | cons b bs ih =>
    rw [List.pairwise_cons] at order
    by_cases lt : b < start
    · simp [lt,ih order.2]
    · have none : bs.filter (· < start) = [] := by
        apply List.filter_eq_nil_iff.mpr
        intro x h
        have := order.1 x h
        simp; omega
      simp [lt,none]

theorem at_start (pos : Nat) (bs : List Bool) : lineAt (indexFrom pos bs) pos = 1 := by
  unfold lineAt
  rw [earlier _ _ (sorted _ _)]
  have h : (indexFrom pos bs).filter (· < pos) = [] := by
    apply List.filter_eq_nil_iff.mpr
    intro x hx
    simp [Nat.not_lt.mpr (lower hx)]
  rw [h]
  rfl

theorem prefix_count (pos : Nat) (a b : List Bool) :
    lineAt (indexFrom pos (a ++ b)) (pos+a.length) = a.count true + 1 := by
  induction a generalizing pos with
  | nil => simpa using at_start pos b
  | cons x xs ih =>
    have eq : pos + (x :: xs).length = pos + 1 + xs.length := by simp; omega
    rw [eq,List.cons_append]
    have lt : pos < pos + 1 + xs.length := by omega
    specialize ih (pos+1)
    cases x
    · simpa [indexFrom] using ih
    · unfold lineAt at *
      simp [indexFrom,lt]
      omega

theorem monotone (breaks : List Nat) {x y : Nat} (h : x ≤ y) :
    lineAt breaks x ≤ lineAt breaks y := by
  induction breaks with
  | nil => exact Nat.le_refl _
  | cons b bs ih =>
    unfold lineAt at *
    by_cases bx : b < x
    · simp [bx,Nat.lt_of_lt_of_le bx h]; omega
    · simp [bx]

theorem bounds (breaks : List Nat) (start : Nat) :
    1 ≤ lineAt breaks start ∧ lineAt breaks start ≤ breaks.length + 1 := by
  unfold lineAt
  induction breaks with
  | nil => simp
  | cons b bs ih =>
    by_cases lt : b < start <;> simp [lt] <;> omega

#print axioms sorted
#print axioms prefix_count
#print axioms monotone
end ScriptLines
