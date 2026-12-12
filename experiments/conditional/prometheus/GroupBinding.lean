import GroupRows

namespace Prometheus.GroupRows

structure Claim where
  versions : List Nat
  options : List Bool
  direction : String
  columns : List Nat
  names : List String
  hashes : List String
  deriving DecidableEq

def expected (smoke : Bool) : Claim :=
  let index := if smoke then 1 else 0
  let name := "1e38d67dbe8f47d244e0ba9ff270b34e68b87c5bb5eac86ceb6447f6b4a0c40c"
  ⟨[1, 1, 1], [true, true], if smoke then "GroupByToDistinct" else "DistinctToGroupBy",
   [index, index, index], [name, name], if smoke then
    ["842d611979aa4e7894b936fe754ea0c62df025a8b39093df0445a0ab64122fdd",
     "1856a7dbf2122c5486a4dc2cb8085dc6969acf144a9fb0e3b009e5481d1c3832",
     "1e033b99dd543cad0989a863dc3c4e11f494e4ef57fcb232489ad87c2d67590c",
     "1c168adb00d208e42f93314529f1fa9c0427eb63233ceda95a5db52b7012a719"] else
    ["be4b5d313f7526acd50fbc37890948cbd498bfa90b7969454db54736b892933e",
     "d576985d5796913cf1b958fdbc87541d709b857ef853600030e6889609f2a2fb",
     "43c48533768530a83d9898f8d456d766f397012f58b2d7abbfa8b9f4f524ee1a",
     "7458f44cdbf1d509ad510234ebaad17868f7fc4c579284129d0a089c1d972ae7"]⟩

def ColumnLaw (claim : Claim) : Prop :=
  match claim.direction, claim.columns with
  | "GroupByToDistinct", [groupCol, before, after] =>
    ∀ input key, (grouped groupCol before input).count key = distinctAt after input key
  | "DistinctToGroupBy", [groupCol, before, after] =>
    ∀ input key, distinctAt before input key = (grouped groupCol after input).count key
  | _, _ => False

def Verified (smoke : Bool) (claim : Claim) : Prop :=
  claim = expected smoke ∧ ColumnLaw claim

theorem replay (smoke : Bool) (claim : Claim) (bound : claim = expected smoke) :
    Verified smoke claim := by
  refine ⟨bound, ?_⟩
  subst claim
  cases smoke
  · exact fun input key => (aligned 0 input key).symm
  · exact aligned 1

theorem verified_iff (smoke : Bool) (claim : Claim) :
    Verified smoke claim ↔ claim = expected smoke :=
  ⟨fun verified => verified.1, replay smoke claim⟩

structure RunIdentity where
  origin : String
  fixture : String
  mode : String
  status : String
  layout : String
  deriving DecidableEq

def pinnedRun (smoke projectMode : Bool) : RunIdentity :=
  let layout := match smoke, projectMode with
    | true, false => "1e033b99dd543cad0989a863dc3c4e11f494e4ef57fcb232489ad87c2d67590c"
    | true, true => "b6a5468f7a50d2480cc8bcfeb8c82edadf02a24b0f0284136d299990c2de3a7d"
    | false, false => "43c48533768530a83d9898f8d456d766f397012f58b2d7abbfa8b9f4f524ee1a"
    | false, true => "3be122b7c12ca9900d25412fab99b2408b87eee1071a82d26d964252ce8fad35"
  ⟨if smoke then "smoke" else "corpus",
   if smoke then "smoke_group_by_equals_distinct" else "dedup-distinct-vs-group-by",
   if projectMode then "project" else "schema", "proven", layout⟩

def RunVerified (smoke projectMode : Bool) (run : RunIdentity) (claim : Claim) : Prop :=
  run = pinnedRun smoke projectMode ∧ Verified smoke claim

theorem run_iff (smoke projectMode : Bool) (run : RunIdentity) (claim : Claim) :
    RunVerified smoke projectMode run claim ↔
      run = pinnedRun smoke projectMode ∧ claim = expected smoke := by
  rw [RunVerified, verified_iff]

theorem unique_request {smoke otherSmoke projectMode otherMode : Bool}
    {run : RunIdentity} {claim otherClaim : Claim}
    (left : RunVerified smoke projectMode run claim)
    (right : RunVerified otherSmoke otherMode run otherClaim) :
    smoke = otherSmoke ∧ projectMode = otherMode := by
  have equal := left.1.symm.trans right.1
  have injective : ∀ fixture mode otherFixture otherProject : Bool,
      pinnedRun fixture mode = pinnedRun otherFixture otherProject →
        fixture = otherFixture ∧ mode = otherProject := by
    decide
  exact injective _ _ _ _ equal

abbrev Layout := List (String × List (String × Option String))

structure Inputs where
  before : String
  after : String
  layout : Layout
  deriving DecidableEq

def sourceName (smoke : Bool) := if smoke then "orders" else "shop.orders"

def pinnedInputs (smoke projectMode : Bool) : Inputs :=
  let source := sourceName smoke
  let group := "SELECT customer_id FROM " ++ source ++ " GROUP BY customer_id"
  let distinct := "SELECT DISTINCT customer_id FROM " ++ source
  let key := ("customer_id", some "INT64")
  let columns := if smoke then [("order_id", some "INT64"), key, ("amount", some "INT64"),
    ("status", some "STRING"), ("created", some "DATE")] else [key]
  let views : Layout := if projectMode then [("four_mode_case_left", [("customer_id", none)]),
    ("four_mode_case_right", [("customer_id", none)])] else []
  ⟨if smoke then group else distinct, if smoke then distinct else group,
    views ++ [(source, columns)]⟩

def resolves (smoke : Bool) (inputs : Inputs) (claim : Claim) : Bool :=
  match inputs.layout.lookup (sourceName smoke), claim.columns with
  | some columns, [groupCol, before, after] =>
    [groupCol, before, after].all fun index => columns[index]? == some ("customer_id", some "INT64")
  | _, _ => false

def InputVerified (smoke projectMode : Bool) (inputs : Inputs) (run : RunIdentity)
    (claim : Claim) : Prop :=
  inputs = pinnedInputs smoke projectMode ∧ resolves smoke inputs claim = true ∧
    RunVerified smoke projectMode run claim

theorem input_iff (smoke projectMode : Bool) (inputs : Inputs) (run : RunIdentity)
    (claim : Claim) :
    InputVerified smoke projectMode inputs run claim ↔
      inputs = pinnedInputs smoke projectMode ∧ run = pinnedRun smoke projectMode ∧
      claim = expected smoke := by
  rw [InputVerified, run_iff]
  constructor
  · exact fun verified => ⟨verified.1, verified.2.2⟩
  · rintro ⟨rfl, rfl, rfl⟩
    refine ⟨rfl, ?_, rfl, rfl⟩
    cases smoke <;> cases projectMode <;> decide

structure Recording where
  smoke : Bool
  projectMode : Bool
  inputs : Inputs
  run : RunIdentity
  claim : Claim
  deriving DecidableEq

def pinnedRecording (smoke projectMode : Bool) : Recording :=
  ⟨smoke, projectMode, pinnedInputs smoke projectMode, pinnedRun smoke projectMode, expected smoke⟩

def pinnedBatch := [pinnedRecording true false, pinnedRecording true true,
  pinnedRecording false false, pinnedRecording false true]

def BatchVerified (batch : List Recording) := batch.Perm pinnedBatch ∧
  ∀ row ∈ batch, InputVerified row.smoke row.projectMode row.inputs row.run row.claim

theorem batch_iff (batch : List Recording) : BatchVerified batch ↔ batch.Perm pinnedBatch := by
  refine ⟨And.left, fun complete => ⟨complete, ?_⟩⟩
  intro row inside
  have member := complete.mem_iff.mp inside
  simp only [pinnedBatch, List.mem_cons, List.not_mem_nil, or_false] at member
  rcases member with rfl | rfl | rfl | rfl <;> exact (input_iff ..).mpr ⟨rfl, rfl, rfl⟩

#print axioms batch_iff
#print axioms input_iff
#print axioms unique_request
#print axioms run_iff
#print axioms verified_iff
#print axioms replay
end Prometheus.GroupRows
