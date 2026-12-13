import RustAdmission

/- Compare translated control flow with the independent admission model.
   No assumption about the origin of an assessment is needed for agreement. -/
namespace RustAdmission
open ProofAdmission

def category (c : Claim) : Premise :=
  match c.discharge with
  | .input => .input
  | .proved => .proved
  | .scope => .scope
  | .external => if c.kind == .DeclaredFact then .fact else .external

def project (a : Input) : Assessment :=
  ⟨a.outcome, a.names, a.orderIgnored, a.deterministic, a.givenFacts, a.missing,
   a.premises.map category⟩

def reliance (p : Policy) (c : Claim) : Bool :=
  match category c with
  | .scope => p.errors
  | .fact => p.facts
  | _ => false

theorem step_agrees (p : Policy) (c : Claim) :
    (action p c == .reject) = !(allowed p (category c)) ∧
    (action p c == .record) = reliance p c := by
  obtain ⟨facts, errors⟩ := p
  obtain ⟨k,d⟩ := c
  by_cases h : k = .DeclaredFact <;>
    cases facts <;> cases errors <;> cases d <;>
    simp [action, category, allowed, reliance, h]

/-- Even with existing refusals, the check appends exactly the unauthorized
    premises. The other vector preserves policy reliance in order, with duplicates. -/
theorem loop_agrees (p : Policy) (xs : List Claim) (s : Log) :
    xs.foldl (fun acc c => push acc c (action p c)) s =
      ⟨s.refusals ++ xs.filter (fun c => !(allowed p (category c))),
       s.relied ++ xs.filter (reliance p)⟩ := by
  induction xs generalizing s with
  | nil => simp
  | cons c cs ih =>
    have h := step_agrees p c
    rw [List.foldl_cons, ih, List.filter_cons, List.filter_cons, ← h.1, ← h.2]
    cases action p c <;> simp [push]

theorem empty_iff (p : Policy) (xs : List Claim) :
    (collect p action xs).refusals.isEmpty = true ↔
      ∀ c ∈ xs, allowed p (category c) = true := by
  simp [collect, loop_agrees, List.filter_eq_nil_iff]

theorem admission_agrees (p : Policy) (a : Input) :
    admitUse p a = permits p (project a) := by
  apply Bool.eq_iff_iff.mpr
  rw [criteria]
  simp [admitUse, project, collect, loop_agrees, List.filter_eq_nil_iff]

theorem trust_agrees (status : RewriteEvidence.Status) (ok : Bool) :
    trusted ok status = ProofAdmission.trusted status ok := by
  cases status <;> cases ok <;> decide

/-- Only applies when the actual admission came from decide on this assessment.
    A caller can also attach a decision of its own. -/
theorem automatic_iff (p : Policy) (a : Input) (status : RewriteEvidence.Status) :
    trusted (admitUse p a) status = true ↔
      (status = .unchanged ∨ status = .proven) ∧
      a.outcome ≠ .witness ∧ a.outcome ≠ .unresolved ∧ a.missing = 0 ∧
      (a.deterministic = true ∨ (p.facts = true ∧ a.givenFacts = true)) ∧
      a.names = true ∧ a.orderIgnored = false ∧
      ∀ c ∈ a.premises, allowed p (category c) = true := by
  rw [trust_agrees, decision_required, admission_agrees, criteria, and_comm]
  simp [project]

/-- In the changed-query model no planner result can stand in for the
    translated admission checks, even for an arbitrary list of statements. -/
theorem changed_iff (p : Policy) (xs : List Input) (success independent : Bool)
    (plan : RewriteEvidence.Plan) :
    trusted (xs.all (admitUse p))
      (RewriteEvidence.verify false success independent (xs.all (admitUse p)) plan) = true ↔
    success = true ∧ independent = true ∧ RewriteEvidence.compatible plan = true ∧
      ∀ a ∈ xs, permits p (project a) = true := by
  rw [trust_agrees, ProofAdmission.trusted, Bool.and_eq_true, RewriteEvidence.changed]
  simp only [List.all_eq_true, admission_agrees]
  grind

#print axioms step_agrees
#print axioms loop_agrees
#print axioms admission_agrees
#print axioms automatic_iff
#print axioms changed_iff
end RustAdmission
