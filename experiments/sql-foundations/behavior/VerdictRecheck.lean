import VerdictBoolean
import VerdictProof

namespace PredicateVerdict
open BoolCertificate JoinTrial.NullTruth

structure Pair where
  slot : Slot
  left : Expr
  right : Expr
  tree : Tree

def unconditional : Expr := .lit .isTrue

/-- Positions determine the obligation. Even an identity claim requires
    an independent syntax comparison or a certificate of agreement. -/
def Pair.valid (p : Pair) (guard : Expr) (full : Bool) :=
  decide (p.left = p.right) || check guard p.left p.right full p.tree

theorem valid_pair {p : Pair} {guard : Expr} {full : Bool}
    (ok : p.valid guard full = true) (r : Row) (kept : holds (guard.eval r) = true) :
    holds (p.left.eval r) = holds (p.right.eval r) ∧
    (full = true → p.left.eval r = p.right.eval r) := by
  rcases Bool.or_eq_true_iff.mp ok with same | cert
  · rw [of_decide_eq_true same]
    exact ⟨rfl,fun _ => rfl⟩
  exact checked cert r kept

def recheck (base : List String) (nan : String) (w : Pair) (cols : List Pair) :=
  if w.slot.kind == .whereSlot && w.valid unconditional false &&
      cols.all (fun c => c.slot.kind == .projection && c.valid w.left true) then
    verdict base nan (w.slot :: cols.map Pair.slot)
  else none

def query (side : Pair → Expr) (w : Pair) (cols : List Pair) (rows : List Row) :=
  (rows.filter fun r => holds ((side w).eval r)).map fun r =>
    cols.map fun c => (side c).eval r

/-- For a common input, equality includes duplicate rows, column order and
    all NULLs. It needs no correctness assumption about any solver answer. -/
theorem checked_query {base out : List String} {nan : String} {w : Pair} {cols : List Pair}
    (ok : recheck base nan w cols = some out) (rows : List Row) :
    query Pair.left w cols rows = query Pair.right w cols rows ∧
    ∀ c ∈ cols, c.slot.identical = false →
      ∃ p, c.slot.row false = some p ∧ nan ∈ out ∧
        ∀ t ∈ c.slot.labels ++ p.premises ++ p.notes, t ∈ out := by
  unfold recheck at ok
  split at ok
  case isFalse => contradiction
  next h =>
    obtain ⟨⟨_,filter⟩,columns⟩ := by
      simpa only [Bool.and_eq_true, List.all_eq_true, beq_iff_eq] using h
    constructor
    · have agree (r : Row) := (valid_pair filter r rfl).1
      unfold query
      induction rows with
      | nil => rfl
      | cons r rs ih =>
        cases kept : holds (w.left.eval r) with
        | false => simp [← agree, kept, ih]
        | true =>
          have values : (cols.map fun c => c.left.eval r) =
              (cols.map fun c => c.right.eval r) := by
            apply List.map_congr_left
            intro c mem
            exact (valid_pair (columns c mem).2 r kept).2 rfl
          simp [← agree, kept, values, ih]
    · intro c mem diff
      exact projection_requires_value ok
        (List.mem_cons_of_mem _ (List.mem_map_of_mem mem)) (columns c mem).1 diff

private def splitBoth : Tree :=
  .split 0 (.split 1 .closed .closed) (.split 1 .closed .closed)

private def sample (k : FilterRule.Kind) (a b : Expr) : Pair :=
  ⟨⟨k,false,true,true,[],fun _ => some ⟨["premise"],[]⟩⟩,a,b,splitBoth⟩

private def allRows := sample .whereSlot unconditional unconditional
private def nullable := sample .projection (.col 0) (.isTrue (.col 0))

-- Even a purported successful value proof cannot justify changing NULL to FALSE.
example : verdict [] "NaN" [allRows.slot,nullable.slot] = some ["premise","NaN"] := by decide
example : recheck [] "NaN" allRows [nullable] = none := by decide

-- As filters the same pair agrees. On the surviving rows the values agree too.
private def selected := sample .whereSlot (.col 0) (.isTrue (.col 0))
example : recheck [] "NaN" selected [nullable] = some ["premise","NaN"] := by decide

-- Neither a bogus identity flag nor a tree with a missing split can bypass the check.
example : recheck [] "NaN" allRows
    [{ nullable with slot := { nullable.slot with identical := true } }] = none := by decide
example : recheck [] "NaN" { selected with tree := .closed } [nullable] = none := by decide

-- The Rust replay has exactly two nullable columns. Split both bits of
-- each column, independently of any branching choice in the solver.
private def exhaustive : Nat → Tree
  | 0 => .closed
  | n+1 => .split n (exhaustive n) (exhaustive n)

def observed (kind : FilterRule.Kind) (same free plain filter value : Bool)
    (a b : Expr) : Pair :=
  let row := fun (isFilter : Bool) =>
    if (if isFilter then filter else value) then some (RowProof.mk [] []) else none
  ⟨⟨kind,same,free,plain,[],row⟩,a,b,exhaustive 4⟩

def replayed (w : Pair) (cols : List Pair) (expected : Option (List String)) : Bool :=
  verdict [] "NaN" (w.slot :: cols.map Pair.slot) == expected &&
  recheck [] "NaN" w cols == expected &&
  ((w.valid unconditional false && cols.all (fun c => c.valid w.left true)) == expected.isSome)

#print axioms valid_pair
#print axioms checked_query
end PredicateVerdict
