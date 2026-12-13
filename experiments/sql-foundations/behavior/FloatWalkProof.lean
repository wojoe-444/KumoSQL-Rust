import RustFloatWalk

namespace FloatWalk
open FloatGuard RustAdmission ProofAdmission

/-- Direct obligations at a node and the immediate children whose
    obligations must also hold. In particular, a pipe CALL introduces
    unknown output even if the argument list is empty. -/
def shape : Node → List Event × List Node
  | .query cs body ord count off pipes => ([], cs ++ body ++ ord ++ count ++ off ++ pipes)
  | .setOp l r => ([], l ++ r)
  | .select proj src w g h q win => ([], proj ++ src ++ w ++ g ++ h ++ q ++ win)
  | .star q repl => ([], q ++ repl)
  | .order v c | .patternOrder v c => ([], v ++ c)
  | .window p o lo hi => ([], p ++ o ++ lo ++ hi)
  | .fromItem t joins => ([], t ++ joins)
  | .join t onExpr => ([], t ++ onExpr)
  | .table time size => ([.table], time ++ size)
  | .derived q size => ([.derived], q ++ size)
  | .nestedJoin ts => ([.join], ts)
  | .otherFactor xs | .pipeCall xs => ([.otherFactor], xs)
  | .unpivot ks => ([], ks)
  | .patternSpec p o m d opts => ([], p ++ o ++ m ++ d ++ opts)
  | .call name a h o l w => ([.call name], a ++ h ++ o ++ l ++ w)
  | .binary div l r => ([if div then .division else .otherBinary], l ++ r)
  | .caseArm c v => ([], c ++ v)
  | .cast t v fmt zone => ([.cast t], v ++ fmt ++ zone)
  | .expr e xs => ([e], xs)
  | .group xs => ([], xs)

inductive Reaches (e : Event) : Node → Prop where
  | here {n} : e ∈ (shape n).1 → Reaches e n
  | descend {n child} : child ∈ (shape n).2 → Reaches e child → Reaches e n

theorem walk_step (n : Node) :
    walk n = (shape n).1 ++ (shape n).2.flatMap walk := by
  cases n <;> simp only [shape, walk, List.flatMap_append, List.cons_append, List.nil_append]

theorem visited {n : Node} {e : Event} (h : Reaches e n) : e ∈ walk n := by
  induction h with
  | here direct => rw [walk_step]; exact List.mem_append_left _ direct
  | descend mem _ ih =>
    rw [walk_step]
    exact List.mem_append_right _ (List.mem_flatMap.mpr ⟨_, mem, ih⟩)

theorem child_smaller {n child : Node} (h : child ∈ (shape n).2) :
    sizeOf child < sizeOf n := by
  cases n <;> simp only [shape, List.mem_append] at h <;> simp
  all_goals
    repeat' apply Or.elim h <;> clear h <;> intro h
  all_goals have := List.sizeOf_lt_of_mem h; omega

theorem reached {n : Node} {e : Event} (mem : e ∈ walk n) : Reaches e n := by
  rw [walk_step] at mem
  rcases List.mem_append.mp mem with h | h
  · exact .here h
  obtain ⟨child, h, sub⟩ := List.mem_flatMap.mp h
  exact .descend h (reached sub)
termination_by sizeOf n
decreasing_by exact child_smaller h

inductive UnsafePath (n : Node) : Prop where
  | typed {e t} : Reaches e n → annotation e = some t → Risky t → UnsafePath n
  | call {name} : Reaches (.call name) n → name ∉ reviewedCalls → UnsafePath n
  | direct {e} : Reaches e n → e ∈ [.floating, .parameter, .division, .otherFactor] → UnsafePath n

abbrev Tables := List (Option (List (Option String)))

def trace (ts : Tables) (n : Node) : Trace := ⟨ts, walk n⟩

theorem hazard {ts : Tables} {n : Node} (bad : UnsafePath n) : Hazard (trace ts n) := by
  cases bad with
  | typed h a b => exact .typed (visited h) a b
  | call h b => exact .call (visited h) b
  | direct h b => exact .direct (visited h) b

theorem clear_paths {schema : Bool} {ts : Tables} {n : Node}
    (ok : clear schema (trace ts n) = true) : ¬ UnsafePath n :=
  fun h => no_hazard ok (hazard h)

theorem either_side {schema : Bool} {lt rt : Tables} {l r : Node}
    (bad : UnsafePath l ∨ UnsafePath r) :
    pairClear schema (trace lt l) (trace rt r) = false :=
  pair_blocked (bad.imp hazard hazard)

/-- The Rust query callback handles CALL and UNPIVOT before walking
    the CTEs or body. The ordinary pipe walk still visits CALL arguments. -/
def early : Node → List Event
  | .pipeCall _ => [.otherFactor]
  | .unpivot keys => keys.flatMap walk
  | _ => []

def ordinary : Node → List Event
  | .pipeCall args => args.flatMap walk
  | .unpivot _ => []
  | p => walk p

theorem pipe_split (p : Node) : walk p = early p ++ ordinary p := by
  cases p <;> simp [early, ordinary, walk]

theorem pipe_callbacks (ps : List Node) (pass : Event → Bool) :
    (ps.flatMap walk).all pass =
      ((ps.flatMap early).all pass && (ps.flatMap ordinary).all pass) := by
  induction ps with
  | nil => rfl
  | cons p ps ih =>
    simp only [List.flatMap_cons, List.all_append, pipe_split p, ih]
    ac_rfl

theorem query_callbacks (schema : Bool) (ts : Tables)
    (cs body orders counts offsets pipes : List Node) :
    clear schema (trace ts (.query cs body orders counts offsets pipes)) =
    clear schema ⟨ts, pipes.flatMap early ++
      (cs ++ body ++ orders ++ counts ++ offsets).flatMap walk ++ pipes.flatMap ordinary⟩ := by
  simp only [clear, trace, walk, List.flatMap_append, List.all_append, pipe_callbacks pipes]
  ac_rfl

theorem clear_iff (schema : Bool) (ts : Tables) (n : Node) :
    clear schema (trace ts n) = true ↔
    schema = true ∧ (∀ table ∈ ts, tableOk table = true) ∧
      (∀ e, Reaches e n → passes e = true) := by
  simp only [clear, trace, Bool.and_eq_true_iff, List.all_eq_true, and_assoc]
  exact and_congr_right fun _ => and_congr_right fun _ =>
    ⟨fun ok e h => ok e (visited h), fun ok e h => ok e (reached h)⟩

theorem projection_refused {schema : Bool} {lt rt : Tables} {l r : Node}
    {p : Policy} {a : Input} {reg : Registry} {base out : List String}
    {note nan : String} {cannotFail : Bool}
    {slots : List PredicateVerdict.Slot} {s : PredicateVerdict.Slot}
    (ok : PredicateVerdict.verdict base nan slots = some out) (mem : s ∈ slots)
    (kind : s.kind = .projection) (diff : s.identical = false)
    (bad : UnsafePath l ∨ UnsafePath r) (known : reg nan = some .NoNan) :
    admitUse p { a with
      premises := classify ⟨false,cannotFail,pairClear schema (trace lt l) (trace rt r)⟩
        reg note out } = false :=
  projection_blocked ok mem kind diff (bad.imp hazard hazard) known

theorem direction_refused {schema : Bool} {lt rt : Tables} {l r : Node}
    {p : Directional.Request} {reg : Registry} {report : Directional.Report}
    {note nan : String} {s : Directional.Shape}
    (bad : UnsafePath l ∨ UnsafePath r) (mem : nan ∈ report.assumptions)
    (known : reg nan = some .NoNan) :
    Directional.usable p reg note
      (some {s with noFloat := pairClear schema (trace lt l) (trace rt r)}) report = false :=
  containment_refused (bad.imp hazard hazard) mem known

#print axioms walk_step
#print axioms visited
#print axioms child_smaller
#print axioms reached
#print axioms hazard
#print axioms clear_paths
#print axioms either_side
#print axioms pipe_split
#print axioms pipe_callbacks
#print axioms query_callbacks
#print axioms clear_iff
#print axioms projection_refused
#print axioms direction_refused
end FloatWalk
