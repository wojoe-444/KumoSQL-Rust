import RustBounded

namespace Pages
open Bounded

abbrev Row := List (Option String)
abbrev Rows := List Row
abbrev Render := Json → String

/-- A finite supply of transport answers. Elapsed time is read only on
    an unfinished poll. Exhaustion models no further answer. -/
structure Frame where
  reply : Reply
  elapsed : Nat

structure Job where
  project : String
  id : Option String
  location : Option String
  deriving DecidableEq

inductive Request where
  | poll (ms : String)
  | page (token : String) (size : String)
  deriving DecidableEq

abbrev Gets := List (Job × Request)

inductive Outcome (α : Type) where
  | ok (result : α)
  | failed
  | timeout
  | overflow
  deriving DecidableEq

structure Log (α : Type) where
  gets : Gets
  outcome : Outcome α
  deriving DecidableEq

structure Data where
  rows : Rows
  billed : Option Nat
  deriving DecidableEq

structure Run where
  job : Job
  columns : List String
  data : Data
  estimated : Option Nat
  cache : Bool
  deriving DecidableEq

def string : Option Json → Option String
  | some (.str s) => some s
  | _ => none

def array : Option Json → List Json
  | some (.arr xs) => xs
  | _ => []

def boolean : Option Json → Option Bool
  | some (.bool b) => some b
  | _ => none

def sub (v : Json) (key name : String) :=
  (field v key).bind (field · name)

def Log.map (f : α → β) (l : Log α) : Log β :=
  ⟨l.gets, match l.outcome with
          | .ok x => .ok (f x)
          | .failed => .failed
          | .timeout => .timeout
          | .overflow => .overflow⟩

def Log.bind (l : Log α) (f : α → Log β) : Log β :=
  match l.outcome with
  | .ok a => ⟨l.gets ++ (f a).gets,(f a).outcome⟩
  | .failed => ⟨l.gets,.failed⟩
  | .timeout => ⟨l.gets,.timeout⟩
  | .overflow => ⟨l.gets,.overflow⟩

end Pages
