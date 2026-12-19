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

/-! The FROM clauses `encode` accepts (`side`, `add_source`). -/

/-- What `side` reads of a query besides its FROM clause: `query.with`,
    `query.order_by`, `query.limit`, `query.is_pipe()`, whether `query.body`
    is one SELECT, and that SELECT's `distinct`, `select_as`, `group_by`,
    `having`, `qualify` and `window`. -/
structure Shape where
  withSome : Bool
  orderByEmpty : Bool
  limitSome : Bool
  pipe : Bool
  single : Bool
  distinct : Bool
  selectAsSome : Bool
  groupBySome : Bool
  havingSome : Bool
  qualifySome : Bool
  windowEmpty : Bool

/-- `JoinKind`. -/
inductive Kind where
  | inner | left | right | full | cross
  deriving DecidableEq

/-- A `TableFactor`: a base table with its key (`name.table_name().dotted()`)
    and whether it has `FOR SYSTEM_TIME AS OF` and `TABLESAMPLE`, or any other
    item. -/
inductive Factor where
  | table (key : String) (systemTime sample : Bool)
  | other

/-- A `JoinConstraint`; the ON condition itself is encoded (VP-09.O1). -/
inductive Constraint where
  | on | using | none
  deriving DecidableEq

/-- A `Join`: its kind, `natural`, relation and constraint. -/
structure Join where
  kind : Kind
  natural : Bool
  relation : Factor
  constraint : Constraint

/-- A `TableWithJoins` of the FROM clause. -/
structure Twj where
  relation : Factor
  joins : List Join

set_option linter.unusedVariables false in
/-- `add_source`: the key it pushes to `self.sources`, or none when it
    refuses. It also refuses a table missing from the schema and an alias used
    twice, which only removes successes and is not modeled. -/
def source : Factor → Option String
  | .table key systemTime sample => if (systemTime || sample) then none else some key
  | .other => none

/-- One join of the FROM loop of `side`: the key `add_source` pushes for its
    relation, or none when the loop refuses. -/
def joined (j : Join) : Option String :=
  if ((!(match j.kind with | .inner | .cross => true | _ => false)) || j.natural) then none else
  match source j.relation with
  | none => none
  | some key =>
    match j.constraint with
    | .using => none
    | _ => some key

/-- The FROM loop of `side`: the tables of the side, in `self.sources` order. -/
def fromTables : List Twj → Option (List String)
  | [] => some []
  | t :: ts =>
    match source t.relation, t.joins.mapM joined, fromTables ts with
    | some key, some keys, some rest => some (key :: keys ++ rest)
    | _, _, _ => none

/-- `side`: the `tables` of the side it returns, or none when it refuses.
    Encoding the conditions and the select list may also refuse, which only
    removes successes and is not modeled. -/
def side (s : Shape) (from_ : List Twj) : Option (List String) :=
  if s.withSome then none else
  if ((!s.orderByEmpty) || s.limitSome) then none else
  if s.pipe then none else
  if !s.single then none else
  if s.distinct then none else
  if s.selectAsSome then none else
  if (s.groupBySome || s.havingSome) then none else
  if (s.qualifySome || (!s.windowEmpty)) then none else
  if from_.isEmpty then none else
  fromTables from_

/-- The table check of `encode` on the two sides' tables: true when it lets
    the pair through. -/
def sameTables (lt rt : List String) : Bool :=
  if (lt != rt) then false else true

end RustExternal
