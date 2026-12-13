import AdmissionInput
import ContainmentCounts

/- Observation after SQLX binding and parsing. The paired shape is absent
   unless both inputs parse and the pairing succeeds. -/
namespace Directional
open Containment RustAdmission ProofAdmission

inductive Side where
  | left | right
  deriving DecidableEq

structure Wrappers where
  hasWith : Bool
  ordered : Bool
  limited : Bool
  piped : Bool

inductive Status where
  | contained | refuted | unknown
  deriving DecidableEq

structure Shape where
  cannotFail : Bool
  noFloat : Bool
  deterministic : Bool
  givenFacts : Bool

structure Report where
  status : Status
  mode : Mode
  assumptions : List String

structure Assessment where
  outcome : Outcome
  mode : Mode
  names : Bool
  types : Bool
  deterministic : Bool
  givenFacts : Bool
  premises : List Claim

structure Request where
  mode : Mode
  position : Bool
  admission : Policy

end Directional
