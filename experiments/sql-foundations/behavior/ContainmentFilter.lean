import ContainmentCounts

/- The stronger-filter rule on aligned rows. SQL FALSE and UNKNOWN both
   fail a filter. Implication concerns only the TRUE rows. -/
namespace Containment

variable {R K : Type}

abbrev Predicate (R : Type) := R → Option Bool

def passes (p : Predicate R) (r : R) := p r == some true

def Implies (p q : Predicate R) : Prop := ∀ r, p r = some true → q r = some true

theorem narrowed {p q : Predicate R} (h : Implies p q) {a b : List R}
    (sub : a.Sublist b) : (a.filter (passes p)).Sublist (b.filter (passes q)) := by
  induction sub with
  | slnil => exact .slnil
  | cons r _ ih =>
    rw [List.filter_cons]
    split
    · exact ih.cons r
    · exact ih
  | cons₂ r _ ih =>
    rw [List.filter_cons, List.filter_cons]
    by_cases hp : passes p r = true
    · have hq : passes q r = true := by
        simp [passes] at hp ⊢
        exact h r hp
      rw [if_pos hp, if_pos hq]
      exact ih.cons₂ r
    · rw [if_neg hp]
      split
      · exact ih.cons r
      · exact ih

-- A grouping or window computation can change every output. Require
-- identical inputs to such a stage, but permit narrowing afterwards.
def phase (f : Option (List R → List R)) (rows : List R) := (f.getD id) rows

def Aligned (blocked : Bool) (p q : Predicate R) : Prop :=
  Implies p q ∧ (blocked = true → Implies q p)

def run (group window : Option (List R → List R)) (w h q : Predicate R)
    (rows : List R) : List R :=
  let groups := phase group (rows.filter (passes w))
  let ranked := phase window (groups.filter (passes h))
  ranked.filter (passes q)

theorem same_rows {p q : Predicate R} (pq : Implies p q) (qp : Implies q p)
    (rows : List R) : rows.filter (passes p) = rows.filter (passes q) := by
  have eq : passes p = passes q := by
    funext r
    exact Bool.eq_iff_iff.mpr (by simpa [passes] using (show p r = some true ↔ q r = some true from ⟨pq r, qp r⟩))
  rw [eq]

theorem pipeline {group window : Option (List R → List R)}
    {w w' h h' q q' : Predicate R}
    (hw : Aligned (group.isSome || window.isSome) w w')
    (hh : Aligned window.isSome h h') (hq : Implies q q') (rows : List R) :
    (run group window w h q rows).Sublist (run group window w' h' q' rows) := by
  apply narrowed hq
  cases window with
  | some f =>
    rw [same_rows hw.1 (hw.2 (by simp)), same_rows hh.1 (hh.2 rfl)]
    exact .refl _
  | none =>
    apply narrowed hh.1
    cases group with
    | some f =>
      rw [same_rows hw.1 (hw.2 rfl)]
      exact .refl _
    | none => exact narrowed hw.1 (.refl _)

def project (distinct : Bool) (key : R → K) [DecidableEq K] (rows : List R) :=
  if distinct then Bags.distinct [] (rows.map key) else rows.map key

theorem projected [DecidableEq K] {a b : List R}
    (h : a.Sublist b) (key : R → K) (d : Bool) (s : Mode) :
    Within s (project d key a) (project d key b) := by
  intro k
  have le := (h.map key).count_le k
  cases d
  · exact mono s le
  · simp only [project, ↓reduceIte, distinct_count]
    exact mono s (mono .set le)

-- LIMIT can select different rows even when the inputs form a subsequence.
example : [12].Sublist [8, 12] ∧
    ¬ Within .set (Bags.page [12] 0 1) (Bags.page [8, 12] 0 1) := by
  rw [← no_excess]; decide

-- Threshold leaves of the executable query checker.
def threshold (value : R → Option Int) (bound : Option Int) : Predicate R :=
  fun r => match bound with
    | none => some true
    | some n => (value r).map fun v => decide (n < v)

def tighter : Option Int → Option Int → Bool
  | _, none => true
  | some x, some y => decide (y ≤ x)
  | none, some _ => false

theorem threshold_imp (value : R → Option Int) {x y : Option Int}
    (h : tighter x y = true) : Implies (threshold value x) (threshold value y) := by
  intro r
  cases x <;> cases y <;> cases hv : value r <;> simp [tighter, threshold, hv] at h ⊢ <;> omega

#print axioms pipeline
#print axioms projected
#print axioms threshold_imp
end Containment
