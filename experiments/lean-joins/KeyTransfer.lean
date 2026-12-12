import Join

namespace JoinTrial.KeyTransfer

open JoinTrial

/-- Keys of a relation, projected as a bag (NULL keys and duplicates are kept). -/
def keysOf (parents : List Parent) : List Key := parents.map Parent.key

/-- Transitivity of non-NULL inclusion: children ⊆ M and keys(M) ⊆ P give children ⊆ P.
Neither `ChildNotNull` nor any uniqueness is needed; NULL keys are ignored by `Inclusion`. -/
theorem inclusionTrans {children : List Key} {middle top : List Parent}
    (first : Inclusion children middle) (second : Inclusion (keysOf middle) top) :
    Inclusion children top := by
  intro key mem
  obtain ⟨parent, present, same⟩ := first key mem
  exact second key (by
    unfold keysOf
    exact List.mem_map.mpr ⟨parent, present, same⟩)

/-- Filtering the intermediate keeps the projected premise for free (Sublist). -/
theorem projectedInclusionFiltered {middle top : List Parent}
    (second : Inclusion (keysOf middle) top) :
    Inclusion (keysOf (activeParents middle)) top := by
  intro key mem
  obtain ⟨parent, present, same⟩ := List.mem_map.mp mem
  exact second key (List.mem_map.mpr ⟨parent, (List.mem_filter.mp present).1, same⟩)

/-- Through a filtered intermediate, the child premise must be stated against the *filtered*
intermediate; once it is, transfer to the top relation goes through unchanged. -/
theorem transferFiltered {children : List Key} {middle top : List Parent}
    (own : Inclusion children (activeParents middle))
    (second : Inclusion (keysOf middle) top) :
    Inclusion children top :=
  inclusionTrans own (projectedInclusionFiltered second)

/-- Coverage of the top relation by the children, derived through the chain. -/
theorem coveredByChain {children : List Key} {middle top : List Parent}
    (nonNull : ChildNotNull children)
    (first : Inclusion children middle) (second : Inclusion (keysOf middle) top) :
    Covered children top :=
  coverageOfInclusion nonNull (inclusionTrans first second)

/-- LEFT to INNER on the top relation, from the chain. -/
theorem chainLeftToInner {children : List Key} {middle top : List Parent}
    (nonNull : ChildNotNull children)
    (first : Inclusion children middle) (second : Inclusion (keysOf middle) top) :
    leftJoin children top = innerJoin children top :=
  leftToInner (coveredByChain nonNull first second)

/-- Eligible (active) top rows: the chain must land in `activeParents top` to give coverage
of the filtered top, so the second link needs the filtered target. -/
theorem chainFilteredTop {children : List Key} {middle top : List Parent}
    (nonNull : ChildNotNull children)
    (first : Inclusion children middle)
    (second : Inclusion (keysOf middle) (activeParents top)) :
    leftJoin children (activeParents top) = innerJoin children (activeParents top) :=
  chainLeftToInner nonNull first second

/-- The filtered intermediate is not covered for free: the unfiltered chain holds
(children ⊆ M, keys(M) ⊆ P, hence children ⊆ P, coverage of P and LEFT = INNER over P), yet
children ⊄ activeParents M, and joining the filtered intermediate loses the row. -/
theorem filteredIntermediateCounterexample :
    ∃ children middle top,
      ChildNotNull children ∧
      Inclusion children middle ∧ Inclusion (keysOf middle) top ∧
      Inclusion children top ∧ Covered children top ∧
      ¬ Inclusion children (activeParents middle) ∧
      ¬ Covered children (activeParents middle) ∧
      leftJoin children (activeParents middle) ≠ innerJoin children (activeParents middle) ∧
      childOnly (innerJoin children (activeParents middle)) ≠ children := by
  have c : ChildNotNull [some 0] := by simp [ChildNotNull]
  have first : Inclusion [some 0] [⟨some 0, false⟩] := by
    intro key mem
    exact ⟨⟨some 0, false⟩, List.mem_cons_self, (List.mem_singleton.mp mem).symm⟩
  have second : Inclusion (keysOf [⟨some 0, false⟩]) [⟨some 0, true⟩] := by
    intro key mem
    have : some key = some 0 := by simpa [keysOf] using mem
    exact ⟨⟨some 0, true⟩, List.mem_cons_self, by simpa using this.symm⟩
  refine ⟨[some 0], [⟨some 0, false⟩], [⟨some 0, true⟩], c, first, second,
    inclusionTrans first second, coveredByChain c first second, ?_, ?_, ?_, ?_⟩
  · intro h
    obtain ⟨parent, present, _⟩ := h 0 List.mem_cons_self
    simp [activeParents] at present
  · intro h
    exact Nat.not_succ_le_zero 0 (h (some 0) List.mem_cons_self)
  · intro same
    cases same
  · intro same
    cases same

/-- The same failure on the top side: inclusion into `top` does not give inclusion into the
active rows of `top`, so the filtered join over `top` needs its own coverage premise too. -/
theorem filteredTopCounterexample :
    ∃ children middle top,
      ChildNotNull children ∧
      Inclusion children middle ∧ Inclusion (keysOf middle) top ∧
      Inclusion children top ∧ Covered children top ∧
      ¬ Covered children (activeParents top) ∧
      leftJoin children (activeParents top) ≠ innerJoin children (activeParents top) := by
  have c : ChildNotNull [some 0] := by simp [ChildNotNull]
  have first : Inclusion [some 0] [⟨some 0, true⟩] := by
    intro key mem
    exact ⟨⟨some 0, true⟩, List.mem_cons_self, (List.mem_singleton.mp mem).symm⟩
  have second : Inclusion (keysOf [⟨some 0, true⟩]) [⟨some 0, false⟩] := by
    intro key mem
    have : some key = some 0 := by simpa [keysOf] using mem
    exact ⟨⟨some 0, false⟩, List.mem_cons_self, by simpa using this.symm⟩
  refine ⟨[some 0], [⟨some 0, true⟩], [⟨some 0, false⟩], c, first, second,
    inclusionTrans first second, coveredByChain c first second, ?_, ?_⟩
  · intro h
    exact Nat.not_succ_le_zero 0 (h (some 0) List.mem_cons_self)
  · intro same
    cases same

#print axioms inclusionTrans
#print axioms projectedInclusionFiltered
#print axioms transferFiltered
#print axioms coveredByChain
#print axioms chainLeftToInner
#print axioms chainFilteredTop
#print axioms filteredIntermediateCounterexample
#print axioms filteredTopCounterexample

end JoinTrial.KeyTransfer
