namespace VolatilityGate

/-- One function callback. Names are uppercase. Equal expression IDs
    stand for equal ASTs after removing grouping parentheses. -/
structure Call where
  name : String
  over : Bool := false
  orderedRows : Bool := false
  named : Bool := false
  text : String := ""
  first : Option Nat := none
  orderBy : List Nat := []

inductive Sample where
  | absent | table | derived | pipe
  deriving DecidableEq

/-- The unkeyed array and inner LIMIT checks use the same query and facts.
    The window report can also use SQLX keys. -/
structure Trace where
  calls : List Call := []
  samples : List Sample := []
  constructed : Bool := false
  system : Bool := false
  innerLimits : Nat := 0
  limit : Bool := false
  ordered : Bool := false
  unsupported : Bool := false
  arrayTie : Bool := false
  limitTie : Bool := false
  windowUnsupported : Bool := false
  windowTie : Bool := false

inductive Finding where
  | array (detail : String)
  | window (detail : String)
  | limit | other
  deriving DecidableEq

structure Report where
  findings : List Finding := []
  facts : List String := []
  unsupported : Option String := none

inductive Pipe where
  | limit | sample | other
  deriving DecidableEq

structure QueryVisit where
  limit : Bool := false
  pipes : List Pipe := []

inductive Visit where
  | call (c : Call)
  | sampleTable | sampleDerived | unnest | arraySubquery | system
  | inner (q : QueryVisit)
  | other

/-- Root metadata and visitor callbacks in traversal order. The unkeyed
    checks share a report, while windows can also use SQLX keys. -/
structure Evidence where
  root : QueryVisit := {}
  ordered : Bool := false
  visits : List Visit := []
  report : Report := {}
  keyed : Report := {}

end VolatilityGate
