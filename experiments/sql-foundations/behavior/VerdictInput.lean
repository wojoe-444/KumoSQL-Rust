import FilterInput

namespace PredicateVerdict

structure RowProof where
  premises : List String
  notes : List String

/-- Alignment, expression equality and solver results are inputs.
    The argument to row is true for filter agreement and false for value equality. -/
structure Slot where
  kind : FilterRule.Kind
  identical : Bool
  free : Bool
  plain : Bool
  labels : List String
  row : Bool → Option RowProof

structure Outcome where
  used : List String
  usesRows : Bool

def insertLabel (acc : List String) (t : String) :=
  if acc.contains t then acc else acc ++ [t]

def dedup (xs : List String) := xs.foldl insertLabel []

end PredicateVerdict
