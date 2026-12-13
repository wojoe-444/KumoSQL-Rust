namespace VolatilityGate

/-- One function callback. The name is upper case. The final flag
    supplies order_decides for an order-dependent aggregate. -/
structure Call where
  name : String
  over : Bool := false
  orderedRows : Bool := false
  named : Bool := false
  decided : Bool := false

inductive Sample where
  | absent | table | derived | pipe
  deriving DecidableEq

/-- The unkeyed array and inner LIMIT checks use the same query and facts.
    The window report can also use SQLX keys. -/
structure Trace where
  calls : List Call := []
  samples : List Sample := []
  expansion : Bool := false
  constructed : Bool := false
  innerLimits : Nat := 0
  limit : Bool := false
  ordered : Bool := false
  unsupported : Bool := false
  arrayTie : Bool := false
  limitTie : Bool := false
  windowUnsupported : Bool := false
  windowTie : Bool := false

end VolatilityGate
