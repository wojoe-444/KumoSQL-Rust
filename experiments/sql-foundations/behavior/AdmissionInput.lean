import ProofAdmission

/- Inputs to the translation. The assessment and premise classifications
   come from the caller. Reason strings and details of unmet conditions
   are erased because the translated decision never branches on them. -/
namespace RustAdmission
open ProofAdmission

inductive Kind where
  | SuccessfulResultsScope | ClosedEvaluation | DeclaredType | DeclaredFact
  | NoNan | FloatAggregationOrder | SameTieBreaking | Routine | ExactArithmetic
  | NameResolution | Unrecognized
  deriving DecidableEq

inductive Discharge where
  | input | proved | scope | external
  deriving DecidableEq

structure Claim where
  kind : Kind
  discharge : Discharge
  deriving DecidableEq

/-- Structural judgments upstream of discharge. -/
structure Signals where
  sameQuery : Bool
  cannotFail : Bool
  noFloat : Bool

abbrev Registry := String → Option Kind

structure Entry where
  text : String
  claim : Claim
  deriving DecidableEq

def insertFresh (entries : List Entry) (e : Entry) : List Entry :=
  if e ∈ entries then entries else entries ++ [e]

structure Input where
  outcome : Outcome
  names : Bool
  orderIgnored : Bool
  deterministic : Bool
  givenFacts : Bool
  missing : Nat
  premises : List Claim

inductive Action where
  | pass | record | reject
  deriving DecidableEq

structure Log where
  refusals : List Claim
  relied : List Claim

def push (s : Log) (c : Claim) : Action → Log
  | .pass => s
  | .reject => {s with refusals := s.refusals ++ [c]}
  | .record => {s with relied := s.relied ++ [c]}

/-- Projection of the for loop with two mutable vectors, one push at a time. -/
def collect (p : Policy) (step : Policy → Claim → Action) (xs : List Claim) : Log :=
  xs.foldl (fun s c => push s c (step p c)) ⟨[], []⟩

end RustAdmission
