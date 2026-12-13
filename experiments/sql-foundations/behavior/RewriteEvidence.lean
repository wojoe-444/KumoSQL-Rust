/- The status policy in kumosql-rewrite/src/rewrite.rs. A proof result,
   completion of a rule and the outcome of a planner check are separate. -/
namespace RewriteEvidence

inductive Status where
  | unchanged | proven | plannerChecked | unproven | failed
  deriving DecidableEq

inductive Plan where
  | absent | passed | failed | notRun | other
  deriving DecidableEq

def trusted : Status → Bool
  | .unchanged | .proven => true
  | _ => false

def compatible : Plan → Bool
  | .absent | .passed | .notRun => true
  | _ => false

/-- independent is true if the extra check passed or was not required. -/
def verify (same success independent proof : Bool) (planner : Plan) : Status :=
  if !success then .failed
  else if same then
    if planner == .failed then .unproven else .unchanged
  else if independent && proof && compatible planner then .proven
  else if planner == .passed then .plannerChecked
  else .unproven

theorem trusted_iff (s : Status) :
    trusted s = true ↔ s = .unchanged ∨ s = .proven := by
  cases s <;> decide

theorem failed_iff (same success independent proof : Bool) (p : Plan) :
    verify same success independent proof p = .failed ↔ success = false := by
  unfold verify
  split <;> simp_all
  split <;> split <;> simp_all
  split <;> simp

theorem changed (success independent proof : Bool) (p : Plan) :
    trusted (verify false success independent proof p) = true ↔
    success = true ∧ independent = true ∧ proof = true ∧ compatible p = true := by
  cases success <;> cases independent <;> cases proof <;> cases p <;> decide

theorem identical (success independent proof : Bool) (p : Plan) :
    trusted (verify true success independent proof p) = true ↔
    success = true ∧ p ≠ .failed := by
  cases success <;> cases p <;> simp [verify,trusted]

theorem planner_only (independent proof : Bool) :
    verify false true independent proof .passed = .plannerChecked ↔
      independent = false ∨ proof = false := by
  cases independent <;> cases proof <;> decide

theorem veto (same success independent proof : Bool) :
    trusted (verify same success independent proof .failed) = false := by
  cases success <;> cases same <;> simp [verify,compatible,trusted]

/-- Replacement of the end-to-end planner record on an existing result. -/
def attach (s : Status) (p : Plan) : Status :=
  if s == .failed then s
  else if p == .failed then .unproven
  else if p == .passed && s == .unproven then .plannerChecked
  else s

theorem attach_trust (s : Status) (p : Plan) :
    trusted (attach s p) = true ↔ trusted s = true ∧ p ≠ .failed := by
  cases s <;> cases p <;> decide

theorem no_promotion (s : Status) (ps : List Plan) :
    trusted (ps.foldl attach s) = true ↔ trusted s = true ∧ .failed ∉ ps := by
  induction ps generalizing s with
  | nil => simp
  | cons p ps ih =>
    simp only [List.foldl_cons,ih,attach_trust,List.mem_cons]
    grind

#print axioms changed
#print axioms no_promotion
end RewriteEvidence
