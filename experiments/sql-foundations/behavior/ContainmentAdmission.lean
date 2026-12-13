import RustContainment
import AdmissionClassification
import ContainmentRules

/- The production mode guard has an exact interpretation on row counts.
   Successful proofs and valid refutations transfer in opposite directions. -/
namespace Directional
open Containment RustAdmission ProofAdmission

theorem covers_iff (proved needed : Mode) :
    covers proved needed = true ↔
      ∀ a b, seen proved a ≤ seen proved b → seen needed a ≤ seen needed b := by
  cases proved <;> cases needed <;> simp [covers, seen]
  · omega
  · exact ⟨2, 1, by decide, by decide⟩

theorem witness_iff (proved needed : Mode) :
    witnessApplies proved needed = true ↔
      ∀ a b, seen proved b < seen proved a → seen needed b < seen needed a := by
  have flip : witnessApplies proved needed = covers needed proved := by
    cases proved <;> cases needed <;> decide
  rw [flip, covers_iff]
  constructor
  · intro h a b refuted
    exact Nat.lt_of_not_ge fun included => Nat.not_lt_of_ge (h a b included) refuted
  · intro h a b included
    exact Nat.le_of_not_lt fun refuted => Nat.not_lt_of_ge included (h a b refuted)

theorem witness_sound {proved needed : Mode} (ok : witnessApplies proved needed = true)
    {K : Type} [DecidableEq K] {x y : List K} (counter : excess proved x y = true) :
    ¬ Within needed x y := by
  intro sub
  have h := (witness_iff ..).mp ok
  suffices Within proved x y by
    have eq := (no_excess ..).mpr this
    simp [counter] at eq
  exact fun k => Nat.le_of_not_lt fun lt => Nat.not_lt_of_ge (sub k) (h _ _ lt)

theorem no_identity (pair : Option Shape) : (signals pair).sameQuery = false := by
  cases pair <;> rfl

theorem assessment_scope (reg : Registry) (note : String) (pair : Option Shape) (r : Report) :
    let a := assess reg note pair r
    a.names = false ∧ a.types = false ∧ a.mode = r.mode ∧
    a.outcome = match r.status with
      | .refuted => .witness
      | .unknown => .unresolved
      | .contained =>
        if a.premises.any (fun c => c.discharge == .external) then .conditional else .scoped := by
  exact ⟨rfl,rfl,rfl,rfl⟩

theorem authorization_iff (a : Directional.Assessment) (p : Request) :
    authorize a p = true ↔
    a.outcome ≠ .witness ∧ a.outcome ≠ .unresolved ∧ covers a.mode p.mode = true ∧
    ((a.names = true ∧ a.types = true) ∨ p.position = true) ∧
    (a.deterministic = true ∨ (p.admission.facts = true ∧ a.givenFacts = true)) ∧
    ∀ c ∈ a.premises, allowed p.admission (category c) = true := by
  simp [authorize, collect, loop_agrees, List.filter_eq_nil_iff]

def usable (p : Request) (reg : Registry) (note : String) (pair : Option Shape) (r : Report) :=
  authorize (assess reg note pair r) p

theorem usable_iff (p : Request) (reg : Registry) (note : String) (pair : Option Shape)
    (r : Report) :
    usable p reg note pair r = true ↔
      r.status = .contained ∧ covers r.mode p.mode = true ∧ p.position = true ∧
      (pair.any Shape.deterministic = true ∨
        (p.admission.facts = true ∧ pair.any Shape.givenFacts = true)) ∧
      ∀ t ∈ r.assumptions, acceptsText p.admission (signals pair) reg note r.assumptions t = true := by
  unfold usable
  rw [authorization_iff]
  cases h : r.status <;> simp [assess, h, premises_iff]
  split <;> simp

theorem no_pair (p : Request) (reg : Registry) (note : String) (r : Report) :
    usable p reg note none r = false := by
  simp [← Bool.not_eq_true, usable_iff]

theorem facts_required {p : Request} {reg : Registry} {note : String}
    {pair : Option Shape} {r : Report} (ok : usable p reg note pair r = true)
    {t : String} (mem : t ∈ r.assumptions) (key : reg t = some .DeclaredFact)
    (real : t ≠ note) : p.admission.facts = true := by
  have h := (usable_iff ..).mp ok
  exact fact_needs_authority ((premises_iff ..).mpr h.2.2.2.2) mem key real (no_identity _)

#print axioms covers_iff
#print axioms witness_iff
#print axioms witness_sound
#print axioms no_identity
#print axioms assessment_scope
#print axioms authorization_iff
#print axioms usable_iff
#print axioms facts_required
end Directional
