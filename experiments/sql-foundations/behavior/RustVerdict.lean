import VerdictInput

/- Generated from the predicate path in smt.rs and util.rs with --verdict. -/
namespace PredicateVerdict

def align {Shape A : Type} [DecidableEq Shape] (left right : Shape)
    (lt rt : String) (xs ys : List A) : Option (List (A × A)) :=
  if ((xs.length != ys.length || lt != rt) || left != right) then none else some (xs.zip ys)

def insertLabel (acc : List String) (t : String) :=
  if !acc.contains t then acc ++ [t] else acc

def dedup (xs : List String) := xs.foldl insertLabel []

def step (s : Slot) : Option Outcome :=
  let filter := s.kind != .projection
  if s.identical || (filter && s.free) then some ⟨[], false⟩
  else if filter && s.plain then some ⟨s.labels, false⟩
  else match s.row filter with
    | none => none
    | some proof => some ⟨s.labels ++ proof.premises ++ proof.notes, true⟩

def loop : List Slot → Option Outcome
  | [] => some ⟨[], false⟩
  | s :: ss => do
    let a ← step s
    let b ← loop ss
    return ⟨a.used ++ b.used, a.usesRows || b.usesRows⟩

def verdict (base : List String) (note : String) (ss : List Slot) : Option (List String) :=
  match loop ss with
  | none => none
  | some o => some (dedup (base ++ o.used ++ if o.usesRows then [note] else []))

end PredicateVerdict
