import Join

/-!
Lane 3 (#169): SQL-like grouping of a parent relation by its nullable key.

`group` keeps one representative (the first occurrence) per distinct key. Unlike `sqlEq`,
grouping compares keys with ordinary equality, so all NULL keys fall into one group. The
representative of that group can never match a child under `sqlEq`.
-/

namespace JoinTrial.GroupUnique

open JoinTrial

def group : List Parent → List Parent
  | [] => []
  | parent :: rest => parent :: group (rest.filter fun other => other.key != parent.key)
termination_by parents => parents.length
decreasing_by
  simp only [List.length_cons, List.length_unattach]
  exact Nat.lt_succ_of_le (Nat.le_trans (List.length_filter_le _ _) (Nat.le_of_eq List.length_attach))

theorem group_nil : group [] = [] := by rw [group]

theorem group_cons (parent : Parent) (rest : List Parent) :
    group (parent :: rest) = parent :: group (rest.filter fun other => other.key != parent.key) := by
  rw [group]

/-- Induction that follows the recursion of `group`. -/
theorem group_induction {P : List Parent → Prop} (nil : P [])
    (step : ∀ parent rest, P (rest.filter fun other => other.key != parent.key) →
      P (parent :: rest)) : ∀ parents, P parents := by
  have bounded : ∀ n parents, List.length parents ≤ n → P parents := by
    intro n
    induction n with
    | zero =>
      intro parents small
      cases parents with
      | nil => exact nil
      | cons => simp at small
    | succ n ih =>
      intro parents small
      cases parents with
      | nil => exact nil
      | cons parent rest =>
        refine step parent rest (ih _ ?_)
        have := List.length_filter_le (fun other => other.key != parent.key) rest
        simp only [List.length_cons] at small
        omega
  exact fun parents => bounded _ parents (Nat.le_refl _)

/-- Every representative is an original parent, in original order. -/
theorem group_sublist : ∀ parents : List Parent, (group parents).Sublist parents := by
  apply group_induction
  · rw [group_nil]; exact List.Sublist.slnil
  · intro parent rest ih
    rw [group_cons]
    exact (ih.trans List.filter_sublist).cons₂ parent

/-- One representative per distinct key, NULL included: no two representatives share a key. -/
theorem group_pairwise :
    ∀ parents : List Parent, (group parents).Pairwise fun left right => left.key ≠ right.key := by
  apply group_induction
  · rw [group_nil]; exact List.Pairwise.nil
  · intro parent rest ih
    rw [group_cons, List.pairwise_cons]
    refine ⟨?_, ih⟩
    intro other mem
    have inFilter := (group_sublist _).subset mem
    have kept := (List.mem_filter.mp inFilter).2
    intro same
    simp [same] at kept

/-- Key coverage is retained: grouping neither creates nor loses a key, NULL included. -/
theorem group_keys (parents : List Parent) (key : Key) :
    (∃ parent ∈ group parents, parent.key = key) ↔ ∃ parent ∈ parents, parent.key = key := by
  constructor
  · rintro ⟨parent, mem, same⟩
    exact ⟨parent, (group_sublist parents).subset mem, same⟩
  · revert key
    revert parents
    apply group_induction (P := fun parents => ∀ key : Key,
      (∃ parent ∈ parents, parent.key = key) → ∃ parent ∈ group parents, parent.key = key)
    · intro key ⟨parent, mem, _⟩
      simp at mem
    · intro head rest ih key ⟨parent, mem, same⟩
      rw [group_cons]
      by_cases isHead : head.key = key
      · exact ⟨head, List.mem_cons_self, isHead⟩
      · rcases List.mem_cons.mp mem with rfl | inRest
        · exact absurd same isHead
        · have kept : parent ∈ rest.filter fun other => other.key != head.key :=
            List.mem_filter.mpr ⟨inRest, by simp [same, Ne.symm isHead]⟩
          obtain ⟨found, foundMem, foundKey⟩ := ih key ⟨parent, kept, same⟩
          exact ⟨found, List.mem_cons_of_mem head foundMem, foundKey⟩

theorem length_le_one_of_same_key {rows : List Parent} {key : Key}
    (distinct : rows.Pairwise fun left right => left.key ≠ right.key)
    (same : ∀ parent ∈ rows, parent.key = key) : rows.length ≤ 1 := by
  match rows, distinct, same with
  | [], _, _ => exact Nat.zero_le _
  | [_], _, _ => exact Nat.le_refl _
  | first :: second :: _, distinct, same =>
    have apart := (List.pairwise_cons.mp distinct).1 second List.mem_cons_self
    exact absurd ((same first List.mem_cons_self).trans
      (same second (List.mem_cons_of_mem _ List.mem_cons_self)).symm) apart

/-- The target of the task: grouping by key derives `ParentUnique`, for arbitrary input. -/
theorem group_unique (parents : List Parent) : ParentUnique (group parents) := by
  intro key
  apply length_le_one_of_same_key (key := some key)
  · exact (group_pairwise parents).filter _
  · intro parent mem
    have test := (List.mem_filter.mp mem).2
    revert test
    cases parent.key with
    | none => simp [sqlEq]
    | some value =>
      intro h
      simp [sqlEq] at h
      simp [h]

theorem atMostOneOfUnique {parents : List Parent} (unique : ParentUnique parents)
    (children : List Key) : AtMostOne children parents := by
  intro child _
  cases child with
  | none =>
    have empty : hits none parents = [] := by
      apply List.filter_eq_nil_iff.mpr
      intro parent _
      simp [sqlEq]
    rw [empty]
    decide
  | some key => exact unique key

/-- Grouping keeps every non-NULL child key covered. -/
theorem group_inclusion {children : List Key} {parents : List Parent}
    (included : Inclusion children parents) : Inclusion children (group parents) := by
  intro key mem
  obtain ⟨parent, present, same⟩ := included key mem
  exact (group_keys parents (some key)).mpr ⟨parent, present, same⟩

/-- An unused LEFT join to a grouped relation never changes the child bag, for any parents. -/
theorem unusedLeftAfterGroup (children : List Key) (parents : List Parent) :
    childOnly (leftJoin children (group parents)) = children :=
  removeLeft (atMostOneOfUnique (group_unique parents) children)

theorem coveredAfterGroup {children : List Key} {parents : List Parent}
    (nonNull : ChildNotNull children) (included : Inclusion children parents) :
    Covered children (group parents) :=
  coverageOfInclusion nonNull (group_inclusion included)

theorem exactlyOneAfterGroup {children : List Key} {parents : List Parent}
    (nonNull : ChildNotNull children) (included : Inclusion children parents) :
    ExactlyOne children (group parents) := fun child mem =>
  Nat.le_antisymm (atMostOneOfUnique (group_unique parents) children child mem)
    (coveredAfterGroup nonNull included child mem)

/-- With coverage, LEFT becomes INNER and both are unused, with no uniqueness premise at all. -/
theorem groupedRewrites {children : List Key} {parents : List Parent}
    (nonNull : ChildNotNull children) (included : Inclusion children parents) :
    leftJoin children (group parents) = innerJoin children (group parents) ∧
    childOnly (leftJoin children (group parents)) = children ∧
    childOnly (innerJoin children (group parents)) = children :=
  ⟨leftToInner (coveredAfterGroup nonNull included), unusedLeftAfterGroup children parents,
    removeInner (exactlyOneAfterGroup nonNull included)⟩

/-- Active filter first, then group: the filtered corollary needs no `ParentUnique`. -/
theorem filteredGroupedRewrites {children : List Key} {parents : List Parent}
    (nonNull : ChildNotNull children) (included : Inclusion children (activeParents parents)) :
    leftJoin children (group (activeParents parents)) =
      innerJoin children (group (activeParents parents)) ∧
    childOnly (leftJoin children (group (activeParents parents))) = children ∧
    childOnly (innerJoin children (group (activeParents parents))) = children :=
  groupedRewrites nonNull included

/-- Order matters: grouping first can keep an inactive representative and lose coverage. -/
theorem groupThenFilterCounterexample :
    ∃ children parents, ChildNotNull children ∧ Inclusion children (activeParents parents) ∧
    ¬ Covered children (activeParents (group parents)) ∧
    childOnly (innerJoin children (activeParents (group parents))) ≠ children := by
  refine ⟨[some 0], [⟨some 0, false⟩, ⟨some 0, true⟩], ?_, ?_, ?_, ?_⟩
  · simp [ChildNotNull]
  · intro key mem
    refine ⟨⟨some 0, true⟩, ?_, (List.mem_singleton.mp mem).symm⟩
    simp [activeParents]
  · intro covered
    have := covered (some 0) List.mem_cons_self
    simp [group_cons, group_nil, activeParents, hits] at this
  · intro same
    simp [group_cons, group_nil, activeParents, innerJoin, innerRows, hits, childOnly] at same

/-- Grouping is not a full-row rewrite: duplicates change join cardinality, only projection survives. -/
theorem groupChangesFullRows :
    ∃ children parents, leftJoin children parents ≠ leftJoin children (group parents) ∧
    childOnly (leftJoin children parents) ≠ children ∧
    childOnly (leftJoin children (group parents)) = children := by
  refine ⟨[some 0], [⟨some 0, true⟩, ⟨some 0, true⟩], ?_, ?_, unusedLeftAfterGroup _ _⟩
  · intro same
    simp [group_cons, group_nil, leftJoin, leftRows, innerRows, hits, sqlEq] at same
  · intro same
    simp [leftJoin, leftRows, innerRows, hits, sqlEq, childOnly] at same

/-- All NULL keys form a single group, and that representative never matches a child. -/
theorem nullGroup :
    group [⟨none, true⟩, ⟨none, false⟩] = [⟨none, true⟩] ∧
    hits none (group [⟨none, true⟩, ⟨none, false⟩]) = [] := by
  constructor
  · simp [group_cons, group_nil]
  · simp [group_cons, group_nil, hits, sqlEq]

#print axioms group_sublist
#print axioms group_pairwise
#print axioms group_keys
#print axioms group_unique
#print axioms group_inclusion
#print axioms unusedLeftAfterGroup
#print axioms groupedRewrites
#print axioms filteredGroupedRewrites
#print axioms groupThenFilterCounterexample
#print axioms groupChangesFullRows
#print axioms nullGroup

end JoinTrial.GroupUnique
