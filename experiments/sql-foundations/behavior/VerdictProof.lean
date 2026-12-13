import RustVerdict
import AdmissionClassification

namespace PredicateVerdict
open RustAdmission ProofAdmission

theorem aligned_iff {Shape A : Type} [DecidableEq Shape] {l r : Shape}
    {lt rt : String} {xs ys : List A} {pairs : List (A × A)} :
    align l r lt rt xs ys = some pairs ↔
      l = r ∧ lt = rt ∧ xs.length = ys.length ∧ xs.zip ys = pairs := by
  simp [align]
  grind

theorem aligned_slots {Shape A : Type} [DecidableEq Shape] {l r : Shape}
    {lt rt : String} {xs ys : List A} {pairs : List (A × A)}
    (ok : align l r lt rt xs ys = some pairs) :
    l = r ∧ pairs.map Prod.fst = xs ∧ pairs.map Prod.snd = ys := by
  obtain ⟨shape,_,len,rfl⟩ := aligned_iff.mp ok
  exact ⟨shape, List.map_fst_zip (Nat.le_of_eq len), List.map_snd_zip (Nat.le_of_eq len.symm)⟩

def withRows (s : Slot) (filter : Bool) :=
  (s.row filter).map fun p => Outcome.mk (s.labels ++ p.premises ++ p.notes) true

theorem projection (s : Slot) (kind : s.kind = .projection) (diff : s.identical = false) :
    step s = withRows s false := by
  cases h : s.row false <;> simp [step, kind, diff, withRows, h]

theorem filter_step (s : Slot) (kind : s.kind ≠ .projection) :
    step s = if s.identical || s.free then some ⟨[],false⟩
      else if s.plain then some ⟨s.labels,false⟩ else withRows s true := by
  have mode : (s.kind != .projection) = true := by simp [kind]
  cases h : s.row true <;> simp [step, mode, withRows, h]

theorem loop_success {ss : List Slot} {o : Outcome} {s : Slot}
    (ok : loop ss = some o) (mem : s ∈ ss) :
    ∃ a, step s = some a ∧ (∀ t ∈ a.used, t ∈ o.used) ∧
      (a.usesRows = true → o.usesRows = true) := by
  induction ss generalizing o with
  | nil => contradiction
  | cons x xs ih =>
    simp only [loop, Option.bind_eq_bind, Option.bind_eq_some_iff, pure, Option.some.injEq] at ok
    obtain ⟨a,ha,b,hb,rfl⟩ := ok
    rcases List.mem_cons.mp mem with rfl | later
    · exact ⟨_,ha,fun _ h => List.mem_append_left _ h,fun h => by simp [h]⟩
    obtain ⟨c,hc,sub,sc⟩ := ih hb later
    exact ⟨_,hc,fun _ h => List.mem_append_right _ (sub _ h),fun h => by simp [sc h]⟩

theorem labels_mem (t : String) (xs acc : List String) :
    t ∈ xs.foldl insertLabel acc ↔ t ∈ acc ∨ t ∈ xs := by
  induction xs generalizing acc with
  | nil => simp
  | cons x xs ih =>
    rw [List.foldl_cons, ih]
    simp only [insertLabel, List.mem_cons]
    split <;> grind

theorem disclosed {ss : List Slot} {base out : List String} {note : String} {s : Slot}
    (ok : verdict base note ss = some out) (mem : s ∈ ss) :
    ∃ a, step s = some a ∧ (∀ t ∈ a.used, t ∈ out) ∧ (a.usesRows = true → note ∈ out) := by
  unfold verdict at ok
  split at ok
  · contradiction
  next o h =>
    cases ok
    obtain ⟨a,ha,sub,sc⟩ := loop_success h mem
    refine ⟨a,ha,fun t ht => ?_,fun hs => ?_⟩
    · simp [dedup, labels_mem, sub t ht]
    · rw [dedup, labels_mem]
      simp [sc hs]

theorem projection_requires_value {ss : List Slot} {base out : List String} {note : String}
    {s : Slot} (ok : verdict base note ss = some out) (mem : s ∈ ss)
    (kind : s.kind = .projection) (diff : s.identical = false) :
    ∃ p, s.row false = some p ∧ note ∈ out ∧
      ∀ t ∈ s.labels ++ p.premises ++ p.notes, t ∈ out := by
  obtain ⟨a,ha,sub,sc⟩ := disclosed ok mem
  rw [projection s kind diff, withRows, Option.map_eq_some_iff] at ha
  obtain ⟨p,hp,rfl⟩ := ha
  exact ⟨p,hp,sc rfl,sub⟩

theorem fact_required {ss : List Slot} {base out : List String} {nan note t : String}
    {s : Slot} {a : Outcome} {p : Policy} {sig : Signals} {reg : Registry}
    (ok : verdict base nan ss = some out) (mem : s ∈ ss)
    (decision : step s = some a) (label : t ∈ a.used)
    (accepted : ∀ c ∈ classify sig reg note out, allowed p (category c) = true)
    (known : reg t = some .DeclaredFact) (real : t ≠ note) (diff : sig.sameQuery = false) :
    p.facts = true := by
  obtain ⟨b,hb,sub,_⟩ := disclosed ok mem
  rw [decision] at hb
  cases hb
  exact fact_needs_authority accepted (sub t label) known real diff

#print axioms aligned_iff
#print axioms aligned_slots
#print axioms projection
#print axioms filter_step
#print axioms loop_success
#print axioms labels_mem
#print axioms disclosed
#print axioms projection_requires_value
#print axioms fact_required
end PredicateVerdict
