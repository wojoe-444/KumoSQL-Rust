/- Set operations after column alignment and group-key normalization.
   A key includes the NULL grouping class. It need not be an SQL identifier. -/
namespace Bags

variable {K : Type} [DecidableEq K]

inductive Op where
  | append | union | inter | diff

def distinct : List K → List K → List K
  | _, [] => []
  | seen, x :: xs =>
    if x ∈ seen then distinct seen xs else x :: distinct (x :: seen) xs

theorem first_only (k : K) (seen xs : List K) :
    (distinct seen xs).count k = if k ∈ xs ∧ k ∉ seen then 1 else 0 := by
  induction xs generalizing seen with
  | nil => simp [distinct]
  | cons x xs ih =>
    rw [distinct]
    by_cases hx : x ∈ seen
    · rw [if_pos hx, ih]
      by_cases he : k = x
      · subst x; simp [hx]
      · simp [he]
    · rw [if_neg hx, List.count_cons, ih]
      by_cases he : k = x
      · subst x; simp [hx]
      · simp [he, Ne.symm he]

def combine (op : Op) (a b : List K) : List K :=
  match op with
  | .append => a ++ b
  | .union => distinct [] (a ++ b)
  | .inter => distinct [] (a.filter (fun k => decide (k ∈ b)))
  | .diff => distinct [] (a.filter (fun k => decide (k ∉ b)))

def multiplicity (op : Op) (m n : Nat) : Nat :=
  match op with
  | .append => m + n
  | .union => if 0 < m ∨ 0 < n then 1 else 0
  | .inter => if 0 < m ∧ 0 < n then 1 else 0
  | .diff => if 0 < m ∧ ¬ 0 < n then 1 else 0

theorem count_combine (op : Op) (k : K) (a b : List K) :
    (combine op a b).count k = multiplicity op (a.count k) (b.count k) := by
  cases op <;> simp [combine, multiplicity, first_only, List.count_pos_iff]

/-- The DISTINCT operations partition the support of the left side. -/
theorem partition (k : K) (a b : List K) :
    (combine .inter a b).count k + (combine .diff a b).count k =
    (distinct [] a).count k := by
  by_cases h : k ∈ b <;> simp [combine, first_only, h]

/-- After sorting, OFFSET drops whole occurrences and LIMIT truncates
    the remaining sequence. No assumption about tie-breaking is needed. -/
def page {α : Type} (rows : List α) (skip limit : Nat) :=
  (rows.drop skip).take limit

theorem page_size {α : Type} (rows : List α) (skip limit : Nat) :
    (page rows skip limit).length = min limit (rows.length - skip) := by
  simp [page]

theorem page_projection {α β : Type} (rows : List α) (f : α → β) (skip limit : Nat) :
    page (rows.map f) skip limit = (page rows skip limit).map f := by
  simp [page]

/-- NULL arrays and empty arrays produce no rows. A NULL element
    still produces one occurrence with its own zero-based offset. -/
def unnest {α : Type} (a : Option (List α)) : List (Nat × α) :=
  (a.getD []).zipIdx.map Prod.swap

theorem unnest_values {α : Type} (a : Option (List α)) :
    (unnest a).map Prod.snd = a.getD [] := by
  simp [unnest, Function.comp_def]

theorem unnest_offsets {α : Type} (a : Option (List α)) :
    (unnest a).map Prod.fst = List.range (a.getD []).length := by
  simp [unnest, Function.comp_def, List.range_eq_range']

#print axioms count_combine
#print axioms partition
#print axioms page_size
#print axioms page_projection
#print axioms unnest_values
#print axioms unnest_offsets
end Bags
