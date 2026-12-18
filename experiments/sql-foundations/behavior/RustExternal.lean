/- Generated with --external from crates/kumosql-prover/src/z3.rs and
   crates/kumosql-prover/src/sqlsolver.rs. Do not edit. -/
namespace RustExternal

/-- `Check` of z3.rs, one per `(check-sat)` of the script. -/
inductive Check
  | domain
  | control
  | lazy
  | errors
  | rows
deriving DecidableEq, Repr

/-- `Verdict` of z3.rs. -/
inductive Verdict
  | sat
  | unsat
  | unknown
deriving DecidableEq, Repr

/-- `Check::marker`. -/
def Check.marker : Check → String
  | .domain => "kumo:domain"
  | .control => "kumo:control"
  | .lazy => "kumo:lazy"
  | .errors => "kumo:errors"
  | .rows => "kumo:rows"

/-- The checks `encode` asks for, in script order. `hasLazy` is
    `!lazy.is_empty()` and `hasStrict` is
    `!(l.strict.is_empty() && r.strict.is_empty())`. -/
def checksFor (hasLazy hasStrict : Bool) : List Check :=
  [.domain, .control] ++ (if hasLazy then [.lazy] else []) ++
    (if hasStrict then [.errors] else []) ++ [.rows]

/-- The answer word of `read_verdicts`. -/
def word : String → Option Verdict
  | "sat" => some .sat
  | "unsat" => some .unsat
  | "unknown" => some .unknown
  | "timeout" => some .unknown
  | _ => none

/-- The loop of `read_verdicts` without a model, from line `pos` (`at`). -/
def readFrom (lines : List String) : Nat → List Check → Option (List (Check × Verdict))
  | _, [] => some []
  | pos, c :: cs =>
    if lines[pos]? != some c.marker then none else
    match word ((lines[pos + 1]?).getD "") with
    | none => none
    | some v => ((c, v) :: ·) <$> readFrom lines (pos + 1 + 1) cs

/-- `read_verdicts(&stdout, checks, false)` over `lines`, the trimmed
    non-empty lines of `stdout`. -/
def readVerdicts (lines : List String) (checks : List Check) : Option (List (Check × Verdict)) :=
  if lines.any (·.startsWith "(error") then none else
  if lines.length != 2 * checks.length then none else
  readFrom lines 0 checks

/-- The `verdict_of` closure. -/
def verdictOf (vs : List (Check × Verdict)) (c : Check) : Option Verdict :=
  (vs.find? (·.1 == c)).map (·.2)

/-- The end of `prove_equivalent_z3` once `read_verdicts` gave `vs`:
    the assumptions of a Proven result, none otherwise. -/
def verdict (assumptions : List String) (vs : List (Check × Verdict)) : Option (List String) :=
  if ((verdictOf vs .domain != (some .sat)) || (verdictOf vs .control != (some .unsat))) then none else
  if vs.any (·.2 == .unknown) then none else
  if (verdictOf vs .lazy == (some .sat)) then none else
  if (verdictOf vs .errors == (some .sat)) then none else
  match verdictOf vs .rows with
  | some .unsat => some assumptions
  | _ => none

/-- `prove_equivalent_z3` after Z3 completed with the output lines `lines`:
    the assumptions of a Proven result (`encoded.assumptions`), none otherwise. -/
def z3 (hasLazy hasStrict : Bool) (assumptions lines : List String) : Option (List String) :=
  match readVerdicts lines (checksFor hasLazy hasStrict) with
  | none => none
  | some vs => verdict assumptions vs

/-- `run_sqlsolver` after the runner returned `verdicts` for the pairs
    `(left, right)`, `(left, control left)` and `(right, control right)`:
    the assumptions of a Proven result (`SQLSOLVER_ASSUMPTIONS`), none otherwise. -/
def sqlsolver (assumptions verdicts : List String) : Option (List String) :=
  match verdicts with
  | [main, leftControl, rightControl] =>
    if ((leftControl == "EQ") || (rightControl == "EQ")) then none else
    if (main == "EQ") then some assumptions else none
  | _ => none

end RustExternal
