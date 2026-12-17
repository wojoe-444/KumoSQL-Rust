/-!
Difference surfaces (crates/kumosql-prover/src/difference_surface.rs).

A surface `P` for two queries that differ in one WHERE filter is verified
when `L AND (P) IS NOT TRUE` and `R AND (P) IS NOT TRUE` keep the same rows,
which `filter_equivalent` decides (trusted here, see proof.predicates). It is
exact when `P` implies `L IS TRUE <> R IS TRUE`. A join surface relies on the
outer-join identity. The theorems state what these checks give for the two
original queries.
-/
namespace DifferenceProof

/-- A condition in three-valued logic. -/
abbrev Pred (R : Type) := R → Option Bool

def holds (b : Option Bool) : Bool := b == some true

def and3 : Option Bool → Option Bool → Option Bool
  | some false, _ => some false
  | _, some false => some false
  | some true, some true => some true
  | _, _ => none

/-- `f AND (p) IS NOT TRUE`. -/
def andNotTrue (f p : Pred R) : Pred R := fun r => and3 (f r) (some !(holds (p r)))

/-- What `verifies` asks `filter_equivalent` to establish. -/
def Verifies (l r p : Pred R) : Prop := ∀ x, holds (andNotTrue l p x) = holds (andNotTrue r p x)

/-- `implies(P, xor(L, R))`, the `exact` flag. -/
def Exact (l r p : Pred R) : Prop := ∀ x, holds (p x) = true → holds (l x) ≠ holds (r x)

theorem holds_and_true (b : Option Bool) : holds (and3 b (some true)) = holds b := by
  rcases b with _ | _ | _ <;> rfl

theorem holds_and_false (b : Option Bool) : holds (and3 b (some false)) = false := by
  rcases b with _ | _ | _ <;> rfl

/-- The check means: rows on which `P` is not TRUE are kept alike. -/
theorem verifies_iff (l r p : Pred R) :
    Verifies l r p ↔ ∀ x, holds (p x) = false → holds (l x) = holds (r x) := by
  constructor
  · intro v x h
    have := v x
    simp only [andNotTrue, h, Bool.not_false, holds_and_true] at this
    exact this
  · intro h x
    simp only [andNotTrue]
    cases e : holds (p x)
    · simp only [Bool.not_false, holds_and_true]
      exact h x e
    · simp only [Bool.not_true, holds_and_false]

/-- The two queries: the same projection of the same rows, with different
    filters. -/
def select (f : Pred R) (proj : R → O) (t : List R) : List O := (t.filter fun x => holds (f x)).map proj

/-- proof.difference: with a verified surface, the queries return the same
    rows on every table where no row satisfies the predicate, and in general
    they agree on the rows outside the surface. -/
theorem surface_sound {l r p : Pred R} (v : Verifies l r p) (proj : R → O) :
    (∀ t : List R, (∀ x ∈ t, holds (p x) = false) → select l proj t = select r proj t) ∧
    (∀ t : List R, select l proj (t.filter fun x => !holds (p x)) =
      select r proj (t.filter fun x => !holds (p x))) := by
  have h := (verifies_iff l r p).mp v
  have off : ∀ t : List R, (∀ x ∈ t, holds (p x) = false) → select l proj t = select r proj t := by
    intro t none
    simp only [select]
    congr 1
    exact List.filter_congr fun x m => h x (none x m)
  exact ⟨off, fun t => off _ fun x m => by simpa using (List.mem_filter.mp m).2⟩

/-- proof.difference: with an exact surface, every row satisfying the
    predicate is a row the queries treat differently: on that row alone the
    results differ. -/
theorem exact_witness {l r p : Pred R} (e : Exact l r p) (proj : R → O) {x : R}
    (h : holds (p x) = true) : select l proj [x] ≠ select r proj [x] := by
  have d := e x h
  simp only [select, List.filter_cons, List.filter_nil]
  cases a : holds (l x) <;> cases b : holds (r x) <;> simp_all

/-- `L IS TRUE <> R IS TRUE`, the last candidate. -/
def xor (l r : Pred R) : Pred R := fun x => some (holds (l x) != holds (r x))

theorem holds_some (b : Bool) : holds (some b) = b := by cases b <;> rfl

/-- proof.difference: the final candidate always verifies and is exact, so a
    single differing WHERE slot always yields a surface. -/
theorem xor_surface (l r : Pred R) : Verifies l r (xor l r) ∧ Exact l r (xor l r) := by
  refine ⟨(verifies_iff l r _).mpr fun x h => ?_, fun x h => ?_⟩
  · simp only [xor, holds_some] at h
    cases a : holds (l x) <;> cases b : holds (r x) <;> simp_all
  · simp only [xor, holds_some] at h
    cases a : holds (l x) <;> cases b : holds (r x) <;> simp_all

/-- proof.difference negative control: a predicate that misses a differing
    row does not verify. `x > 0` against `x > 1` with `P = FALSE`. -/
theorem missing_row :
    ¬ Verifies (fun x : Int => some (decide (0 < x))) (fun x => some (decide (1 < x)))
      (fun _ => some false) := fun v => by
  have := v 1
  simp [andNotTrue, and3, holds] at this

#print axioms verifies_iff
#print axioms surface_sound
#print axioms exact_witness
#print axioms xor_surface
#print axioms missing_row

/-! The join surface: a LEFT JOIN against the same INNER JOIN. -/

def leftJoin (as : List α) (bs : List β) (on : α → β → Bool) : List (α × Option β) :=
  as.flatMap fun a =>
    match bs.filter (on a) with
    | [] => [(a, none)]
    | ms => ms.map fun b => (a, some b)

def innerJoin (as : List α) (bs : List β) (on : α → β → Bool) : List (α × Option β) :=
  as.flatMap fun a => (bs.filter (on a)).map fun b => (a, some b)

/-- The surface: a preserved row with no match (`NOT EXISTS (...)`). -/
def unmatched (bs : List β) (on : α → β → Bool) (a : α) : Bool := (bs.filter (on a)).isEmpty

/-- proof.difference: the outer-join identity. Where no preserved row lacks a
    match, LEFT JOIN and INNER JOIN agree; every unmatched row is a row the
    LEFT JOIN keeps and the INNER JOIN drops. -/
theorem join_surface (as : List α) (bs : List β) (on : α → β → Bool) :
    ((∀ a ∈ as, unmatched bs on a = false) → leftJoin as bs on = innerJoin as bs on) ∧
    (∀ a ∈ as, unmatched bs on a = true →
      (a, none) ∈ leftJoin as bs on ∧ (a, none) ∉ innerJoin as bs on) := by
  constructor
  · intro all
    induction as with
    | nil => rfl
    | cons a as ih =>
      have := all a (by simp)
      simp only [unmatched] at this
      simp only [leftJoin, innerJoin, List.flatMap_cons] at ih ⊢
      rw [ih fun a' m => all a' (by simp [m])]
      split
      · rename_i e; rw [e] at this; cases this
      · rfl
  · intro a m u
    simp only [unmatched, List.isEmpty_iff] at u
    refine ⟨?_, by simp [innerJoin]⟩
    simp only [leftJoin, List.mem_flatMap]
    exact ⟨a, m, by simp [u]⟩

#print axioms join_surface

end DifferenceProof
