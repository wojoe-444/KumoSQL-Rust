import GroupUnique
import GuardedFilter

/-!
# Typed replay of two synthetic v1 certificates (#171, lane B)

`check inputs claim` is a pure checker, not a wire decoder. Lane A must construct
`Inputs` independently of `Certificate`: validate the two SQL texts (including
v1 input limits), resolve names and direct scan ordinals against the same catalog,
lower exactly the shapes below, and recompute all three lowercase SHA-256 strings
from the SQL bytes and compact, table-sorted referenced layouts in column order.
Never fill a missing field from the other side. Reject unknown/duplicate fields,
unknown tags, out-of-range numbers and unsupported syntax rather than truncating,
wrapping, dropping predicates, or guessing a constructor. In particular the step
ordinals are scan-local and `derived` indexes the zero-based ordered step list.

This proves neither decoding, hashing, binding to raw bytes, nor correspondence
with Rust or GoogleSQL. It assumes successful evaluation on a common snapshot,
ordinary nullable INT64 equality and comparison, and one group per key. It makes
no claim about failures, observable order or permission to substitute queries.
-/

namespace JoinTrial.Replay

inductive Premise where
  | before | after | schema | comparison
  | derived (id : Nat)
  | assumption (id : Nat)
  | observation (id : Nat)
  | candidateCondition (id : Nat)
  deriving DecidableEq

inductive Rule where
  | int64GreaterImplies (column : Nat)
  | removeWeakerConjunct
  | groupedInt64Unique (rightColumn : Nat)
  | atMostOneMatch (leftColumn : Nat)
  | removeUnusedLeftJoin
  deriving DecidableEq

structure Step where
  rule : Rule
  version : Nat
  premises : List Premise
  deriving DecidableEq

structure Digests where
  beforeSha256 : String
  afterSha256 : String
  schemaSha256 : String
  deriving DecidableEq

structure Certificate where
  formatVersion : Nat
  digests : Digests
  compareNames : Bool
  ignoreRowOrder : Bool
  steps : List Step

/-- A direct column `> literal`, without any coercion. Keep the unwrapped
integer so even a malformed typed input cannot silently overflow. -/
structure Test where
  column : Nat
  literal : Int
  deriving DecidableEq

/-- `groupedLeft right probe key` means precisely LEFT JOIN to a derived scan
grouped by `key`, projecting that key alone, ON `probe` = that sole output.
The two filters are respectively a single test and a single ordered AND. -/
inductive Op where
  | scan
  | filter (test : Test)
  | conjunction (first second : Test)
  | groupedLeft (right : String) (probe key : Nat)

/-- Exactly one direct output of the retained scan; no RHS or computed output. -/
structure Query where
  source : String
  projection : Nat
  outputName : String
  op : Op

abbrev Schema := List (String × List (String × String))

structure Inputs where
  before : Query
  after : Query
  schema : Schema
  digests : Digests
  compareNames : Bool
  ignoreRowOrder : Bool
  extendedSyntax : Bool
  sameTieBreaking : Bool

private def lowerAscii (name : String) : Bool :=
  !name.isEmpty && name.toList.all fun ch => ch.toNat < 128 && ch.toLower == ch

private def validSchema (schema : Schema) : Bool :=
  decide (schema.map Prod.fst).Nodup && schema.all fun (table, columns) =>
    lowerAscii table && !columns.isEmpty && decide (columns.map Prod.fst).Nodup &&
      columns.all fun (name, _) => lowerAscii name

private def int64Column (schema : Schema) (table : String) (ordinal : Nat) : Bool :=
  match (schema.lookup table).bind (fun columns => columns[ordinal]?) with
  | some (_, "INT64") => true
  | _ => false

private def int64Literal (value : Int) : Bool :=
  decide (-9223372036854775808 ≤ value ∧ value ≤ 9223372036854775807)

private def validDigest (digest : String) : Bool :=
  digest.length == 64 && digest.toList.all fun ch => ch.isDigit || ('a' ≤ ch && ch ≤ 'f')

def bound (inputs : Inputs) (claim : Certificate) : Bool :=
  let hashes := inputs.digests
  validDigest hashes.beforeSha256 && validDigest hashes.afterSha256 &&
    validDigest hashes.schemaSha256 && validSchema inputs.schema &&
    inputs.ignoreRowOrder && !inputs.extendedSyntax && !inputs.sameTieBreaking &&
    decide (claim.formatVersion = 1 ∧ claim.digests = hashes ∧
      claim.compareNames = inputs.compareNames ∧ claim.ignoreRowOrder = inputs.ignoreRowOrder)

/-- Exact lists check both the evidence class and every edge, including the
absence of additional, disconnected, forward, or circular supports. -/
def checkSteps (schema : Schema) (source : String) (before after : Op)
    (steps : List Step) : Bool :=
  match before, after with
  | .conjunction first second, .filter kept =>
    int64Column schema source first.column && int64Literal first.literal &&
      int64Literal second.literal &&
      decide (first.column = second.column ∧ second.literal < first.literal ∧ kept = first ∧
        steps = [⟨.int64GreaterImplies first.column, 1, [.before, .schema]⟩,
                 ⟨.removeWeakerConjunct, 1, [.before, .after, .schema, .comparison, .derived 0]⟩])
  | .groupedLeft right probe key, .scan =>
    int64Column schema source probe && int64Column schema right key &&
      decide (steps = [⟨.groupedInt64Unique key, 1, [.before, .schema]⟩,
                       ⟨.atMostOneMatch probe, 1, [.before, .schema, .derived 0]⟩,
                       ⟨.removeUnusedLeftJoin, 1, [.before, .after, .schema, .comparison, .derived 1]⟩])
  | _, _ => false

def check (inputs : Inputs) (claim : Certificate) : Bool :=
  let src := inputs.before
  let dst := inputs.after
  bound inputs claim && int64Column inputs.schema src.source src.projection &&
    decide (src.source = dst.source ∧ src.projection = dst.projection ∧
      (inputs.compareNames = true → src.outputName = dst.outputName)) &&
    checkSteps inputs.schema src.source src.op dst.op claim.steps

/-! ### Semantics of the typed fragment

Rows are total environments for nullable INT64 slots. Only checked slots are
observed. Each occurrence carries its own payload, even at repeated or NULL keys.
Signed values are compared as integers for filters; joins use their bit pattern
as an equality-only natural key. `Parent.active` is never inspected here.
-/

abbrev Row := Nat → Option Int64
abbrev Database := String → List Row

def joinKey (value : Int64) : Nat := value.toUInt64.toNat

theorem joinKey_eq {left right : Int64} : joinKey left = joinKey right ↔ left = right := by
  cases left
  cases right
  simp [joinKey, UInt64.toNat_inj]

def groupedRows (rows : List Row) (probe : Nat) (parents : List Parent) : List Row :=
  rows.flatMap fun row =>
    (leftRows ((row probe).map joinKey) (GroupUnique.group parents)).map fun _ => row

/-- Apply grouping's match bound per occurrence, then restore that occurrence's
whole payload, not a lookup by key (which could conflate different rows). -/
theorem groupedRows_eq (rows : List Row) (probe : Nat) (parents : List Parent) :
    groupedRows rows probe parents = rows := by
  induction rows with
  | nil => rfl
  | cons row rest ih =>
    let key := (row probe).map joinKey
    have single := GroupUnique.unusedLeftAfterGroup [key] parents
    have payload := congrArg (List.map fun _ : Key => row) single
    simp only [childOnly, leftJoin, List.flatMap_singleton, List.map_map,
      Function.comp_def, List.map_cons, List.map_nil] at payload
    unfold groupedRows at ih ⊢
    rw [List.flatMap_cons, ih, payload]
    rfl

def testPasses (test : Test) (row : Row) : Bool :=
  GuardedFilter.passes test.literal ((row test.column).map Int64.toInt)

def evalRows (db : Database) (source : String) : Op → List Row
  | .scan => db source
  | .filter test => (db source).filter (testPasses test)
  | .conjunction first second =>
    (db source).filter fun row => testPasses first row && testPasses second row
  | .groupedLeft right probe key =>
    groupedRows (db source) probe ((db right).map fun row => ⟨(row key).map joinKey, true⟩)

theorem checkSteps_sound {schema : Schema} {source : String} {before after : Op}
    {steps : List Step} (accepted : checkSteps schema source before after steps = true)
    (db : Database) : evalRows db source before = evalRows db source after := by
  cases before <;> cases after <;> simp only [checkSteps, Bool.and_eq_true,
    decide_eq_true_eq, Bool.false_eq_true] at accepted
  · rename_i first second kept
    obtain ⟨_, same, strict, retained, _⟩ := accepted
    simp only [retained, evalRows, testPasses, ← same]
    exact GuardedFilter.removeWeakerConjunct (fun row : Row => (row first.column).map Int64.toInt)
      (db source) (Int.le_of_lt strict)
  · exact groupedRows_eq _ _ _

/-- Output name (when requested) and the full single-column bag, NULLs included. -/
def observe (db : Database) (compareNames : Bool) (query : Query) :
    Option String × List (Option Int64) :=
  (if compareNames then some query.outputName else none,
    (evalRows db query.source query.op).map fun row => row query.projection)

/-- List equality under the model's enumeration implies bag equality. This is
stronger than equality of counts or keys; no order guarantee is required of SQL. -/
theorem check_sound {inputs : Inputs} {claim : Certificate} (accepted : check inputs claim = true)
    (db : Database) : observe db inputs.compareNames inputs.before =
      observe db inputs.compareNames inputs.after := by
  simp only [check, Bool.and_eq_true, decide_eq_true_eq] at accepted
  obtain ⟨⟨_, source, projection, names⟩, steps⟩ := accepted
  unfold observe
  rw [← source, ← projection, checkSteps_sound steps db]
  cases flag : inputs.compareNames with
  | false => rfl
  | true => rw [names flag]

#print axioms joinKey_eq
#print axioms groupedRows_eq
#print axioms checkSteps_sound
#print axioms check_sound

end JoinTrial.Replay
