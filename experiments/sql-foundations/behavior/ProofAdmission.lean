import OrderedEvidence
import RewriteEvidence

/- Admission for automatic rewrites, after structural discharge and
   recognition of premises in kumosql-prover/src/admission.rs. -/
namespace ProofAdmission

inductive Outcome where
  | unconditional | scoped | conditional | witness | unresolved
  deriving DecidableEq

inductive Premise where
  | input | proved | scope | fact | external
  deriving DecidableEq

structure Policy where
  facts : Bool
  errors : Bool

structure Assessment where
  outcome : Outcome
  names : Bool
  orderIgnored : Bool
  deterministic : Bool
  givenFacts : Bool
  missing : Nat
  premises : List Premise

def allowed (p : Policy) : Premise → Bool
  | .input | .proved => true
  | .scope => p.errors
  | .fact => p.facts
  | .external => false

def permits (p : Policy) (a : Assessment) : Bool :=
  match a.outcome with
  | .witness | .unresolved => false
  | _ => a.missing == 0 && (a.deterministic || (p.facts && a.givenFacts)) &&
      a.names && !a.orderIgnored && a.premises.all (allowed p)

theorem criteria (p : Policy) (a : Assessment) :
    permits p a = true ↔
    a.outcome ≠ .witness ∧ a.outcome ≠ .unresolved ∧ a.missing = 0 ∧
    (a.deterministic = true ∨ (p.facts = true ∧ a.givenFacts = true)) ∧
    a.names = true ∧ a.orderIgnored = false ∧
    ∀ q ∈ a.premises, allowed p q = true := by
  cases h : a.outcome <;> simp [permits, h, and_assoc]

theorem refused {a : Assessment} (p : Policy)
    (h : a.missing ≠ 0 ∨ .external ∈ a.premises ∨ a.orderIgnored = true) :
    permits p a = false := by
  rw [← Bool.not_eq_true, criteria]
  unfold allowed
  grind

theorem strict {a : Assessment} (h : permits ⟨false, false⟩ a = true) :
    a.deterministic = true ∧ ∀ q ∈ a.premises, q = .input ∨ q = .proved := by
  rw [criteria] at h
  constructor
  · simpa using h.2.2.2.1
  · intro q hq
    have ok := h.2.2.2.2.2.2 q hq
    cases q <;> simp [allowed] at *

-- Bare labels and independently supplied admissions (Verification::trusted).
def trusted (status : RewriteEvidence.Status) (decision : Bool) : Bool :=
  decision && RewriteEvidence.trusted status

def bare (status : RewriteEvidence.Status) : Bool :=
  trusted status (status == .unchanged)

theorem decision_required (status : RewriteEvidence.Status) (decision : Bool) :
    trusted status decision = true ↔
      decision = true ∧ (status = .unchanged ∨ status = .proven) := by
  simp [trusted, RewriteEvidence.trusted_iff]

theorem bare_iff (status : RewriteEvidence.Status) :
    bare status = true ↔ status = .unchanged := by
  cases status <;> decide

def verified (p : Policy) (statements : List Assessment)
    (success independent : Bool) (planner : RewriteEvidence.Plan) :=
  RewriteEvidence.verify false success independent (statements.all (permits p)) planner

theorem every_statement {p : Policy} {statements : List Assessment}
    {success independent : Bool} {planner : RewriteEvidence.Plan}
    (ok : RewriteEvidence.trusted (verified p statements success independent planner) = true)
    (a : Assessment) (ha : a ∈ statements) : permits p a = true := by
  exact List.all_eq_true.mp ((RewriteEvidence.changed ..).mp ok).2.2.1 a ha

-- For this isolated flip the policy can never supply a missing fact.
-- It can authorize a fact the caller has already declared.
open OrderedSQL

def flip (p : Policy) (op : Op) (l r : Source) : Bool :=
  canFlip op l r && (p.facts || !((used op l r).1 || (used op l r).2))

theorem authorized {p : Policy} {op : Op} {l r : Source} (h : flip p op l r = true) :
    Valid op (retain l p.facts) (retain r p.facts) := by
  simp only [flip, Bool.and_eq_true, Bool.or_eq_true] at h
  apply (disclosed h.1 _ _).mpr
  grind

#print axioms criteria
#print axioms refused
#print axioms strict
#print axioms decision_required
#print axioms bare_iff
#print axioms every_statement
#print axioms authorized
end ProofAdmission
