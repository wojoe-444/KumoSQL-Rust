import PolicyGraph

namespace HiddenKeys.Dependency.Guarded.Profiles.Graph

variable {width : Nat} {Output : Type}

def masks (size : Nat) : List (Mask size) :=
  (Retained.choices (List.finRange size)).map fun slots slot => slots.contains slot

theorem exhaustive (mask : Mask width) : mask ∈ masks width := by
  apply List.mem_map.mpr
  refine ⟨(List.finRange width).filter mask, (Retained.choices_iff ..).mpr (List.filter_sublist), ?_⟩
  funext slot
  have member : slot ∈ List.finRange width := List.mem_ofFn.mpr ⟨slot, rfl⟩
  apply Bool.eq_iff_iff.mpr
  simp [member]

def policies (size : Nat) : List (Policy size) :=
  (Retained.choices (masks size)).map fun selected mask => selected.any (singletonPolicy mask)

theorem represented (policy : Policy width) : policy ∈ policies width := by
  apply List.mem_map.mpr
  refine ⟨(masks width).filter policy, (Retained.choices_iff ..).mpr (List.filter_sublist), ?_⟩
  funext mask
  apply Bool.eq_iff_iff.mpr
  simp [singleton_iff, exhaustive]

def extend (policy : Policy width) (extra : Mask width) : Policy width := fun mask =>
  policy mask || singletonPolicy extra mask

def explain (graph : List (Pair width)) (policy : Policy width) (extra : Mask width) :=
  graph.find? (allowed (extend policy extra))

def alternatives (graph : List (Pair width)) := (policies width).filter fun policy =>
  (graph.find? (allowed policy)).isNone && (masks width).all fun mask =>
    policy mask || (explain graph policy mask).isSome

variable (rules : Rules width) (visible hidden : Slots width)

def Maximal (policy : Policy width) := Safe rules visible hidden policy ∧
  ∀ other, Safe rules visible hidden other → restricts policy other → restricts other policy

theorem alternatives_iff (policy : Policy width) :
    policy ∈ alternatives (edges rules visible hidden) ↔ Maximal rules visible hidden policy := by
  simp only [alternatives, List.mem_filter, represented, true_and, Bool.and_eq_true, reuse,
    List.all_eq_true, Bool.or_eq_true, explain, Option.isNone_iff_eq_none, Option.isSome_iff_ne_none]
  constructor
  · rintro ⟨safe, blocked⟩
    refine ⟨safe, ?_⟩
    intro other valid includes mask member
    apply (blocked mask (exhaustive mask)).resolve_right
    intro fails
    apply fails
    apply downward _ _ _ _ other _ valid
    intro flags hit
    simp only [extend, Bool.or_eq_true, singleton_iff] at hit
    rcases hit with old | rfl
    · exact includes flags old
    · exact member
  · rintro ⟨safe, maximal⟩
    refine ⟨safe, ?_⟩
    intro mask _
    by_cases hit : policy mask = true
    · exact Or.inl hit
    refine Or.inr fun valid => hit (maximal (extend policy mask) valid ?_ mask ?_)
    · intro flags old
      simp [extend, old]
    · simp [extend, singleton_iff]

theorem excluded (policy : Policy width) (extra : Mask width) (project : List Cell → Output)
    (selected : policy ∈ alternatives (edges rules visible hidden)) (missing : policy extra ≠ true) :
    ∃ pair, explain (edges rules visible hidden) policy extra = some pair ∧
      legal (extend policy extra) rules [Prod.fst ∘ pair, Prod.snd ∘ pair] ∧
      ¬ ResultEq visible hidden project [Prod.fst ∘ pair, Prod.snd ∘ pair] := by
  simp only [alternatives, List.mem_filter, Bool.and_eq_true, List.all_eq_true,
    Bool.or_eq_true, Option.isSome_iff_ne_none] at selected
  have blocked := (selected.2.2 extra (exhaustive extra)).resolve_left missing
  cases found : explain (edges rules visible hidden) policy extra with
  | none => exact False.elim (blocked found)
  | some pair =>
    refine ⟨pair, rfl, ?_⟩
    rw [explain, reuse] at found
    exact witness _ _ _ _ _ _ found

theorem transfer (policy other : Policy width) (extra : Mask width)
    (project : List Cell → Output) (rows : List (Row width))
    (safe : Safe rules visible hidden policy) (includes : restricts policy other)
    (valid : legal (extend policy extra) rules rows) (fails : ¬ ResultEq visible hidden project rows) :
    legal other rules rows ↔ other extra = true := by
  constructor
  · intro accepted
    apply Classical.byContradiction
    intro missing
    apply fails
    apply (safe_iff rules visible hidden policy project).mp safe rows
    refine ⟨?_, valid.2⟩
    intro row member
    have hit := valid.1 row member
    simp only [extend, Bool.or_eq_true, singleton_iff] at hit
    exact hit.resolve_right fun same => missing (same ▸ accepted.1 row member)
  · intro added
    refine ⟨?_, valid.2⟩
    intro row member
    have hit := valid.1 row member
    simp only [extend, Bool.or_eq_true, singleton_iff] at hit
    exact hit.elim (includes _) fun same => same.symm ▸ added

#guard (alternatives (edges (width := 1) [([0], [], [0])] [] [0])).length == 2
#guard (alternatives (edges (width := 0) [] [] [])).length == 1

#print axioms exhaustive
#print axioms represented
#print axioms alternatives_iff
#print axioms excluded
#print axioms transfer

end HiddenKeys.Dependency.Guarded.Profiles.Graph
