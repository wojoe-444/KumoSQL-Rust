import GuardBridge

namespace Foundation
open JoinTrial.GuardedErrors
open JoinTrial.NullTruth (holds)

variable {Row Output : Type} (observe : Row → Output)

def SameSupport : Option (List Row) → Option (List Row) → Prop
  | none, none => True
  | some first, some second => ∀ value, value ∈ first.map observe ↔ value ∈ second.map observe
  | _, _ => False

theorem support_restrict_iff (rows : List Row) (gate : Row → Bool) (body : Row → Eval) :
    SameSupport observe (whereBag body (rows.filter gate)) (whereBag body rows) ↔
      Fails body (rows.filter gate) ∨
        ∀ row ∈ rows, gate row = false → body row ≠ none ∧
          (keeps (body row) = true → ∃ other ∈ rows, gate other = true ∧
            keeps (body other) = true ∧ observe other = observe row) := by
  unfold whereBag
  by_cases matched : Fails body (rows.filter gate)
  · obtain ⟨row, member, bad⟩ := (fails_iff _ _).mp matched
    have failed := (fails_iff body rows).mpr ⟨row, (List.mem_filter.mp member).1, bad⟩
    rw [if_pos matched, if_pos failed]
    exact iff_of_true trivial (Or.inl matched)
  rw [if_neg matched, or_iff_right matched]
  by_cases failed : Fails body rows
  · rw [if_pos failed]
    obtain ⟨row, member, bad⟩ := (fails_iff _ _).mp failed
    have missing : gate row = false := by
      cases test : gate row with
      | false => rfl
      | true => exact False.elim (matched ((fails_iff _ _).mpr
          ⟨row, List.mem_filter.mpr ⟨member, test⟩, bad⟩))
    exact iff_of_false id (fun safe => (safe row member missing).1 bad)
  rw [if_neg failed]
  simp only [SameSupport, List.mem_map, List.mem_filter, and_assoc]
  constructor
  · intro same row member _
    exact ⟨fun bad => failed ((fails_iff _ _).mpr ⟨row, member, bad⟩),
      fun kept => (same (observe row)).mpr ⟨row, member, kept, rfl⟩⟩
  · intro safe value
    constructor
    · rintro ⟨row, member, _, kept, equal⟩
      exact ⟨row, member, kept, equal⟩
    · rintro ⟨row, member, kept, rfl⟩
      cases test : gate row with
      | true => exact ⟨row, member, test, kept, rfl⟩
      | false => exact (safe row member test).2 kept

variable {Key Probe Parent : Type} [DecidableEq Key]

theorem distinct_removal_iff (probeKey : Probe → Option Key) (parentKey : Parent → Option Key)
    (probes : List Probe) (parents : List Parent) (body : Joined Probe Parent → Eval)
    (project : Joined Probe Parent → Output) :
    let outer := leftJoin probeKey parentKey probes parents
    let inner := innerJoin probeKey parentKey probes parents
    SameSupport project (whereBag body inner) (whereBag body outer) ↔
      Fails body inner ∨ ∀ row ∈ outer, row.2 = none → body row ≠ none ∧
        (keeps (body row) = true → ∃ other ∈ inner,
          keeps (body other) = true ∧ project other = project row) := by
  dsimp only
  have rule := support_restrict_iff project (leftJoin probeKey parentKey probes parents)
    (fun row => holds (present row)) body
  have absent (row : Joined Probe Parent) : holds (present row) = false ↔ row.2 = none := by
    cases row with | mk probe parent => cases parent <;> simp [present, holds]
  rw [← presence_filter probeKey parentKey probes parents]
  simpa only [List.mem_filter, and_assoc, absent] using rule

theorem support_controls :
    let inner : Option (List (Joined Nat Nat)) := some [(1, some 1)]
    let outer : Option (List (Joined Nat Nat)) := some [(0, none), (1, some 1)]
    SameSupport (fun _ => 0) inner outer ∧
    ¬ SameSupport Prod.fst inner outer ∧
    ¬ SameSupport (fun _ => 0) inner none := by
  dsimp only
  refine ⟨?_, ?_, id⟩
  · simp [SameSupport]
  · intro equal
    have witness := equal 0
    simp at witness

#print axioms support_controls
#print axioms support_restrict_iff
#print axioms distinct_removal_iff
end Foundation
