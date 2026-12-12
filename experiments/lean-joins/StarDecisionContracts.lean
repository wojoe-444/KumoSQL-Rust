import StarDecision

namespace JoinTrial.StarDecision

variable {arity : Nat}

def Minimal (facts : Contract arity) (first second : Plan arity) : Prop :=
  Equivalent facts first second ∧
  ∀ weaker : Contract arity, weaker ⊆ facts → Equivalent weaker first second → facts ⊆ weaker

def without (facts : Contract arity) (fact : Fact arity) : Contract arity :=
  facts.filter (· != fact)

def minimal (facts : Contract arity) (first second : Plan arity) : Bool :=
  equivalent facts first second &&
    facts.all fun fact => !equivalent (without facts fact) first second

theorem strengthen {weaker stronger : Contract arity} {first second : Plan arity}
    (sub : weaker ⊆ stronger) (same : Equivalent weaker first second) :
    Equivalent stronger first second := by
  intro db valid
  exact same db ⟨fun mem => valid.1 (sub mem), fun idx mem => valid.2.1 idx (sub mem),
    fun idx mem => valid.2.2 idx (sub mem)⟩

theorem minimal_iff (facts : Contract arity) (first second : Plan arity) :
    minimal facts first second = true ↔ Minimal facts first second := by
  simp only [minimal, Bool.and_eq_true, List.all_eq_true, Bool.not_eq_true',
    ← Bool.not_eq_true, equivalent_iff]
  constructor
  · rintro ⟨same, necessary⟩
    refine ⟨same, fun weaker sub sufficient fact mem => ?_⟩
    apply Decidable.byContradiction
    intro absent
    apply necessary fact mem
    apply strengthen _ sufficient
    intro other present
    have ne : other ≠ fact := fun eq => absent (eq ▸ present)
    exact List.mem_filter.mpr ⟨sub present, bne_iff_ne.mpr ne⟩
  · rintro ⟨same, least⟩
    refine ⟨same, fun fact mem sufficient => ?_⟩
    have kept := least (without facts fact) List.filter_sublist.subset sufficient mem
    simp [without] at kept

def vocabulary (arity : Nat) : Contract arity :=
  .nonNull :: ((List.finRange arity).map Fact.included ++ (List.finRange arity).map Fact.unique)

def canonical (facts : Contract arity) : Contract arity :=
  (vocabulary arity).filter fun fact => decide (fact ∈ facts)

theorem mem_canonical (fact : Fact arity) (facts : Contract arity) :
    fact ∈ canonical facts ↔ fact ∈ facts := by
  have all : fact ∈ vocabulary arity := by
    have indices (idx : Fin arity) : idx ∈ List.finRange arity := List.mem_ofFn.mpr ⟨idx, rfl⟩
    cases fact <;> simp [vocabulary, indices]
  simp [canonical, all]

private def subsets : Contract arity → List (Contract arity)
  | [] => [[]]
  | fact :: rest =>
    let smaller := subsets rest
    smaller ++ smaller.map (fact :: ·)

private theorem canonical_mem (facts : Contract arity) : canonical facts ∈ subsets (vocabulary arity) := by
  suffices ∀ universeFacts : Contract arity,
      (universeFacts.filter fun fact => decide (fact ∈ facts)) ∈ subsets universeFacts from
    this (vocabulary arity)
  intro universeFacts
  induction universeFacts with
  | nil => exact List.mem_cons_self
  | cons fact rest ih =>
    rw [subsets, List.filter_cons]
    split
    · exact List.mem_append_right _ (List.mem_map_of_mem ih)
    · exact List.mem_append_left _ ih

def minimalContracts (first second : Plan arity) : List (Contract arity) :=
  (subsets (vocabulary arity)).filter fun facts => minimal facts first second

theorem minimalContracts_sound {facts : Contract arity} {first second : Plan arity}
    (returned : facts ∈ minimalContracts first second) : Minimal facts first second :=
  (minimal_iff facts first second).mp (List.mem_filter.mp returned).2

theorem minimalContracts_iff (facts : Contract arity) (first second : Plan arity) :
    canonical facts ∈ minimalContracts first second ↔ Minimal facts first second := by
  have sub : facts ⊆ canonical facts := fun _ mem => (mem_canonical _ _).mpr mem
  have sup : canonical facts ⊆ facts := fun _ mem => (mem_canonical _ _).mp mem
  rw [minimalContracts, List.mem_filter, minimal_iff, and_iff_right (canonical_mem facts)]
  constructor
  · rintro ⟨same, least⟩
    exact ⟨strengthen sup same, fun weaker below sufficient =>
      sub.trans (least weaker (below.trans sub) sufficient)⟩
  · rintro ⟨same, least⟩
    exact ⟨strengthen sub same, fun weaker below sufficient =>
      sup.trans (least weaker (below.trans sup) sufficient)⟩

private theorem minimal_below (facts : Contract arity) (first second : Plan arity)
    (same : Equivalent facts first second) :
    ∃ basis : Contract arity, basis ⊆ facts ∧ Minimal basis first second := by
  by_cases drop : ∃ fact ∈ facts, Equivalent (without facts fact) first second
  · obtain ⟨fact, mem, sufficient⟩ := drop
    have shorter : (without facts fact).length < facts.length :=
      List.length_filter_lt_length_iff_exists.mpr ⟨fact, mem, by simp⟩
    obtain ⟨basis, sub, least⟩ := minimal_below (without facts fact) first second sufficient
    exact ⟨basis, sub.trans List.filter_sublist.subset, least⟩
  · refine ⟨facts, List.Subset.refl _, (minimal_iff _ _ _).mp ?_⟩
    simp only [minimal, Bool.and_eq_true, List.all_eq_true, Bool.not_eq_true',
      ← Bool.not_eq_true, equivalent_iff]
    exact ⟨same, fun fact mem sufficient => drop ⟨fact, mem, sufficient⟩⟩
termination_by facts.length

theorem sufficient_iff_contains (facts : Contract arity) (first second : Plan arity) :
    Equivalent facts first second ↔ ∃ basis ∈ minimalContracts first second, basis ⊆ facts := by
  constructor
  · intro same
    obtain ⟨basis, sub, least⟩ := minimal_below facts first second same
    exact ⟨canonical basis, (minimalContracts_iff _ _ _).mpr least,
      fun fact mem => sub ((mem_canonical fact basis).mp mem)⟩
  · rintro ⟨basis, returned, sub⟩
    exact strengthen sub (minimalContracts_sound returned).1

theorem minimalContracts_empty_iff (first second : Plan arity) :
    minimalContracts first second = [] ↔ ¬ ∃ facts, Equivalent facts first second := by
  constructor
  · rintro empty ⟨facts, same⟩
    obtain ⟨basis, returned, _⟩ := (sufficient_iff_contains facts first second).mp same
    simp [empty] at returned
  · intro impossible
    exact List.eq_nil_iff_forall_not_mem.mpr fun basis returned =>
      impossible ⟨basis, (minimalContracts_sound returned).1⟩

private theorem vocabulary_nodup (arity : Nat) : (vocabulary arity).Nodup := by
  have indices : (List.finRange arity).Nodup := by
    induction arity with
    | zero => simp
    | succ size ih =>
      rw [List.finRange_succ, List.nodup_cons]
      refine ⟨by simp [Fin.succ_ne_zero], ?_⟩
      exact List.pairwise_map.mpr (ih.imp fun ne eq => ne (Fin.succ_inj.mp eq))
  rw [vocabulary, List.nodup_cons, List.nodup_append]
  refine ⟨by simp, List.pairwise_map.mpr (indices.imp fun ne eq => ne (Fact.included.inj eq)),
    List.pairwise_map.mpr (indices.imp fun ne eq => ne (Fact.unique.inj eq)), ?_⟩
  intro left inLeft right inRight
  obtain ⟨_, _, rfl⟩ := List.mem_map.mp inLeft
  obtain ⟨_, _, rfl⟩ := List.mem_map.mp inRight
  intro eq; cases eq

private theorem from_subsets {facts choice : Contract arity} (mem : choice ∈ subsets facts) :
    choice ⊆ facts := by
  induction facts generalizing choice with
  | nil => simp [subsets] at mem; simp [mem]
  | cons fact rest ih =>
    rw [subsets] at mem
    rcases List.mem_append.mp mem with skip | take
    · exact List.subset_cons_of_subset _ (ih skip)
    · obtain ⟨tail, inRest, rfl⟩ := List.mem_map.mp take
      exact List.cons_subset_cons _ (ih inRest)

private theorem subsets_ordered {facts : Contract arity} (distinct : facts.Nodup) :
    (subsets facts).Pairwise (fun earlier later => ¬ later ⊆ earlier) := by
  induction facts with
  | nil => simp [subsets]
  | cons fact rest ih =>
    obtain ⟨fresh, tail⟩ := List.nodup_cons.mp distinct
    have ordered := ih tail
    rw [subsets, List.pairwise_append, List.pairwise_map]
    refine ⟨ordered, ordered.imp_of_mem ?_, ?_⟩
    · intro earlier later _ inLater notSub sub
      apply notSub
      intro other mem
      rcases List.mem_cons.mp (sub (List.mem_cons_of_mem _ mem)) with eq | kept
      · subst other; exact False.elim (fresh (from_subsets inLater mem))
      · exact kept
    · intro earlier inEarlier later inLater sub
      obtain ⟨_, _, rfl⟩ := List.mem_map.mp inLater
      exact fresh (from_subsets inEarlier (sub List.mem_cons_self))

theorem minimalContracts_antichain (first second : Plan arity) :
    (minimalContracts first second).Pairwise (fun left right => ¬ left ⊆ right ∧ ¬ right ⊆ left) := by
  have ordered : (minimalContracts first second).Pairwise (fun earlier later => ¬ later ⊆ earlier) :=
    (subsets_ordered (vocabulary_nodup arity)).sublist List.filter_sublist
  apply ordered.imp_of_mem
  intro earlier later left right notSub
  exact ⟨fun sub => notSub ((minimalContracts_sound right).2 earlier sub
    (minimalContracts_sound left).1), notSub⟩

theorem minimalContracts_nodup (first second : Plan arity) :
    (minimalContracts first second).Nodup := by
  apply (minimalContracts_antichain first second).imp
  intro left right apart eq
  subst right; exact apart.1 (List.Subset.refl _)

theorem unconditional_iff (first second : Plan arity) :
    Equivalent [] first second ↔ minimalContracts first second = [[]] := by
  constructor
  · intro same
    have empty (facts : Contract arity) (mem : facts ∈ minimalContracts first second) : facts = [] := by
      have sub := (minimalContracts_sound mem).2 [] (by simp) same
      exact List.eq_nil_iff_forall_not_mem.mpr fun _ present => List.not_mem_nil (sub present)
    have distinct := minimalContracts_nodup first second
    cases result : minimalContracts first second with
    | nil => exact False.elim ((minimalContracts_empty_iff _ _).mp result ⟨[], same⟩)
    | cons head tail =>
      rw [result] at empty distinct
      have headEq := empty head List.mem_cons_self
      have tailEq : tail = [] := by
        apply List.eq_nil_iff_forall_not_mem.mpr
        intro next mem
        have eq := (empty next (List.mem_cons_of_mem _ mem)).trans headEq.symm
        exact (List.nodup_cons.mp distinct).1 (eq ▸ mem)
      rw [headEq, tailEq]
  · intro result
    exact (minimalContracts_sound (facts := []) (first := first) (second := second)
      (by rw [result]; simp)).1

theorem removal_witness {facts : Contract arity} {first second : Plan arity} {fact : Fact arity}
    (returned : facts ∈ minimalContracts first second) (mem : fact ∈ facts) :
    ∃ db, counterexample (without facts fact) first second = some db ∧
      Small db ∧ Separating (without facts fact) first second db := by
  have test := (List.mem_filter.mp returned).2
  simp only [minimal, Bool.and_eq_true, List.all_eq_true, Bool.not_eq_true'] at test
  exact (equivalent_false_iff _ _ _).mp (test.2 fact mem)

#print axioms minimal_iff
#print axioms minimalContracts_sound
#print axioms minimalContracts_iff
#print axioms sufficient_iff_contains
#print axioms minimalContracts_empty_iff
#print axioms minimalContracts_antichain
#print axioms minimalContracts_nodup
#print axioms unconditional_iff
#print axioms removal_witness

end JoinTrial.StarDecision
