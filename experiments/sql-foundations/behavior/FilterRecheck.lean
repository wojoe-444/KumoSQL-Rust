import FilterProof

/- Independent development check of integer thresholds on aligned
   root rows. None means no restriction. Both predicates see the
   same nullable value on any particular row of their phase. -/
namespace FilterRule
open Containment

structure Bounds where
  narrow : Option Int
  broad : Option Int
  evidence : Evidence

def checkSlot (l r : Root) (k : Kind) (b : Bounds) :=
  (step l r true ⟨k,b.evidence⟩).any fun a =>
    tighter b.narrow b.broad && (a.narrowed || tighter b.broad b.narrow)

theorem checked_slot {l r : Root} {k : Kind} {b : Bounds}
    (ok : checkSlot l r k b = true) {R : Type} (value : R → Option Int) :
    Aligned (blocked l r k) (threshold value b.narrow) (threshold value b.broad) := by
  obtain ⟨a,stepOk,valid⟩ := Option.any_eq_true _ _ |>.mp ok
  obtain ⟨forward,rev⟩ := Bool.and_eq_true_iff.mp valid
  refine ⟨threshold_imp value forward,fun barrier => ?_⟩
  rcases Bool.or_eq_true_iff.mp rev with strict | back
  · exact absurd barrier (by simp [(step_safe stepOk strict).2])
  · exact threshold_imp value back

/-- A missing HAVING or QUALIFY slot represents no filter on either
    side. An unchanged predicate outside the extracted threshold fragment
    must be accounted for in the shared transformation instead. -/
def maybeSlot (l r : Root) (k : Kind) (present : Bool) (b : Bounds) :=
  if present then checkSlot l r k b else b.narrow.isNone && b.broad.isNone

theorem checked_optional {l r : Root} {k : Kind} {b : Bounds} {present : Bool}
    (ok : maybeSlot l r k present b = true) {R : Type} (value : R → Option Int) :
    Aligned (blocked l r k) (threshold value b.narrow) (threshold value b.broad) := by
  cases present with
  | true => exact checked_slot ok value
  | false =>
    simp [maybeSlot] at ok
    simp [Aligned, Implies, ok]

def slots (l : Root) (inner : List Slot) (w h q : Bounds) :=
  inner ++ [Slot.mk .whereSlot w.evidence] ++
    (if havingSlot l then [Slot.mk .having h.evidence] else []) ++
    (if l.qualify.isSome then [Slot.mk .qualify q.evidence] else [])

def checkRoot (l r : Root) (inner : List Slot) (w h q : Bounds) :=
  (collect l r (slots l inner w h q)).isSome &&
  checkSlot l r .whereSlot w &&
  maybeSlot l r .having (havingSlot l) h &&
  maybeSlot l r .qualify l.qualify.isSome q

def grouping (l r : Root) :=
  (l.grouped || (calls l).any aggregate) || (r.grouped || (calls r).any aggregate)

def ranking (l r : Root) := (calls l).any Call.over || (calls r).any Call.over

/-- A claimed implication or equivalence cannot establish inclusion on
    its own. Recheck both directions when the translated step depends on
    equality. Grouping and window functions can be arbitrary common
    transforms, with their presence determined by the supplied calls. -/
theorem checked_pipeline {l r : Root} {inner : List Slot} {w h q : Bounds}
    (ok : checkRoot l r inner w h q = true) {R K : Type} [DecidableEq K]
    (value : R → Option Int) (key : R → K) (rows : List R)
    (group window : Option (List R → List R))
    (g : group.isSome = grouping l r) (v : window.isSome = ranking l r)
    (distinct : Bool) (mode : Mode) :
    Within mode
      (project distinct key (run group window (threshold value w.narrow)
        (threshold value h.narrow) (threshold value q.narrow) rows))
      (project distinct key (run group window (threshold value w.broad)
        (threshold value h.broad) (threshold value q.broad) rows)) := by
  simp only [checkRoot,Bool.and_eq_true] at ok
  obtain ⟨⟨⟨_,hw⟩,hh⟩,hq⟩ := ok
  apply projected
  apply pipeline
  · rw [g,v]
    simpa [blocked,groups,windows,all_clauses,grouping,ranking] using checked_slot hw value
  · rw [v]
    simpa [blocked,windows,all_clauses,ranking] using checked_optional hh value
  · exact (checked_optional hq value).1

private def plain : Root := ⟨false,[],none,none⟩
private def trivial : Bounds := ⟨none,none,⟨true,false,false,false,false,[]⟩⟩
private def candidate : Bounds := ⟨some 10,some 5,⟨false,false,false,true,false,[]⟩⟩

example : checkRoot plain plain [] candidate trivial trivial = true := by decide

-- Deliberately wrong successful solver answer, same shape.
example : checkRoot plain plain [] {candidate with narrow := some 3}
    trivial trivial = false := by decide

-- No separate HAVING slot. COUNT still consumes the filtered rows.
example :
    let root := {plain with having := some [⟨"COUNT",false⟩]}
    havingSlot root = false ∧ checkRoot root root [] candidate trivial trivial = false := by decide

-- A change in just the broad projection must also block narrowing.
example :
    let root := {plain with projection := [.star [[⟨"SUM",true⟩]]]}
    checkRoot plain root [] candidate trivial trivial = false := by decide

#print axioms checked_slot
#print axioms checked_optional
#print axioms checked_pipeline
end FilterRule
