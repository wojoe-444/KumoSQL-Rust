import DependencyDecision

namespace HiddenKeys.Dependency

variable {width : Nat} {Output : Type}

def sufficient (known : Facts width) (visible hidden : Slots width)
    (project : List Cell → Output) (extra : Facts width) : Prop :=
  ∀ rows, Valid (known ++ extra) rows → ResultEq visible hidden project rows

def withoutFact (extra : Facts width) (fact : Slots width × Slots width) :=
  extra.filter fun other => decide (other ≠ fact)

def repairs (known candidates : Facts width) (visible hidden : Slots width) :=
  (Retained.choices candidates).filter fun extra =>
    (search (known ++ extra) visible hidden).isNone && extra.all fun fact =>
      (search (known ++ withoutFact extra fact) visible hidden).isSome

theorem strengthen {known smaller larger : Facts width} {visible hidden : Slots width}
    {project : List Cell → Output} (included : smaller ⊆ larger)
    (works : sufficient known visible hidden project smaller) :
    sufficient known visible hidden project larger := by
  intro rows valid
  apply works rows
  intro first inside second next
  have full := valid first inside second next
  simp only [compatible, List.all_eq_true] at full ⊢
  intro fact belongs
  apply full fact
  exact List.mem_append.mpr ((List.mem_append.mp belongs).imp_right (fun mem => included mem))

theorem repairs_iff (known candidates extra : Facts width) (visible hidden : Slots width)
    (project : List Cell → Output) :
    extra ∈ repairs known candidates visible hidden ↔ extra.Sublist candidates ∧
      sufficient known visible hidden project extra ∧
      ∀ smaller : Facts width, smaller ⊆ extra → sufficient known visible hidden project smaller →
        extra ⊆ smaller := by
  simp only [repairs, List.mem_filter, Retained.choices_iff, Bool.and_eq_true,
    Option.isNone_iff_eq_none, List.all_eq_true, Option.isSome_iff_ne_none]
  constructor
  · rintro ⟨sub, success, needed⟩
    refine ⟨sub, (decision _ _ _ project).mp success, ?_⟩
    intro smaller included works fact belongs
    apply Classical.byContradiction
    intro missing
    apply needed fact belongs
    apply (decision _ _ _ project).mpr
    apply strengthen _ works
    intro other inside
    exact List.mem_filter.mpr ⟨included inside, decide_eq_true (fun same => missing (same ▸ inside))⟩
  · rintro ⟨sub, success, minimal⟩
    refine ⟨sub, (decision _ _ _ project).mpr success, ?_⟩
    intro fact belongs clean
    have included : withoutFact extra fact ⊆ extra := List.filter_sublist.subset
    have retained := minimal _ included ((decision _ _ _ project).mp clean) belongs
    simp [withoutFact] at retained

theorem necessary {known candidates extra : Facts width} {visible hidden : Slots width}
    (project : List Cell → Output) (returned : extra ∈ repairs known candidates visible hidden)
    {fact : Slots width × Slots width} (belongs : fact ∈ extra) :
    ∃ mask, search (known ++ withoutFact extra fact) visible hidden = some mask ∧
      Valid (known ++ withoutFact extra fact) [base, variant mask] ∧
      ¬ ResultEq visible hidden project [base, variant mask] := by
  have checked := (List.mem_filter.mp returned).2
  simp only [Bool.and_eq_true, List.all_eq_true] at checked
  have present := checked.2 fact belongs
  obtain ⟨mask, found⟩ := Option.isSome_iff_exists.mp present
  exact ⟨mask, found, countermodel _ _ _ _ project found⟩

theorem isolates {known extra : Facts width} {visible hidden : Slots width}
    {project : List Cell → Output} {rows : List (Row width)}
    {removed : Slots width × Slots width}
    (works : sufficient known visible hidden project extra)
    (valid : Valid (known ++ withoutFact extra removed) rows)
    (fails : ¬ ResultEq visible hidden project rows) :
    ∀ fact ∈ known ++ extra, ¬ Valid [fact] rows ↔ fact = removed := by
  intro fact belongs
  constructor
  · intro violated
    apply Classical.byContradiction
    intro different
    have retained : fact ∈ known ++ withoutFact extra removed := by
      exact List.mem_append.mpr ((List.mem_append.mp belongs).imp_right fun inside =>
        List.mem_filter.mpr ⟨inside, decide_eq_true different⟩)
    apply violated
    intro first inside second next
    have allowed := valid first inside second next
    simp only [compatible, List.all_eq_true] at allowed
    simpa [compatible] using allowed fact retained
  · rintro rfl restored
    apply fails
    apply works rows
    intro first inside second next
    have allowed := valid first inside second next
    have single := restored first inside second next
    simp only [compatible, List.all_eq_true] at allowed single ⊢
    intro other present
    by_cases same : other = fact
    · exact single other (by simp [same])
    · exact allowed other (List.mem_append.mpr ((List.mem_append.mp present).imp_right
        fun member => List.mem_filter.mpr ⟨member, decide_eq_true same⟩))

private def alternatives : Facts 3 := [([0], [2]), ([0], [1]), ([1], [2])]

#guard repairs [] alternatives [0] [2] == [[([0], [1]), ([1], [2])], [([0], [2])]]
#guard repairs [([0], [1])] alternatives [0] [2] == [[([1], [2])], [([0], [2])]]
#guard repairs alternatives alternatives [0] [2] == [[]]
#guard repairs [] alternatives [2] [0] == []

private def sharedWitness : Facts 2 := [([0], [1]), ([], [1])]

#guard repairs [] sharedWitness [0] [1] == [[([], [1])], [([0], [1])]]
#guard sharedWitness.all fun fact => search (withoutFact [fact] fact) [0] [1] == some [0]
#guard compatible [([0], [1])] base (variant ([1] : Slots 2))
#guard !compatible [([], [1])] base (variant ([] : Slots 2))
#guard compatible [([0], [1])] base (variant ([] : Slots 2))

#print axioms strengthen
#print axioms repairs_iff
#print axioms necessary
#print axioms isolates

end HiddenKeys.Dependency
