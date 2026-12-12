import DependencyDecision

namespace HiddenKeys.Dependency.Guarded

variable {width : Nat} {Output : Type}

abbrev Rules (width : Nat) := List (Slots width × Slots width × Slots width)

def present (slots : Slots width) (row : Row width) :=
  ∀ slot ∈ slots, row slot ≠ none

def admissible (required : Slots width) (rules : Rules width) (rows : List (Row width)) :=
  (∀ row ∈ rows, present required row) ∧
  ∀ rule ∈ rules, ∀ first ∈ rows, ∀ second ∈ rows,
    present rule.1 first → present rule.1 second →
    rule.2.1.map first = rule.2.1.map second → rule.2.2.map first = rule.2.2.map second

def active (required : Slots width) (rules : Rules width) : Facts width :=
  (rules.filter fun rule => rule.1.all fun slot => required.contains slot).map Prod.snd

theorem retained (required : Slots width) (rules : Rules width) (rows : List (Row width))
    (allowed : admissible required rules rows) : Valid (active required rules) rows := by
  intro first inside second next
  simp only [compatible, List.all_eq_true, decide_eq_true_eq]
  intro fact belongs
  obtain ⟨rule, member, rfl⟩ := List.mem_map.mp belongs
  simp only [List.mem_filter, List.all_eq_true, List.contains_iff] at member
  exact allowed.2 rule member.1 first inside second next
    (fun slot hit => allowed.1 first inside slot (member.2 slot hit))
    (fun slot hit => allowed.1 second next slot (member.2 slot hit))

def leftRow (required : Slots width) : Row width := fun slot =>
  if slot ∈ required then some 0 else none

def rightRow (required mask : Slots width) : Row width := fun slot =>
  if slot ∈ mask then leftRow required slot else some 1

theorem agrees (required mask slots : Slots width) :
    slots.map (leftRow required) = slots.map (rightRow required mask) ↔
    slots.map base = slots.map (variant mask) := by
  simp only [List.map_inj_left]
  have point (slot : Fin width) : leftRow required slot = rightRow required mask slot ↔
      base slot = variant mask slot := by
    by_cases equal : slot ∈ mask <;> by_cases mandatory : slot ∈ required <;>
      simp [rightRow, leftRow, base, variant, equal, mandatory]
  simp only [point]

theorem witness (required visible hidden mask : Slots width) (rules : Rules width)
    (project : List Cell → Output)
    (found : search (active required rules) visible hidden = some mask) :
    admissible required rules [leftRow required, rightRow required mask] ∧
    ¬ ResultEq visible hidden project [leftRow required, rightRow required mask] := by
  have failed := List.find?_some found
  simp only [bad, Bool.and_eq_true, decide_eq_true_eq, compatible, List.all_eq_true] at failed
  obtain ⟨⟨allowed, same⟩, different⟩ := failed
  refine ⟨⟨?_, ?_⟩, ?_⟩
  · intro row inside slot mandatory
    simp only [List.mem_cons, List.not_mem_nil, or_false] at inside
    rcases inside with rfl | rfl
    · simp [leftRow, mandatory]
    · by_cases equal : slot ∈ mask <;> simp [rightRow, leftRow, mandatory, equal]
  · intro rule member first inside second next
    have forward (holds : present rule.1 (leftRow required))
        (equal : rule.2.1.map (leftRow required) = rule.2.1.map (rightRow required mask)) :
        rule.2.2.map (leftRow required) = rule.2.2.map (rightRow required mask) := by
      have kept : rule.2 ∈ active required rules := by
        apply List.mem_map.mpr
        refine ⟨rule, List.mem_filter.mpr ⟨member, ?_⟩, rfl⟩
        simp only [List.all_eq_true, List.contains_iff]
        intro slot hit
        simpa [leftRow] using holds slot hit
      exact (agrees _ _ _).mpr (allowed rule.2 kept ((agrees _ _ _).mp equal))
    simp only [List.mem_cons, List.not_mem_nil, or_false] at inside next
    rcases inside with rfl | rfl <;> rcases next with rfl | rfl
    · exact fun _ _ _ => rfl
    · exact fun holds _ equal => forward holds equal
    · exact fun _ holds equal => (forward holds equal.symm).symm
    · exact fun _ _ _ => rfl
  · intro agreement
    exact different ((agrees required mask hidden).mp ((result_iff _ _ _ _).mp agreement
      (leftRow required) (by simp) (rightRow required mask) (by simp) ((agrees _ _ _).mpr same)))

theorem reduction (required visible hidden : Slots width) (rules : Rules width)
    (project : List Cell → Output) :
    search (active required rules) visible hidden = none ↔
      ∀ rows, admissible required rules rows → ResultEq visible hidden project rows := by
  constructor
  · exact fun clean rows allowed => (decision _ _ _ project).mp clean rows (retained _ _ _ allowed)
  · intro universal
    cases found : search (active required rules) visible hidden with
    | none => rfl
    | some mask =>
      obtain ⟨valid, fails⟩ := witness _ _ _ _ _ project found
      exact False.elim (fails (universal _ valid))

private def exampleRules : Rules 3 := [([], [], [1]), ([0, 2], [0, 1], [2])]

#guard search (active [0, 2] exampleRules) [0] [2] == none
#guard search (active [0] exampleRules) [0] [2] == some [0, 1]
#guard search (active [] exampleRules) [] [1] == none
#guard leftRow ([0] : Slots 3) 2 == none
#guard rightRow ([0] : Slots 3) [0, 1] 2 == some 1

#print axioms retained
#print axioms agrees
#print axioms witness
#print axioms reduction

end HiddenKeys.Dependency.Guarded
