import OrderedComparison

/- The NOT-comparison rule after column resolution. Each side denotes
   an independently varying value. A declared fact is a caller premise.
   Opaque expressions may compute NaN even from NaN-free columns. -/
namespace OrderedSQL
open JoinTrial.NullTruth

inductive Source where
  | known | declared | column | opaqueExpr
  deriving DecidableEq

def safe : Source → Bool
  | .known | .declared => true
  | .column | .opaqueExpr => false

def canFlip (op : Op) (l r : Source) := !ordered op || (safe l && safe r)

def permits (s : Source) (x : Cell) : Prop := safe s = true → x ≠ .nan

def Valid (op : Op) (l r : Source) : Prop :=
  ∀ x y, permits l x → permits r y →
    not3 (sql op (classify x y)) = sql (opposite op) (classify x y)

theorem canFlip_iff (op : Op) (l r : Source) : canFlip op l r = true ↔ Valid op l r := by
  constructor
  · intro h x y hx hy
    rw [mismatch, ← Bool.not_eq_true, hazard_iff]
    simp [canFlip] at h
    unfold permits at hx hy
    grind
  · intro valid
    by_cases h : ordered op = true
    · have left : safe l = true := by
        apply Classical.byContradiction
        intro hl
        have bad := (mismatch ..).mp (valid .nan (.rank 0) (by simp [permits, hl]) (by simp [permits]))
        simp [hazard, h, classify, unordered] at bad
      have right : safe r = true := by
        apply Classical.byContradiction
        intro hr
        have bad := (mismatch ..).mp (valid (.rank 0) .nan (by simp [permits]) (by simp [permits, hr]))
        simp [hazard, h, classify, unordered] at bad
      simp [canFlip, left, right]
    · simp [canFlip, h]

-- Ordered flips disclose exactly the declared facts they use. A proof
-- relying on a missing declaration stays conditional.
def used (op : Op) (l r : Source) : Bool × Bool :=
  let active := ordered op && canFlip op l r
  (active && l == .declared, active && r == .declared)

def addFact (s : Source) (provided : Bool) : Source :=
  if provided && s == .column then .declared else s

def need (op : Op) (l r : Source) : Bool × Bool :=
  let possible := ordered op && l != .opaqueExpr && r != .opaqueExpr
  (possible && l == .column, possible && r == .column)

theorem conditional (op : Op) (l r : Source) (a b : Bool) :
    Valid op (addFact l a) (addFact r b) ↔
      (ordered op = true → l ≠ .opaqueExpr ∧ r ≠ .opaqueExpr) ∧
      ((need op l r).1 = true → a = true) ∧ ((need op l r).2 = true → b = true) := by
  rw [← canFlip_iff]
  unfold canFlip need
  cases ho : ordered op <;> cases l <;> cases r <;> cases a <;> cases b <;> decide

def retain (s : Source) (recorded : Bool) : Source :=
  if s == .declared && !recorded then .column else s

theorem disclosed {op : Op} {l r : Source} (ok : canFlip op l r = true) (a b : Bool) :
    Valid op (retain l a) (retain r b) ↔
      ((used op l r).1 = true → a = true) ∧ ((used op l r).2 = true → b = true) := by
  rw [← canFlip_iff]
  simp only [used, canFlip] at *
  cases h : ordered op <;> cases l <;> cases r <;> cases a <;> cases b <;>
    simp [retain, safe, h] at *

def plan (op : Op) (l r : Source) : Bool × (Bool × Bool) × (Bool × Bool) :=
  (canFlip op l r, used op l r, need op l r)

theorem filter_preserved {R : Type} {op : Op} {l r : Source}
    (ok : canFlip op l r = true) (x y : R → Cell)
    (hl : ∀ row, permits l (x row)) (hr : ∀ row, permits r (y row)) (rows : List R) :
    rows.filter (fun row => holds (not3 (sql op (classify (x row) (y row))))) =
    rows.filter (fun row => holds (sql (opposite op) (classify (x row) (y row)))) := by
  have eq := fun row => (canFlip_iff ..).mp ok _ _ (hl row) (hr row)
  simp only [eq]

-- COUNT(*) WHERE IS_NAN(column) is zero exactly when a declared
-- no-NaN premise holds on every row. NULL contributes no violation.
def violations {R : Type} (column : R → Cell) (rows : List R) :=
  (rows.filter (fun r => isNan (column r))).length

theorem zero_iff {R : Type} (column : R → Cell) (rows : List R) :
    violations column rows = 0 ↔ ∀ r ∈ rows, permits .declared (column r) := by
  simp [violations, List.filter_eq_nil_iff, permits, safe, isNan]

theorem validated {R : Type} (op : Op) (l r : Source) (x y : R → Cell) (rows : List R)
    (ok : canFlip op l r = true)
    (knownL : l = .known → ∀ i ∈ rows, x i ≠ .nan)
    (knownR : r = .known → ∀ i ∈ rows, y i ≠ .nan)
    (left : (used op l r).1 = true → violations x rows = 0)
    (right : (used op l r).2 = true → violations y rows = 0) :
    rows.filter (fun i => holds (not3 (sql op (classify (x i) (y i))))) =
    rows.filter (fun i => holds (sql (opposite op) (classify (x i) (y i)))) := by
  apply List.filter_congr
  intro i hi
  apply congrArg holds
  have h := (disclosed ok (used op l r).1 (used op l r).2).mpr ⟨id, id⟩
  apply h
  · cases hl : (used op l r).1 <;> cases l <;> simp [retain, permits, safe]
    · exact knownL rfl i hi
    · exact knownL rfl i hi
    · exact (zero_iff ..).mp (left hl) i hi rfl
  · cases hr : (used op l r).2 <;> cases r <;> simp [retain, permits, safe]
    · exact knownR rfl i hi
    · exact knownR rfl i hi
    · exact (zero_iff ..).mp (right hr) i hi rfl

#print axioms zero_iff
#print axioms validated
#print axioms canFlip_iff
#print axioms conditional
#print axioms disclosed
#print axioms filter_preserved
end OrderedSQL
