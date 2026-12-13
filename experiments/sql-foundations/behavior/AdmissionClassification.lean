import AdmissionCorrespondence

/- Start with raw premise strings and an arbitrary registry. Structural
   facts, registry construction and the supplied label list are upstream. -/
namespace RustAdmission
open ProofAdmission

def required (s : Signals) : Kind → Discharge
  | .DeclaredType => .input
  | .Unrecognized => .external
  | .SuccessfulResultsScope | .ClosedEvaluation =>
    if s.sameQuery || s.cannotFail then .proved else .scope
  | .NoNan => if s.sameQuery || s.noFloat then .proved else .external
  | _ => if s.sameQuery then .proved else .external

theorem discharge_agrees (s : Signals) (k : Kind) : discharge s k = required s k := by
  cases k <;> cases h : s.sameQuery <;> simp [discharge,required,h]

/-- First occurrence wins. A later duplicate never removes a premise. -/
theorem dedup_mem (e : Entry) (xs acc : List Entry) :
    e ∈ xs.foldl insertFresh acc ↔ e ∈ acc ∨ e ∈ xs := by
  induction xs generalizing acc with
  | nil => simp
  | cons x xs ih =>
    rw [List.foldl_cons, ih]
    simp only [insertFresh, List.mem_cons]
    split <;> grind

theorem dedup_unique (xs acc : List Entry) (h : acc.Nodup) :
    (xs.foldl insertFresh acc).Nodup := by
  induction xs generalizing acc with
  | nil => exact h
  | cons x xs ih =>
    rw [List.foldl_cons]
    apply ih
    unfold insertFresh
    split
    · exact h
    · simp [List.nodup_append, h]
      grind

def usesFact (reg : Registry) (note : String) (labels : List String) :=
  labels.any fun text => reg text == some .DeclaredFact && text != note

theorem fact_detection (s : Signals) (reg : Registry) (note : String) (labels : List String) :
    (collectEntries s reg labels).any (consumesFact note) = usesFact reg note labels := by
  apply Bool.eq_iff_iff.mpr
  simp only [collectEntries, usesFact, List.any_eq_true, dedup_mem, List.not_mem_nil,
    false_or, List.mem_map, consumesFact, Bool.and_eq_true, beq_iff_eq]
  constructor
  · rintro ⟨_,⟨label,mem,rfl⟩,kind,ne⟩
    refine ⟨label,mem,?_,ne⟩
    cases h : reg label <;> simp [lookup,h] at kind ⊢
    exact kind
  · rintro ⟨label,mem,kind,ne⟩
    exact ⟨lookup s reg label,⟨label,mem,rfl⟩,by simp [lookup,kind],ne⟩

/-- A note never reclassifies an unknown string, even if no schema is present. -/
theorem unknown_external (note : String) (used : Bool) (label : String) :
    finish note used ⟨label, .Unrecognized, .external⟩ = ⟨.Unrecognized, .external⟩ := by
  simp [finish]

def authorizedKind (p : Policy) (s : Signals) (isNote used : Bool) : Kind → Bool
  | .Unrecognized => false
  | .DeclaredType => true
  | .DeclaredFact => s.sameQuery || (isNote && !used) || p.facts
  | .SuccessfulResultsScope | .ClosedEvaluation => s.sameQuery || s.cannotFail || p.errors
  | .NoNan => s.sameQuery || s.noFloat
  | _ => s.sameQuery

theorem kind_agrees (p : Policy) (s : Signals) (note text : String) (used : Bool) (k : Kind) :
    allowed p (category (finish note used ⟨text,k,discharge s k⟩)) =
      authorizedKind p s (text == note) used k := by
  rw [discharge_agrees]
  cases k <;> cases hs : s.sameQuery <;>
    simp [required,finish,category,allowed,authorizedKind,hs]
  all_goals split <;> grind [category,allowed]

def acceptsText (p : Policy) (s : Signals) (reg : Registry) (note : String)
    (labels : List String) (text : String) :=
  authorizedKind p s (text == note) (usesFact reg note labels)
    ((reg text).getD .Unrecognized)

theorem premises_iff (p : Policy) (s : Signals) (reg : Registry) (note : String)
    (labels : List String) :
    (∀ c ∈ classify s reg note labels, allowed p (category c) = true) ↔
    ∀ t ∈ labels, acceptsText p s reg note labels t = true := by
  simp only [classify, fact_detection, List.forall_mem_map]
  simp only [collectEntries, dedup_mem, List.forall_mem_map,
    List.not_mem_nil, false_or, lookup, kind_agrees, acceptsText]

theorem classified_iff (p : Policy) (a : Input) (s : Signals) (reg : Registry)
    (note : String) (labels : List String) :
    admitUse p {a with premises := classify s reg note labels} = true ↔
      a.outcome ≠ .witness ∧ a.outcome ≠ .unresolved ∧ a.missing = 0 ∧
      (a.deterministic = true ∨ (p.facts = true ∧ a.givenFacts = true)) ∧
      a.names = true ∧ a.orderIgnored = false ∧
      ∀ t ∈ labels, acceptsText p s reg note labels t = true := by
  rw [admission_agrees, criteria]
  simp [project, premises_iff]

theorem missing_refused (p : Policy) (a : Input) (s : Signals) (reg : Registry)
    (note : String) (labels : List String) (t : String)
    (mem : t ∈ labels) (unknown : reg t = none) :
    admitUse p {a with premises := classify s reg note labels} = false := by
  apply Bool.eq_false_iff.mpr
  intro ok
  have h := ((classified_iff ..).mp ok).2.2.2.2.2.2 t mem
  simp [acceptsText, unknown, authorizedKind] at h

/-- Classification also feeds containment. A missing registry entry forces
    at least one new refusal even when the caller already has other reasons. -/
theorem unknown_adds_refusal (p : Policy) (s : Signals) (reg : Registry)
    (note : String) (labels : List String) (t : String)
    (mem : t ∈ labels) (unknown : reg t = none) (initial : Log) :
    let cs := classify s reg note labels
    let result := cs.foldl (fun acc c => push acc c (action p c)) initial
    initial.refusals.length < result.refusals.length := by
  have refused : ¬ (∀ c ∈ classify s reg note labels, allowed p (category c) = true) := by
    intro all
    have bad := (premises_iff ..).mp all t mem
    simp [acceptsText, unknown, authorizedKind] at bad
  simp [loop_agrees, List.length_pos_iff, List.filter_eq_nil_iff, refused]

theorem fact_needs_authority {p : Policy} {s : Signals} {reg : Registry}
    {note : String} {labels : List String} {t : String}
    (all : ∀ c ∈ classify s reg note labels, allowed p (category c) = true)
    (mem : t ∈ labels) (fact : reg t = some .DeclaredFact)
    (real : t ≠ note) (distinct : s.sameQuery = false) : p.facts = true := by
  have accepted := (premises_iff ..).mp all t mem
  simpa [acceptsText, fact, authorizedKind, real, distinct] using accepted

#print axioms discharge_agrees
#print axioms dedup_unique
#print axioms fact_detection
#print axioms unknown_external
#print axioms classified_iff
#print axioms missing_refused
#print axioms unknown_adds_refusal
#print axioms fact_needs_authority
end RustAdmission
