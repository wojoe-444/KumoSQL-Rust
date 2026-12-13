/- Inputs for the stronger-filter projection after canonicalization and
   alignment. Each expression supplies its shallow, normalized call trace.
   Subquery calls belong to their own query. -/
namespace FilterRule

structure Call where
  baseName : String
  over : Bool

abbrev Calls := List Call

inductive Item where
  | expr (calls : Calls)
  | star (replacements : List Calls)
  | qualified (qualifier : Calls) (replacements : List Calls)

structure Root where
  grouped : Bool
  projection : List Item
  having : Option Calls
  qualify : Option Calls

inductive Kind where
  | whereSlot | having | qualify | on | projection
  deriving DecidableEq

structure Evidence where
  identical : Bool
  sameFree : Bool
  sameFacts : Bool
  impliesFree : Bool
  impliesFacts : Bool
  labels : List String

structure Slot where
  kind : Kind
  evidence : Evidence

structure Result where
  narrowed : Bool
  used : List String

inductive Placement where
  | unchanged | early | trailing
  deriving DecidableEq

end FilterRule
