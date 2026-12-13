/- Integer aggregate semantics after argument evaluation and optional DISTINCT. -/
namespace Aggregates

def fits (x : Int) := decide (-9223372036854775808 ≤ x ∧ x ≤ 9223372036854775807)

def safeFrom : Int → List Int → Bool
  | _, [] => true
  | acc, x :: xs => fits (acc + x) && safeFrom (acc + x) xs

/-- Characterize the running overflow check by *all* nonempty prefixes.
    The final sum alone cannot justify a successful evaluation. -/
theorem safe_iff (acc : Int) (xs : List Int) :
    safeFrom acc xs = true ↔
      ∀ (left right : List Int), xs = left ++ right → left ≠ [] →
        fits (acc + left.sum) = true := by
  induction xs generalizing acc with
  | nil => simp [safeFrom]
  | cons x xs ih =>
    rw [safeFrom, Bool.and_eq_true, ih]
    constructor
    · rintro ⟨h, t⟩ (_ | ⟨y, ys⟩) right eq ne
      · contradiction
      · simp only [List.cons_append, List.cons.injEq] at eq
        obtain ⟨rfl, rfl⟩ := eq
        cases ys with
        | nil => simpa using h
        | cons a as' =>
          simpa [Int.add_assoc] using t (a :: as') right rfl (by simp)
    · intro h
      constructor
      · simpa using h [x] xs rfl (by simp)
      · intro left right eq _
        subst xs
        simpa [Int.add_assoc] using h (x :: left) right rfl (by simp)

inductive Result where
  | null | runtime | unsupported | value (n : Int)
  deriving DecidableEq

def sum64 (rows : List (Option Int)) : Result :=
  let xs := rows.filterMap id
  if xs.isEmpty then .null
  else if !fits xs.sum then .runtime
  else if safeFrom 0 xs then .value xs.sum
  else .unsupported

theorem sum_value (rows : List (Option Int)) (n : Int) :
    sum64 rows = .value n ↔
      let xs := rows.filterMap id
      xs ≠ [] ∧ fits xs.sum = true ∧ safeFrom 0 xs = true ∧ xs.sum = n := by
  unfold sum64
  generalize rows.filterMap id = xs
  cases xs with
  | nil => simp
  | cons x xs =>
    cases h : fits (x :: xs).sum <;> cases s : safeFrom 0 (x :: xs) <;>
      simp [h, s, -List.sum_cons]

theorem sum_null (rows : List (Option Int)) :
    sum64 rows = .null ↔ ∀ x ∈ rows, x = none := by
  have empty : rows.filterMap id = [] ↔ ∀ x ∈ rows, x = none := by
    simp
  rw [← empty]
  unfold sum64
  generalize rows.filterMap id = xs
  cases xs <;> simp
  repeat' first | contradiction | split | simp

def count {α : Type} (rows : List (Option α)) := (rows.filterMap id).length

theorem count_partition {α : Type} (rows : List (Option α)) :
    count rows + (rows.filter Option.isNone).length = rows.length := by
  induction rows with
  | nil => rfl
  | cons x xs ih =>
    unfold count at *
    cases x <;> simp at * <;> omega

theorem countif (rows : List (Option Bool)) :
    (rows.filter (· == some true)).length + (rows.filter (· == some false)).length =
      count rows := by
  induction rows with
  | nil => rfl
  | cons x xs ih =>
    unfold count at *
    rcases x with _ | (_ | _) <;> simp at * <;> omega

example : sum64 [some 9223372036854775807, some 1] = .runtime := by decide
example : sum64 [some 9223372036854775807, some 1, some (-1)] = .unsupported := by decide
example : sum64 [some 9223372036854775807, some (-1), some 1] =
    .value 9223372036854775807 := by decide

#print axioms safe_iff
#print axioms sum_value
#print axioms sum_null
#print axioms count_partition
#print axioms countif
end Aggregates
