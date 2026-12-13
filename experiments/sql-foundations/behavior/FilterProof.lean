import FilterStages
import ContainmentAdmission

namespace FilterRule
open Containment

def UsesFacts (e : Evidence) : Prop :=
  e.identical = false ∧ e.sameFree = false ∧
    (e.sameFacts = true ∨ e.impliesFree = false)

/-- This includes equivalent ON or inner filters that rely on facts.
    They can contribute evidence even when a different slot narrows. -/
theorem step_discloses {l r : Root} {root : Bool} {s : Slot} {out : Result}
    (ok : step l r root s = some out) (uses : UsesFacts s.evidence) :
    out.used = s.evidence.labels := by
  obtain ⟨hi,hf,rest⟩ := uses
  simp [step,hi,hf] at ok
  split at ok <;> simp_all <;> grind

def blocked (l r : Root) : Kind → Bool
  | .whereSlot => (groups l || groups r) || (windows l || windows r)
  | .having => windows l || windows r
  | .qualify => false
  | .on | .projection => true

theorem step_safe {l r : Root} {root : Bool} {s : Slot} {out : Result}
    (ok : step l r root s = some out) (strict : out.narrowed = true) :
    root = true ∧ blocked l r s.kind = false := by
  simp only [step] at ok
  split at ok
  · cases ok; contradiction
  split at ok
  · cases ok; contradiction
  split at ok
  · contradiction
  next ready =>
    simp [monotone_iff] at ready
    rcases ready with ⟨h,(⟨k,g,w⟩ | ⟨k,w⟩ | k)⟩ <;>
      simp_all [blocked]

theorem slot_result {l r : Root} {slots : List Slot} {out : Result} {s : Slot}
    {prior : Nat} (ok : loop l r prior slots = some out) (mem : s ∈ slots) :
    ∃ root a, step l r root s = some a ∧ ∀ t ∈ a.used, t ∈ out.used := by
  induction slots generalizing prior out with
  | nil => contradiction
  | cons head tail ih =>
    simp only [loop, Option.bind_eq_bind, Option.bind_eq_some_iff, pure, Option.some.injEq] at ok
    obtain ⟨a,ha,b,hb,rfl⟩ := ok
    rcases List.mem_cons.mp mem with rfl | later
    · exact ⟨_,a,ha,fun _ h => List.mem_append_left _ h⟩
    · obtain ⟨rt,c,hc,sub⟩ := ih hb later
      exact ⟨rt,c,hc,fun t h => List.mem_append_right _ (sub t h)⟩

theorem collected {l r : Root} {slots : List Slot} {used : List String}
    (ok : collect l r slots = some used) :
    ∃ n, loop l r n slots = some ⟨true,used⟩ := by
  simp only [collect] at ok
  split at ok
  · contradiction
  split at ok
  · contradiction
  simp only [Option.bind_eq_bind, Option.bind_eq_some_iff] at ok
  obtain ⟨⟨strict,labels⟩,h,e⟩ := ok
  cases strict <;> simp at e
  subst labels
  exact ⟨_,h⟩

theorem fact_required {l r : Root} {slots : List Slot} {used : List String}
    {s : Slot} {p : Directional.Request} {reg : RustAdmission.Registry}
    {note t : String} {pair : Option Directional.Shape} {mode : Mode} {other : List String}
    (ok : collect l r slots = some used) (mem : s ∈ slots)
    (uses : UsesFacts s.evidence) (label : t ∈ s.evidence.labels)
    (known : reg t = some .DeclaredFact) (real : t ≠ note)
    (approved : Directional.usable p reg note pair ⟨.contained,mode,other ++ used⟩ = true) :
    p.admission.facts = true := by
  obtain ⟨_,success⟩ := collected ok
  obtain ⟨_,_,ha,sub⟩ := slot_result success mem
  rw [← step_discloses ha uses] at label
  exact Directional.facts_required approved (List.mem_append_right _ (sub t label)) known real

#print axioms step_discloses
#print axioms step_safe
#print axioms slot_result
#print axioms collected
#print axioms fact_required
end FilterRule
