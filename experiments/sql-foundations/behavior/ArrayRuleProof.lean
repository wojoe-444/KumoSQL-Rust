/- R-ARRAY-01 (docs/prover-rule-audit.md, section 2.1): lateral expansion
   and membership in `canonical/unnest.rs`.

   `rewrite_membership` replaces `EXISTS (SELECT 1 FROM UNNEST(arr) AS e
   WHERE e = x)` by `x IN UNNEST(arr)`, and only in a positive WHERE conjunct.
   EXISTS is never UNKNOWN, while IN UNNEST is UNKNOWN when `x` is NULL or no
   element matches and some element is NULL. The two agree on TRUE, which is
   all a positive conjunct observes; under NOT they differ. `membership` then
   turns `x IN UNNEST([1, 2])` into `x IN (1, 2)` when every element is an
   INT64 literal, which keeps the three-valued value. Lateral expansion keeps
   every element with its multiplicity and its offset, so the EXISTS rewrite
   does not apply to a join with UNNEST, which yields a row per match. -/
namespace ArrayRules

inductive Truth where
  | tt | ff | unk
  deriving DecidableEq, Repr

open Truth

def and3 : Truth → Truth → Truth
  | ff, _ => ff
  | _, ff => ff
  | tt, tt => tt
  | _, _ => unk

def not3 : Truth → Truth
  | tt => ff
  | ff => tt
  | unk => unk

def eq3 : Option Int → Option Int → Truth
  | some a, some b => if a = b then tt else ff
  | _, _ => unk

/-- `EXISTS (SELECT 1 FROM UNNEST(arr) AS e WHERE e = x)`: TRUE when some
    element row makes the filter TRUE, FALSE otherwise. -/
def existsEq (x : Option Int) (arr : List (Option Int)) : Truth :=
  if arr.any (fun e => eq3 e x == tt) then tt else ff

/-- `x IN UNNEST(arr)` as SQL defines it: the OR of `x = e` over the
    elements, FALSE for an empty array. -/
def inUnnest (x : Option Int) : List (Option Int) → Truth
  | [] => ff
  | e :: es =>
    match eq3 x e, inUnnest x es with
    | tt, _ => tt
    | _, tt => tt
    | ff, ff => ff
    | _, _ => unk

theorem eq3_comm (a b : Option Int) : eq3 a b = eq3 b a := by
  cases a <;> cases b <;> simp only [eq3]
  rename_i x y
  by_cases h : x = y
  · simp [h]
  · simp [h, Ne.symm h]

theorem in_true (x : Option Int) :
    ∀ arr : List (Option Int), inUnnest x arr = tt ↔ ∃ e ∈ arr, eq3 x e = tt
  | [] => by simp [inUnnest]
  | e :: es => by
    have ih := in_true x es
    simp only [inUnnest, List.mem_cons, exists_eq_or_imp]
    cases h1 : eq3 x e <;> cases h2 : inUnnest x es <;> simp_all

/-- The two forms are TRUE on the same rows. -/
theorem exists_true (x : Option Int) (arr : List (Option Int)) :
    existsEq x arr = tt ↔ inUnnest x arr = tt := by
  rw [in_true]
  unfold existsEq
  split
  · rename_i h
    obtain ⟨e, he, h⟩ := List.any_eq_true.mp h
    simp only [true_iff]
    exact ⟨e, he, by rw [eq3_comm]; simpa using h⟩
  · rename_i h
    simp only [Bool.not_eq_true, List.any_eq_false] at h
    simp only [reduceCtorEq, false_iff, not_exists, not_and]
    intro e he hx
    have := h e he
    rw [eq3_comm, hx] at this
    exact absurd this (by decide)

/-- R-ARRAY-01: in a positive WHERE conjunct, a row passes the rewritten
    filter exactly when it passed the original one. -/
theorem membership_filter (c : Truth) (x : Option Int) (arr : List (Option Int)) :
    and3 c (existsEq x arr) = tt ↔ and3 c (inUnnest x arr) = tt := by
  have h := exists_true x arr
  cases c <;> cases hE : existsEq x arr <;> cases hI : inUnnest x arr <;> simp_all [and3]

/-- Negative control: under NOT the forms differ, because EXISTS is FALSE
    where IN UNNEST is UNKNOWN (an array holding NULL). -/
theorem not_counterexample :
    not3 (existsEq (some 1) [none]) = tt ∧ not3 (inUnnest (some 1) [none]) = unk := by
  decide

/-- Negative control: a NULL probe makes IN UNNEST UNKNOWN, which a projection
    shows, while EXISTS reads FALSE. -/
theorem projection_counterexample :
    existsEq none [some 1] = ff ∧ inUnnest none [some 1] = unk := by decide

/-- `x IN (l₁, ..., lₙ)` over INT64 literals, also the OR of equalities. -/
def inList (x : Option Int) : List Int → Truth
  | [] => ff
  | l :: ls =>
    match eq3 x (some l), inList x ls with
    | tt, _ => tt
    | _, tt => tt
    | ff, ff => ff
    | _, _ => unk

/-- `membership`: an array of INT64 literals becomes an IN list with the same
    three-valued value. -/
theorem in_literals (x : Option Int) :
    ∀ ls : List Int, inUnnest x (ls.map some) = inList x ls
  | [] => rfl
  | l :: ls => by simp only [List.map_cons, inUnnest, inList, in_literals x ls]

/-! ## Lateral expansion -/

/-- `FROM t, UNNEST(t.arr) AS e WITH OFFSET o`: one row per element and
    offset, in array order. -/
def expand {ρ : Type} (arr : ρ → List (Option Int)) (rows : List ρ) :
    List (ρ × Option Int × Nat) :=
  rows.flatMap fun r => ((arr r).zipIdx).map fun p => (r, p.1, p.2)

/-- Every element keeps its multiplicity. -/
theorem expand_count {ρ : Type} [DecidableEq ρ] (arr : ρ → List (Option Int)) (r : ρ)
    (e : Option Int) :
    ((expand arr [r]).map fun p => p.2.1).count e = (arr r).count e := by
  simp only [expand, List.flatMap_cons, List.flatMap_nil, List.append_nil, List.map_map]
  have : ((fun p : ρ × Option Int × Nat => p.2.1) ∘ fun p : Option Int × Nat => (r, p.1, p.2)) =
      Prod.fst := rfl
  rw [this, ← List.unzip_fst, List.unzip_zipIdx_eq_prod]

/-- Every element keeps its offset: the offsets of one row are 0, 1, 2, ... -/
theorem expand_offsets {ρ : Type} (arr : ρ → List (Option Int)) (r : ρ) :
    (expand arr [r]).map (fun p => p.2.2) = List.range (arr r).length := by
  simp only [expand, List.flatMap_cons, List.flatMap_nil, List.append_nil, List.map_map]
  have : ((fun p : ρ × Option Int × Nat => p.2.2) ∘ fun p : Option Int × Nat => (r, p.1, p.2)) =
      Prod.snd := rfl
  rw [this, ← List.unzip_snd, List.unzip_zipIdx_eq_prod]
  simp [List.range_eq_range']

/-- Negative control: a join with UNNEST yields a row per matching element,
    so it is not the one-row EXISTS filter (the rewrite applies to EXISTS
    only). -/
theorem join_counterexample :
    ((expand (fun _ : Unit => [some 1, some 1]) [()]).filter
        (fun p => eq3 p.2.1 (some 1) == tt)).length = 2 ∧
      existsEq (some 1) [some 1, some 1] = tt := by decide

#print axioms eq3_comm
#print axioms in_true
#print axioms exists_true
#print axioms membership_filter
#print axioms not_counterexample
#print axioms projection_counterexample
#print axioms in_literals
#print axioms expand_count
#print axioms expand_offsets
#print axioms join_counterexample

end ArrayRules
