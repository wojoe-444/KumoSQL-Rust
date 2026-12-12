import RetainedKeys

namespace HiddenKeys.Dependency

abbrev Cell := Option Int
abbrev Row (width : Nat) := Fin width → Cell
abbrev Slots (width : Nat) := List (Fin width)
abbrev Facts (width : Nat) := List (Slots width × Slots width)
variable {width : Nat} {Output : Type}

def compatible (facts : Facts width) (first second : Row width) : Bool :=
  facts.all fun fact => decide (fact.1.map first = fact.1.map second →
    fact.2.map first = fact.2.map second)

def Valid (facts : Facts width) (rows : List (Row width)) : Prop :=
  ∀ first ∈ rows, ∀ second ∈ rows, compatible facts first second = true

def ResultEq (visible hidden : Slots width) (project : List Cell → Output)
    (rows : List (Row width)) : Prop :=
  Agree project (rows.map fun row => (visible.map row, hidden.map row))

theorem result_iff (visible hidden : Slots width) (project : List Cell → Output)
    (rows : List (Row width)) : ResultEq visible hidden project rows ↔
      ∀ first ∈ rows, ∀ second ∈ rows, visible.map first = visible.map second →
        hidden.map first = hidden.map second := by
  rw [ResultEq, exactLaw]
  constructor
  · intro determines first inside second next equal
    exact congrArg Prod.snd (determines _ (List.mem_map_of_mem inside) _
      (List.mem_map_of_mem next) equal)
  · intro determines first inside second next equal
    obtain ⟨left, leftIn, rfl⟩ := List.mem_map.mp inside
    obtain ⟨right, rightIn, rfl⟩ := List.mem_map.mp next
    exact Prod.ext equal (determines left leftIn right rightIn equal)

def base : Row width := fun _ => none
def variant (mask : Slots width) : Row width := fun slot => if slot ∈ mask then none else some 1
def patternOf (first second : Row width) : Slots width :=
  (List.finRange width).filter fun slot => decide (first slot = second slot)

theorem transport (first second : Row width) (slots : Slots width) :
    slots.map base = slots.map (variant (patternOf first second)) ↔
      slots.map first = slots.map second := by
  have allSlots (slot : Fin width) : slot ∈ List.finRange width := List.mem_ofFn.mpr ⟨slot, rfl⟩
  simp only [List.map_inj_left]
  have cell (slot : Fin width) : base slot = variant (patternOf first second) slot ↔
      first slot = second slot := by
    by_cases equal : first slot = second slot <;> simp [base, variant, patternOf, allSlots, equal]
  simp only [cell]

def bad (facts : Facts width) (visible hidden mask : Slots width) : Bool :=
  compatible facts base (variant mask) && decide (visible.map base = visible.map (variant mask)) &&
    decide (hidden.map base ≠ hidden.map (variant mask))

def search (facts : Facts width) (visible hidden : Slots width) :=
  (Retained.choices (List.finRange width)).find? (bad facts visible hidden)

theorem countermodel (facts : Facts width) (visible hidden mask : Slots width)
    (project : List Cell → Output) (found : search facts visible hidden = some mask) :
    Valid facts [base, variant mask] ∧ ¬ ResultEq visible hidden project [base, variant mask] := by
  have failed := List.find?_some found
  simp only [bad, Bool.and_eq_true, decide_eq_true_eq] at failed
  obtain ⟨⟨allowed, same⟩, different⟩ := failed
  constructor
  · simp only [compatible, List.all_eq_true, decide_eq_true_eq] at allowed
    intro first inside second next
    simp only [List.mem_cons, List.not_mem_nil, or_false] at inside next
    simp only [compatible, List.all_eq_true, decide_eq_true_eq]
    intro fact belongs equal
    rcases inside with rfl | rfl <;> rcases next with rfl | rfl
    · rfl
    · exact allowed fact belongs equal
    · exact (allowed fact belongs equal.symm).symm
    · rfl
  · intro agree
    exact different ((result_iff _ _ _ _).mp agree base (by simp) (variant mask) (by simp) same)

theorem decision (facts : Facts width) (visible hidden : Slots width)
    (project : List Cell → Output) : search facts visible hidden = none ↔
      ∀ rows, Valid facts rows → ResultEq visible hidden project rows := by
  constructor
  · intro clean rows valid
    rw [result_iff]
    intro first inside second next equal
    have present : patternOf first second ∈ Retained.choices (List.finRange width) :=
      (Retained.choices_iff _ _).mpr List.filter_sublist
    have absent := List.find?_eq_none.mp clean _ present
    have allowed := valid first inside second next
    simp only [bad, Bool.and_eq_true, decide_eq_true_eq, ne_eq, compatible, List.all_eq_true,
      transport] at absent allowed
    exact Classical.byContradiction fun different => absent ⟨⟨allowed, equal⟩, different⟩
  · intro universal
    cases found : search facts visible hidden with
    | none => rfl
    | some mask =>
      obtain ⟨valid, fails⟩ := countermodel facts visible hidden mask project found
      exact False.elim (fails (universal _ valid))

private def chain : Facts 3 := [([0], [1]), ([1], [2])]
private def composite : Facts 3 := [([0, 1], [2])]

#guard search chain [0] [1, 2] == none
#guard search chain [2] [0] == some [2]
#guard search composite [0] [2] == some [0]
#guard search composite [1, 0] [2] == none
#guard search (([], [1]) :: composite) [0] [2] == none
#guard search ([] : Facts 3) [0, 0] [0] == none
#guard search ([] : Facts 3) [0] [1] == some [0]

#print axioms result_iff
#print axioms transport
#print axioms countermodel
#print axioms decision

end HiddenKeys.Dependency
