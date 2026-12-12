import ProfileDecision
import MaximalPolicies

namespace HiddenKeys.Dependency.Guarded.Profiles.Closure

variable {width : Nat} (rules : Rules width) (visible hidden : Slots width)
  (policy : Policy width)

def accepts : Bool :=
  let admitted := (Graph.masks width).filter policy
  admitted.all fun left => admitted.all fun right => !conflict left right rules visible hidden

theorem accepts_iff {Output : Type} (project : List Cell → Output) :
    accepts rules visible hidden policy = true ↔
    ∀ rows, legal policy rules rows → ResultEq visible hidden project rows := by
  have negated (value : Bool) : (!value) = true ↔ ¬ value = true := by cases value <;> decide
  simp only [accepts, List.all_eq_true, List.mem_filter, Graph.exhaustive, true_and,
    negated, decision_iff]
  constructor
  · intro clean rows valid
    apply (result_iff _ _ _ _).mpr
    intro one inside two next same
    apply Classical.byContradiction
    intro different
    apply clean _ (valid.1 one inside) _ (valid.1 two next)
    refine ⟨one, two, rfl, rfl, (test_iff ..).mpr ⟨⟨⟨⟨rfl, rfl⟩, ?_⟩, same⟩, different⟩⟩
    exact fun rule hit => valid.2.2 rule hit one inside two next
  · rintro universal _ lhs _ rhs ⟨one, two, rfl, rfl, bad⟩
    obtain ⟨⟨⟨_, holds⟩, same⟩, different⟩ := (test_iff ..).mp bad
    have valid : legal policy rules [one, two] := by
      refine ⟨?_, ?_, ?_⟩
      · simp [lhs, rhs]
      · simp [present]
      · intro rule member firstRow inside secondRow next
        simp only [List.mem_cons, List.not_mem_nil, or_false] at inside next
        rcases inside with rfl | rfl <;> rcases next with rfl | rfl
        · exact fun _ _ _ => rfl
        · exact holds rule member
        · exact fun firstOn secondOn equal => (holds rule member secondOn firstOn equal.symm).symm
        · exact fun _ _ _ => rfl
    exact different ((result_iff ..).mp (universal _ valid) one (by simp) two (by simp) same)

theorem agrees_search : accepts rules visible hidden policy = true ↔
    findPair policy rules visible hidden = none :=
  (accepts_iff rules visible hidden policy id).trans (decision policy rules visible hidden id).symm

private def ordered (items : List (Mask width)) :=
  items.flatMap fun left => items.map fun right => (left, right)

private theorem inside (items : List (Mask width)) (entry : Mask width × Mask width) :
    entry ∈ ordered items ↔ entry.1 ∈ items ∧ entry.2 ∈ items := by
  cases entry
  simp [ordered]

def firstConflict (items : List (Mask width)) :=
  items.findSome? fun left =>
    (items.find? fun right => conflict left right rules visible hidden).map (left, ·)

theorem firstConflict_eq (items : List (Mask width)) :
    firstConflict rules visible hidden items = (ordered items).find? (fun masks =>
      conflict masks.1 masks.2 rules visible hidden) := by
  simp only [ordered, List.find?_flatMap, List.find?_map, Function.comp_def, firstConflict]

def explain : Option (Pair width) :=
  let admitted := (Graph.masks width).filter policy
  let found := firstConflict rules visible hidden admitted
  found.map fun masks =>
    let other := buildSecond masks.1 masks.2 rules visible
    fun slot => (first masks.1 slot, other slot)

theorem absent : explain rules visible hidden policy = none ↔
    accepts rules visible hidden policy = true := by
  simp only [explain, firstConflict_eq, Option.map_eq_none_iff, List.find?_eq_none, inside, Prod.forall,
    accepts, List.all_eq_true, Bool.not_eq_true]
  grind

theorem explains {Output : Type} (project : List Cell → Output) (pair : Pair width)
    (found : explain rules visible hidden policy = some pair) :
    legal policy rules [Prod.fst ∘ pair, Prod.snd ∘ pair] ∧
    ¬ ResultEq visible hidden project [Prod.fst ∘ pair, Prod.snd ∘ pair] := by
  unfold explain at found
  obtain ⟨⟨left, right⟩, hit, rfl⟩ := Option.map_eq_some_iff.mp found
  rw [firstConflict_eq] at hit
  obtain ⟨lhs, rhs⟩ := (inside ..).mp (List.mem_of_find?_eq_some hit)
  obtain ⟨one, two, iffTest⟩ := direct left right rules visible hidden
  have failed := List.find?_some hit
  have bad := (test_iff ..).mp (iffTest.mp failed)
  apply tested
  apply (test_iff ..).mpr
  exact ⟨⟨⟨⟨one.symm ▸ (List.mem_filter.mp lhs).2, two.symm ▸ (List.mem_filter.mp rhs).2⟩,
    bad.1.1.2⟩, bad.1.2⟩, bad.2⟩

#print axioms firstConflict_eq
#print axioms absent
#print axioms explains
#print axioms accepts_iff
#print axioms agrees_search

end HiddenKeys.Dependency.Guarded.Profiles.Closure
