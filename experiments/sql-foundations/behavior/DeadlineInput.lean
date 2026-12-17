namespace ProverTime

/-- Abstract clock units. A checked addition beyond the supplied
    representable range produces no new limit. -/
structure Request where
  start : Nat
  duration : Option Nat
  maximum : Nat
  installedAt : Nat

structure Clock where
  limit : Option Nat := none
  hit : Bool := false
  ticks : Nat := 0
  deriving DecidableEq

/-- Every change to the thread-local clock state: a direct read, an
    amortized read, or a scope guard that is installed, sees the inner
    events and is dropped before the next outer event (stack discipline). -/
inductive Poll where
  | direct (now : Nat)
  | step (now : Nat)
  | nested (q : Request) (inner : List Poll)

inductive Status where
  | proven | conditional | different | unknown
  deriving DecidableEq

/-- Opaque witness and condition identifiers. Preserve label order and
    method text, erasing diagnostics, reasons and normalized SQL. -/
structure Verdict where
  status : Status := .unknown
  method : Option String := none
  witness : Option Nat := none
  assumptions : List String := []
  conditions : List Nat := []
  timedOut : Bool := false
  deriving DecidableEq

structure Gates where
  structuralOnly : Bool
  reliesOnOutput : Bool
  rewritten : Bool
  originalsAccepted : Bool

end ProverTime
